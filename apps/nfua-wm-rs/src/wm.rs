//! Window manager state: adopting, framing, placing, stacking, focusing and releasing clients.

use crate::client::{
    AaCornerCache, Client, CornerPhase, Dpi, Life, Rounding, ShadowKey, Shadows, State, WinType,
    WindowShapeHint,
};
use crate::composite::{self, Engine, Facts, Mode};
use crate::framesync::{self, FrameSync};
use crate::config::{FocusMode, FrameLook, WmConfig};
use crate::ewmh::{Ewmh, ALL_DESKTOPS};
use crate::frame::{
    self, BackdropExclude, Button, Buttons, Corner, CornerCapture, CornerShadowContext, Metrics, Renderer, Rgb,
    ShadowSpec, TitleGlassKey, TitleLook,
};
use crate::geom::{
    self, centred, clamp_into, client_origin_without_frame, frame_origin, Extents, Rect, ResizeEdges, Strut,
};
use crate::hung::HungDialogs;
use crate::keys::{Action, Keys};
use crate::memory::{self, Memory};
use crate::menu::{self, Choice};
use crate::organize::{
    self, GluedPartner, LayoutFlyout, LayoutId, PowerZonesInput, PowerZonesOverlay, SeamCandidate,
    TilePlacement,
    TileRect, TopSnapBar,
};
use crate::physics::{self, Appearance, DragVelocity, PhysicsMode, PhysicsWorld};
use crate::snap::{self, Dir, Magnet, Preview, Step, Target, Zone};
use crate::stack;
use crate::xi2::{self, Watcher};
use nfua_common_rs::lockwatch;
use nfua_common_rs::monitor_scale::{
    self as mscale, decode_dpi_aware, pct_of, LiveMonitor, MonRect, ScaleMap, ScalesFile, WindowScaleValue,
};
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::detect_scale_strict;
use nfua_common_rs::theme::{self, UiStyle};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt as _;
use std::sync::Arc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::damage::{self, ReportLevel};
use x11rb::protocol::res::{self, ClientIdMask, ClientIdSpec};
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ButtonIndex, ChangeWindowAttributesAux, ClientMessageEvent, ClipOrdering,
    ConfigureNotifyEvent, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, GrabMode,
    GrabStatus, Gravity, ImageFormat, ImageOrder, InputFocus, MapState, ModMask, PropMode, Rectangle, SetMode,
    StackMode, Visibility, Window, WindowClass, CONFIGURE_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::CURRENT_TIME;

/// RAII X11 server grab guard for atomic frame + 4 shadow strips + G2 corner updates.
struct ServerGrabGuard<'a>(&'a x11rb::rust_connection::RustConnection);

impl<'a> ServerGrabGuard<'a> {
    fn acquire(conn: &'a x11rb::rust_connection::RustConnection) -> Self {
        let _ = conn.grab_server();
        Self(conn)
    }
}

impl Drop for ServerGrabGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.ungrab_server();
        let _ = self.0.flush();
    }
}

const WM_STATE_WITHDRAWN: u32 = 0;
const WM_STATE_NORMAL: u32 = 1;
pub const WM_STATE_ICONIC: u32 = 3;

/// A client that leaves a ping unanswered this long counts as hung.
const PING_TIMEOUT: Duration = Duration::from_secs(5);
/// Debounce after drag/resize/restack before re-settling Modern (Soft) 8-bit AA corners.
const CORNER_SETTLE_DELAY: Duration = Duration::from_millis(80);
/// New windows whose frame would start this close (logical px, both axes) to an open one cascade.
const CASCADE_NEAR_LPX: i32 = 16;

/// Buttons that focus and raise on click; the wheel scrolls without focusing.
const FOCUS_BUTTONS: [ButtonIndex; 3] = [ButtonIndex::M1, ButtonIndex::M2, ButtonIndex::M3];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragOp {
    Move,
    Resize(ResizeEdges),
}

/// Fallback time between two resizes sent to the client during an interactive resize (~83 Hz) when
/// no display refresh interval is supplied. Active drags override this with the period of the output
/// the window is on (`self.sync.period_for_rect`).
pub const RESIZE_PACE_MS: u64 = 12;
const RESIZE_PACE: Duration = Duration::from_millis(RESIZE_PACE_MS);
/// Keep the MIT-SHM scratch surface allocated for 2 s after drags, glides, or hover paints end so
/// rapid animations never destroy and recreate shared memory every frame.
const SHM_IDLE_GRACE: Duration = Duration::from_secs(2);

/// Maximum wait for a client's `_NET_WM_SYNC_REQUEST` counter acknowledgment before advancing an
/// interactive resize anyway, so a stalled or slow application never freezes resizing.
pub const RESIZE_SYNC_TIMEOUT_MS: u64 = 40;
const RESIZE_SYNC_TIMEOUT: Duration = Duration::from_millis(RESIZE_SYNC_TIMEOUT_MS);

/// In-flight `_NET_WM_SYNC_REQUEST` handshake gating the next interactive resize configure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncWait {
    pub win: Window,
    pub target: i64,
    pub extended: bool,
    pub sent_at: Instant,
}

impl SyncWait {
    pub fn satisfied_by(&self, win: Window, value: i64) -> bool {
        self.win == win && framesync::sync_reached(value, self.target, self.extended)
    }

    pub fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.sent_at) >= RESIZE_SYNC_TIMEOUT
    }

    pub fn due(&self) -> Instant {
        self.sent_at + RESIZE_SYNC_TIMEOUT
    }
}

/// Slowest time between two moves sent to the server during an interactive move (250 Hz). A 4000 /
/// 8000 Hz mouse otherwise sends a `ConfigureWindow`, a synthetic `ConfigureNotify` and a flush every
/// 0.25 / 0.125 ms; the server's copy queue falls behind and the window trails the pointer like jelly
/// for the first second of the drag. Displays faster than 250 Hz get one move per scanout instead
/// ([`move_pace_for`]). The first move goes out at once, a held-back one at the latest when the pace
/// is over (and on release).
pub const MOVE_PACE_MAX: Duration = Duration::from_millis(4);
/// Fastest move pace: never more often than an 8000 Hz mouse samples.
pub const MOVE_PACE_MIN: Duration = Duration::from_micros(125);

/// Move pace for an output with refresh period `refresh`: one move per scanout, never slower than
/// [`MOVE_PACE_MAX`] (so 144 / 160 Hz stay at exactly 4 ms) nor faster than [`MOVE_PACE_MIN`].
pub fn move_pace_for(refresh: Duration) -> Duration {
    refresh.clamp(MOVE_PACE_MIN, MOVE_PACE_MAX)
}

/// Resize pace for an output with refresh period `refresh`: one resize per scanout, never faster
/// than [`MOVE_PACE_MIN`] (a corrupt or very fast rate must not send a resize per wake-up).
pub fn resize_pace_for(refresh: Duration) -> Duration {
    refresh.max(MOVE_PACE_MIN)
}

/// Most virtual desktops (`workspaces` setting).
pub const MAX_DESKTOPS: u32 = 16;

/// Hovering the Maximize button this long opens the Snap Layouts Flyout.
const MAX_HOVER_DELAY: Duration = Duration::from_millis(350);
/// Grace window when moving the pointer from the Maximize button down into the Flyout.
const FLYOUT_LEAVE_GRACE: Duration = Duration::from_millis(240);

/// Interactive move or resize in progress (pointer actively grabbed).
#[derive(Debug, Clone, Copy)]
pub struct Drag {
    pub win: Window,
    pub op: DragOp,
    start: (i32, i32),
    origin: Rect,
    /// Outer frame rect at drag start (used by glued seam resize).
    origin_outer: Rect,
    /// Floating geometry from before this drag, given back when the window is un-snapped later.
    /// `origin` restarts at every scale change on the way; this keeps where the drag began (its
    /// size follows the window's scale).
    before: Rect,
    /// Original pre-snap floating geometry preserved during glued seam resize.
    glued_float: Option<Rect>,
    /// The pointer left the click threshold.
    began: bool,
    /// Snap zone under the pointer, applied on release.
    target: Option<Target>,
    /// Glue at the left and right screen edge (moves only).
    magnet: Magnet,
    /// When the last geometry went to the server.
    last_apply_at: Option<Instant>,
    /// Pending `_NET_WM_SYNC_REQUEST` ack awaited before sending the next resize configure.
    sync_wait: Option<SyncWait>,
    /// `float` holds a geometry the server has not got yet.
    pending: bool,
    /// Snap preview colour, read from the theme once per drag (not on every zone change).
    accent: Option<u32>,
    /// The window was gliding when it was grabbed: its floating geometry before it was stopped, given
    /// back (and the glide resumed) when the press turns out to be a plain click.
    resume: Option<Rect>,
    /// Pointer button index that started the drag (`1..=3`); wheel/other releases cannot end it.
    pub drag_button: Option<u8>,
    /// Minimum interval between resize configures for this drag (paced from the monitor refresh).
    resize_pace: Duration,
    /// Minimum interval between move configures ([`move_pace_for`] the window's output).
    move_pace: Duration,
}

impl Drag {
    fn new(win: Window, op: DragOp, start: (i32, i32), origin: Rect) -> Self {
        Self {
            win, op, start, origin, origin_outer: origin, before: origin, glued_float: None,
            began: false, target: None, magnet: Magnet::default(),
            last_apply_at: None, sync_wait: None, pending: false, accent: None, resume: None,
            drag_button: None, resize_pace: RESIZE_PACE, move_pace: MOVE_PACE_MAX,
        }
    }

    /// Least time between two geometries of this drag.
    fn pace(&self) -> Duration {
        match self.op {
            DragOp::Move => self.move_pace,
            DragOp::Resize(_) => self.resize_pace,
        }
    }

    /// Whether a new geometry may go to the server at `now`: the first at once, then once per pace,
    /// and for sync-capable resize clients not before the previous frame is acknowledged or timed out.
    fn may_apply(&self, now: Instant) -> bool {
        let pace_ok = self.last_apply_at.is_none_or(|t| now.saturating_duration_since(t) >= self.pace());
        let sync_ok = self.sync_wait.is_none_or(|w| w.expired(now));
        pace_ok && sync_ok
    }

    /// Note a new geometry in `float` at `now`; `applied` = it went to the server.
    ///
    /// Moves stay on their pace grid: one that goes out less than a pace late counts from when it was
    /// due, so a mouse whose samples do not line up with the scanout still gets one move per scanout
    /// on average (a longer pause restarts the grid at `now`, never two moves back to back).
    fn note_geometry(&mut self, now: Instant, applied: bool) {
        if applied {
            let pace = self.pace();
            self.last_apply_at = Some(match self.last_apply_at {
                Some(t) if self.op == DragOp::Move && now >= t + pace && now < t + pace * 2 => t + pace,
                _ => now,
            });
            if self.sync_wait.is_some_and(|w| w.expired(now)) {
                self.sync_wait = None;
            }
        }
        self.pending = !applied;
    }

    /// Duration until the held-back geometry is due, if one is held back.
    fn wait(&self, now: Instant) -> Option<Duration> {
        if !self.pending {
            return None;
        }
        let pace_due = self.last_apply_at.map_or(now, |t| t + self.pace());
        let due = self.sync_wait.map_or(pace_due, |w| pace_due.max(w.due()));
        Some(due.saturating_duration_since(now))
    }
}

/// Why a client leaves our management.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leave {
    /// The WM is exiting: hand it back to the root, mapped, states intact.
    Release,
    /// The client withdrew its window.
    Withdrawn,
    /// The window is destroyed or was taken by another parent.
    Gone,
}

/// Optional new position / size of a geometry request, in client terms.
#[derive(Debug, Clone, Copy, Default)]
pub struct GeomRequest {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub w: Option<i32>,
    pub h: Option<i32>,
    pub gravity: Option<Gravity>,
    /// Apply the client's size hints (pager and user requests, not the client's own).
    pub constrain: bool,
}

pub struct Wm {
    pub x: Ewmh,
    pub conf: WmConfig,
    pub renderer: Renderer,
    pub cursors: CursorManager,
    pub screen: Rect,
    pub monitors: Vec<Rect>,
    /// Names, outputs and EDID identity of `monitors` (same order).
    pub live_monitors: Vec<LiveMonitor>,
    /// Per-monitor scales as published on the root (`_NFUA_MONITOR_SCALES`), parallel to `monitors`.
    pub scale_map: ScaleMap,
    /// `display-scales.json` as last read.
    scales_file: ScalesFile,
    /// How often the root table was written (`--status`; it must stay still while nothing changes).
    pub table_writes: u32,
    /// Frame cursors of scales other than the session's, made on first use.
    cursors_by_pct: Vec<(u16, CursorManager)>,
    /// A scale change is being applied: the geometry it sends must not look for a new home again.
    rescaling: bool,
    pub clients: HashMap<Window, Client>,
    pub frames: HashMap<Window, Window>,
    /// Mapping order (`_NET_CLIENT_LIST`).
    list: Vec<Window>,
    /// Raise order, oldest first; input of [`stack::order`].
    raised: Vec<Window>,
    /// Bottom-to-top order the server currently has.
    stacked: Vec<Window>,
    pub focus: Option<Window>,
    /// Most recently focused last.
    mru: Vec<Window>,
    pub desktops: u32,
    pub desktop: u32,
    pub showing_desktop: bool,
    pub hover: Option<(Window, Button)>,
    pub pressed: Option<(Window, Button)>,
    pub drag: Option<Drag>,
    /// Events read while waiting for a server timestamp.
    pub queue: VecDeque<Event>,
    struts: Vec<Strut>,
    engine: Engine,
    /// The proprietary discrete GPU kernel driver is loaded (probed once at start).
    vendor_gpu: bool,
    /// Frame counters of all windows that have one.
    pub sync: FrameSync,
    /// Clients whose need for off-screen drawing has to be looked at again.
    pub recheck: HashSet<Window>,
    /// Resize ring windows and their clients.
    pub grips: HashMap<Window, Window>,
    pub memory: Memory,
    pub keys: Keys,
    pub raw: Option<Watcher>,
    pub menu: Option<menu::Open>,
    preview: Preview,
    /// Top-Edge Snap Bar shown while dragging a window near top-center.
    top_bar: TopSnapBar,
    /// Snap Layouts Flyout opened by hovering Maximize or pressing Super+Z.
    pub flyout: Option<LayoutFlyout>,
    /// Full-screen Shift-drag Power Zones overlay.
    power_zones: PowerZonesOverlay,
    /// Armed deadline to open the Maximize-hover Flyout (0% idle CPU when None).
    max_hover_due: Option<(Window, Instant)>,
    /// Short grace deadline before closing a hover-opened Flyout after the pointer leaves Maximize.
    flyout_leave_due: Option<Instant>,
    /// Adjacent snapped windows moving in lockstep during a glued seam resize.
    glued: Vec<GluedPartner>,
    /// Workareas of the monitors for the edge magnet, reused on every motion of a move.
    drag_areas: Vec<Rect>,
    /// Open menus and switchers of the shell that manage themselves, and where they opened.
    shell_popups: HashMap<Window, Rect>,
    /// Dock that holds the keyboard right now.
    pub focused_dock: Option<Window>,
    /// Deadline until which the root cursor shows animated `AppStarting` (arrow + spinner).
    pub app_starting_until: Option<Instant>,
    /// Detached `--hung-dialog` helpers currently open per client window.
    hung_dialogs: HungDialogs,
    /// Last published value of root `_NFUA_FULLSCREEN_ACTIVE`.
    fullscreen_active: Option<bool>,
    /// Last published value of root `_NFUA_FULLSCREEN_PID` (`0` when inactive or unset).
    fullscreen_pid: Option<u32>,
    /// Monotonic sequence counter for atomic `$XDG_RUNTIME_DIR/nfua/wm-fullscreen.json` writes.
    fullscreen_seq: u64,
    /// Cached `glass_enabled` from `theme.json` (refreshed on `apply_look` / inotify).
    pub glass_enabled: bool,
    /// Full cached `GlassConfig` (`glass_enabled`, `glass_strength`, `glass_live_wallpaper`).
    pub glass_cfg: nfua_common_rs::glass::GlassConfig,
    /// Monotonic counter incremented when `_NFUA_WALLPAPER_BLUR_SEQ` triggers a live glass refresh.
    wallpaper_blur_seq: u64,
    /// Coalesced flag set on root `_NFUA_WALLPAPER_BLUR_SEQ` `PropertyNotify` and drained once per batch.
    pending_glass_refresh: bool,
    /// Monotonic counter published to root `_NFUA_GLASS_BACKDROP_GEN` on non-fullscreen stack/move changes.
    glass_backdrop_gen: u32,
    /// When Alt+F4 on the desktop last started the Shut Down box (key repeat starts it once).
    shutdown_dialog_at: Option<Instant>,
    /// When Super+Pause last launched Settings -> About (key repeat starts it once).
    system_about_at: Option<Instant>,
    /// When Super+Print last launched quick full-screen screenshot (key repeat starts it once).
    quick_screenshot_at: Option<Instant>,
    /// Windows minimized by `Super+M` (bottom-to-top stacking order) for `Super+Shift+M` restore.
    minimized_all_stack: Vec<Window>,
    /// `(active, minimized_ids)` remembered by `Super+Home` to toggle-restore behind `active`.
    minimized_others: Option<(Window, Vec<Window>)>,
    /// Frame look from the frames settings (corners, button side, title, accent).
    pub look: FrameLook,
    /// Active shell/app UI style (`Classic` 90° sharp vs `Modern` Soft superellipse AA corners).
    pub ui_style: UiStyle,
    /// Outer window drop shadows enabled (`window_shadows: true` in `theme.json` or `NFUA_WM_SHADOWS=1`).
    pub window_shadows: bool,
    /// Modern (Soft) windows queued to re-settle to silky 8-bit AA corners after drag/restack.
    pending_corner_settle: HashSet<Window>,
    /// One-shot deadline to flush `pending_corner_settle` (`None` when idle -> 0 idle wakeups).
    corner_settle_due: Option<Instant>,
    /// Desktop drawable and NON_EMPTY damage watch while live AA rims are visible.
    corner_desktop: Option<(Window, u32)>,
    /// `_NFUA_WM_RELOAD` arrived: the main loop reads the settings again.
    pub reload_requested: bool,
    /// Windows gliding to their geometry (`window_physics`); empty = no frame timer at all.
    pub physics: PhysicsWorld,
    /// Geometry changes made now glide (set only around user transitions: snap, maximize, restore,
    /// window keys, release of a drag).
    motion: bool,
    /// Release speed of the drag that is being finished, handed to the spring it starts.
    throw: Option<(f64, f64)>,
    /// Pointer samples of the current move, for the release speed.
    pointer_track: DragVelocity,
    /// Reused buffers of the frame tick (no allocation per frame).
    motion_ids: Vec<Window>,
    settled_ids: Vec<Window>,
    /// Windows that just opened and may get the pop-in once they turn out to be shown through OpenGL.
    opening: HashMap<Window, Instant>,
    /// Deadline to release the scratch MIT-SHM title/overlay surface after idle grace.
    shm_idle_at: Option<Instant>,
    /// Managed clients whose frame currently holds the passive `Alt+Button1` drag grab.
    alt_drag_grabbed: HashSet<Window>,
    /// Most recent non-zero X11 server timestamp observed on incoming events.
    pub last_server_time: u32,
    /// Frames whose title and border show the old focus state; repainted at the end of the event
    /// drain, after the restack, the focus and a replayed click went out (painting can wait on the
    /// server, the pointer must not).
    pending_paints: Vec<Window>,
    /// Small 32-bit ARGB popups shaped from their alpha (no compositor shows alpha).
    alpha: crate::alpha_shape::AlphaShaper,
    /// Unified GPU Halo Engine (XRender + per-underlay Composite::AUTOMATIC + XDamage).
    pub halo: crate::halo::HaloEngine,
    /// The theme accent as a pixel, read with the look (never on hover). `None` = not read yet.
    accent_px: Option<u32>,
}

impl Wm {
    pub fn new(x: Ewmh, conf: WmConfig) -> Self {
        let scale = detect_scale_strict(Some(&x.conn), x.screen).max(1.0);
        let depth = x.conn.setup().roots[x.screen].root_depth;
        let look = FrameLook::current();
        let ui_style = theme::effective_ui_style(crate::APP);
        let eff_radius = Self::resolve_corner_radius_lpx(ui_style, &look, &conf);
        let metrics = Metrics::new(scale, conf.titlebar_height)
            .with_look_f(look.button_side, eff_radius)
            .with_style(look.button_style);
        let mut renderer = Renderer::new(&x.conn, depth, metrics);
        renderer.reload_theme(&look);
        let cursors = CursorManager::new(&x.conn, x.screen, scale);
        let screen = x.screen_rect();
        let live_monitors = x.monitors_named(screen);
        let monitors = rects_of(&live_monitors);
        let scales_file = ScalesFile::load();
        let scale_map = mscale::resolve(&scales_file, &live_monitors, pct_of(f64::from(scale)));
        let engine = Engine::probe(&x, conf.composite_backend);
        let sync = FrameSync::probe(&x);
        let mut halo = crate::halo::HaloEngine::probe(&x.conn, x.screen, x.root, x.check, screen);
        halo.set_frame_period(sync.refresh());
        let mut physics = PhysicsWorld::new(effective_physics_mode(look.window_physics, reduce_motion_enabled()));
        physics.set_frame_period(sync.refresh());
        let desktop = x
            .get32(x.root, x.atoms._NET_CURRENT_DESKTOP, AtomEnum::CARDINAL, 1)
            .first()
            .map_or(0, |&d| d.min(conf.workspaces - 1));
        let glass_cfg = nfua_common_rs::glass::current_config();
        let window_shadows = theme::window_shadows_enabled();
        Self {
            desktops: conf.workspaces,
            x, conf, renderer, cursors, screen, monitors, desktop,
            live_monitors, scale_map, scales_file, table_writes: 0, cursors_by_pct: Vec::new(), rescaling: false,
            clients: HashMap::new(), frames: HashMap::new(),
            list: Vec::new(), raised: Vec::new(), stacked: Vec::new(), mru: Vec::new(),
            focus: None, showing_desktop: false, hover: None, pressed: None, drag: None,
            queue: VecDeque::new(), struts: Vec::new(),
            engine, vendor_gpu: crate::config::vendor_gpu_driver_loaded(std::path::Path::new("/")),
            sync, recheck: HashSet::new(), grips: HashMap::new(),
            memory: Memory::load(memory::path()),
            keys: Keys::default(), raw: None, menu: None, preview: Preview::default(),
            top_bar: TopSnapBar::default(), flyout: None, power_zones: PowerZonesOverlay::default(),
            max_hover_due: None, flyout_leave_due: None, glued: Vec::new(),
            drag_areas: Vec::new(),
            shell_popups: HashMap::new(), focused_dock: None,
            app_starting_until: None,
            hung_dialogs: HungDialogs::default(),
            fullscreen_active: None,
            fullscreen_pid: None,
            fullscreen_seq: 0,
            glass_enabled: glass_cfg.glass_enabled,
            glass_cfg,
            wallpaper_blur_seq: 0,
            pending_glass_refresh: false,
            glass_backdrop_gen: 0,
            shutdown_dialog_at: None,
            system_about_at: None,
            quick_screenshot_at: None,
            minimized_all_stack: Vec::new(),
            minimized_others: None,
            physics,
            look,
            ui_style,
            window_shadows,
            pending_corner_settle: HashSet::new(),
            corner_settle_due: None,
            corner_desktop: None,
            reload_requested: false,
            motion: false,
            throw: None,
            pointer_track: DragVelocity::default(),
            motion_ids: Vec::new(),
            settled_ids: Vec::new(),
            opening: HashMap::new(),
            shm_idle_at: None,
            alt_drag_grabbed: HashSet::new(),
            last_server_time: 0,
            pending_paints: Vec::with_capacity(4),
            alpha: crate::alpha_shape::AlphaShaper::default(),
            halo,
            accent_px: None,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Start and end
    // -----------------------------------------------------------------------------------------

    /// Publish root properties and adopt every window that is already there.
    pub fn start(&mut self) {
        self.x.publish_identity();
        self.x.publish_desktops(self.desktops, self.desktop);
        self.x.watch_monitors();
        self.cursors.set_root_arrow(&self.x.conn);
        // A previous session may have had more desktops.
        self.x.drop_gtk_workareas(self.desktops..MAX_DESKTOPS);
        self.publish_workarea();
        self.publish_scales();
        // The previous WM left this; our own focus choice replaces it below.
        let old_active = self
            .x
            .get32(self.x.root, self.x.atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW, 1)
            .first()
            .copied();
        let focused = self.x.conn.get_input_focus().ok().and_then(|c| c.reply().ok()).map(|r| r.focus);

        let tree = self.x.conn.query_tree(self.x.root).ok().and_then(|c| c.reply().ok());
        let children = tree.map(|t| t.children).unwrap_or_default();
        let (wanted, other): (Vec<Window>, Vec<Window>) = children.into_iter().partition(|&w| self.adoptable(w));
        for w in other {
            self.watch_unmanaged(w, true);
            self.popup_mapped(w);
        }
        self.fullscreen_active = Some(false);
        self.fullscreen_pid = Some(0);
        self.x.set_cardinals(self.x.root, self.x.atoms._NFUA_FULLSCREEN_ACTIVE, &[0]);
        self.x.set_cardinals(self.x.root, self.x.atoms._NFUA_FULLSCREEN_PID, &[0]);
        self.x.set_cardinals(self.x.root, self.x.atoms._NFUA_WM_RAW_SUPER_DELEGATED, &[0]);
        self.x.place_ceiling(wanted.last().copied());
        for w in wanted {
            self.manage(w, true);
        }
        self.restack();
        self.sync_visibility();
        self.update_fullscreen_active();
        let pick = [focused, old_active].into_iter().flatten().find(|w| {
            self.clients.get(w).is_some_and(|c| c.shown && c.focusable())
        });
        match pick {
            Some(w) => self.set_focus(Some(w)),
            None => self.focus_next(None),
        }
        self.apply_inputs(true, true);
    }

    /// Bring key grabs and the raw input watcher in line with the settings.
    fn apply_inputs(&mut self, keys: bool, raw: bool) {
        let (conn, root) = (&self.x.conn, self.x.root);
        if keys && self.conf.key_bindings {
            self.keys.grab(conn, root);
        } else if keys {
            self.keys.release(conn, root);
        }
        if raw {
            if let Some(w) = self.raw.take() {
                w.stop(conn, root);
            }
            if xi2::needed(self.conf.raw_input_hooks) {
                self.raw = Watcher::start(conn, root);
            }
            self.sync_raw_suspension();
        }
    }

    /// The keyboard layout changed: the same keys may have other codes now.
    pub fn keymap_changed(&mut self) {
        if let Some(w) = self.raw.as_mut() {
            w.keymap_changed(&self.x.conn);
        }
        if self.conf.key_bindings {
            self.keys.grab(&self.x.conn, self.x.root);
        }
    }

    fn adoptable(&self, w: Window) -> bool {
        let c = &self.x.conn;
        let attrs = c.get_window_attributes(w).ok().and_then(|c| c.reply().ok());
        attrs.is_some_and(|a| {
            !a.override_redirect
                && a.class != WindowClass::INPUT_ONLY
                && (a.map_state != MapState::UNMAPPED || self.x.read_wm_state(w) == Some(WM_STATE_ICONIC))
        })
    }

    /// Give every client back to the root, mapped and in its stacking slot, and drop the claim to be
    /// the window manager. The check window (selection owner) goes last: it is the signal for the next
    /// WM that everything is released.
    pub fn shutdown(&mut self) {
        self.end_drag();
        self.close_flyout();
        self.hung_dialogs.shutdown();
        let active = self.focus.take();
        for w in self.stacked.clone() {
            self.unmanage(w, Leave::Release);
        }
        for w in self.list.clone() {
            self.unmanage(w, Leave::Release);
        }
        self.memory.flush_sync();
        self.keys.release(&self.x.conn, self.x.root);
        if let Some(w) = self.raw.take() {
            w.stop(&self.x.conn, self.x.root);
        }
        self.renderer.idle(&self.x.conn);
        self.halo.shutdown(&self.x.conn);
        self.cursors.release(&self.x.conn);
        for (_, c) in &mut self.cursors_by_pct {
            c.release(&self.x.conn);
        }
        self.x.retract_identity();
        let was_fs = self.fullscreen_active == Some(true);
        self.fullscreen_active = Some(false);
        self.fullscreen_pid = Some(0);
        self.x.set_cardinals(self.x.root, self.x.atoms._NFUA_FULLSCREEN_ACTIVE, &[0]);
        self.x.set_cardinals(self.x.root, self.x.atoms._NFUA_FULLSCREEN_PID, &[0]);
        self.x.set_cardinals(self.x.root, self.x.atoms._NFUA_WM_RAW_SUPER_DELEGATED, &[0]);
        if was_fs {
            self.fullscreen_seq = self.fullscreen_seq.wrapping_add(1);
            if let Some(path) = fullscreen_hint_path() {
                let _ = write_fullscreen_hint(&path, false, 0, self.fullscreen_seq);
            }
        }
        let c = &self.x.conn;
        let _ = c.set_input_focus(InputFocus::POINTER_ROOT, active.unwrap_or(InputFocus::POINTER_ROOT.into()), CURRENT_TIME);
        let _ = c.change_window_attributes(
            self.x.root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
        );
        let _ = c.destroy_window(self.x.check);
        self.sync.release_all(&self.x);
        let _ = c.sync();
    }

    // -----------------------------------------------------------------------------------------
    // Manage / unmanage
    // -----------------------------------------------------------------------------------------

    /// Take over `win`. `adopt` is set for windows found at startup.
    pub fn manage(&mut self, win: Window, adopt: bool) {
        if self.clients.contains_key(&win) {
            return;
        }
        let c = &self.x.conn;
        // Select first, then read: no property change can slip between the two.
        let _ = c.change_window_attributes(
            win,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE | EventMask::FOCUS_CHANGE),
        );
        let attrs_c = c.get_window_attributes(win).ok();
        let geo_c = c.get_geometry(win).ok();
        let (Some(attrs), Some(geo)) = (
            attrs_c.and_then(|ck| ck.reply().ok()),
            geo_c.and_then(|ck| ck.reply().ok()),
        ) else {
            return; // already gone
        };
        if attrs.override_redirect || attrs.class == WindowClass::INPUT_ONLY {
            let _ = c.map_window(win);
            return;
        }

        let props = self.x.read_manage_props(win, adopt, self.screen);
        let transient_for = props.transient_for;
        let kind = props.kind;
        let (input, urgent, iconic) = (props.input, props.urgent, props.iconic);
        let (instance, class) = (props.instance, props.class);
        // Asks the server who owns the window only for the few names that could matter.
        let secure =
            !kind.is_shell() && crate::client::is_secure_class(&instance, &class) && self.is_trusted_nfua_client(win);
        let role = props.role;
        // Read before anything is written: an adopted window keeps every state its last WM left.
        let recorded = props.net_state.as_deref().map(|v| State::from_atoms(&self.x.atoms, v));
        let mut state = if adopt {
            State::adopted(recorded, props.wm_state == Some(WM_STATE_ICONIC))
        } else {
            State { hidden: iconic, ..recorded.unwrap_or_default() }
        };
        state.hidden &= !kind.is_shell();
        state.attention |= urgent;
        let parent_desktop = transient_for.and_then(|p| self.clients.get(&p)).map(|p| p.desktop);
        let desktop = if kind.is_shell() {
            None
        } else {
            props
                .desktop
                .or(parent_desktop)
                .unwrap_or(Some(self.desktop))
                .map(|d| d.min(self.desktops - 1))
        };
        let mut client = Client {
            win, frame: x11rb::NONE, pid: props.pid, title: x11rb::NONE, grip: x11rb::NONE, grip_at: None,
            kind, state,
            motif: props.motif,
            hints: props.hints,
            protocols: props.protocols,
            input,
            secure,
            name: props.name,
            listed: self.conf.wants_composite(&instance, &class),
            counters: props.counters,
            bypass: props.bypass,
            window_shape: props.window_shape,
            no_wm_shadow: props.no_wm_shadow,
            client_csd_radius: props.csd_radius,
            echoed_csd_radius: None,
            last_written_csd_radius: None,
            redirect: None,
            icon: None,
            life: Life::Fine,
            snap: None,
            tile: None,
            instance, class, role, transient_for, desktop,
            strut: props.strut,
            float: Rect::new(geo.x.into(), geo.y.into(), geo.width.into(), geo.height.into()),
            outer: Rect::default(),
            extents: Extents::NONE,
            orig_border: geo.border_width,
            shown: false,
            client_mapped: attrs.map_state != MapState::UNMAPPED,
            ignore_unmaps: 0,
            grabbed: false, shaped: false, painted: None, rounding: Rounding::default(), shadows: Shadows::default(),
            unpainted: x11rb::NONE,
            dpi: self.initial_dpi(win),
        };
        if !client.can_maximize() {
            client.state.max_h = false;
            client.state.max_v = false;
        }
        match self.adopted_snap(&client).filter(|_| adopt) {
            Some((float, zone)) => {
                client.float = float;
                client.snap = Some(zone);
                client.tile = Some(TilePlacement::from_zone(zone));
            }
            None => client.float = self.initial_geometry(&client, adopt),
        }
        // Drawn for its monitor from the first frame on: an aware window opened on a 100 % monitor
        // never shows at 200 % first.
        self.place_home(&mut client);
        if kind.framed() {
            client.icon = self.x.read_icon(win, self.metrics_of(&client).icon as u32).map(Arc::new);
        }
        if self.frame_client(&mut client).is_err() {
            // Died meanwhile, or the server refused the reparent: leave the window unmanaged but usable.
            let _ = self.x.conn.destroy_window(client.frame);
            let _ = self.x.conn.destroy_window(client.grip);
            let _ = self.x.conn.map_window(win);
            return;
        }

        // Windows found at startup have long drawn themselves; a new one has not yet.
        if !adopt && self.engine.has_damage() {
            client.unpainted = self.x.conn.generate_id().unwrap_or(x11rb::NONE);
            let made = damage::create(&self.x.conn, client.unpainted, win, ReportLevel::NON_EMPTY);
            if made.is_err() {
                client.unpainted = x11rb::NONE;
            }
        }
        self.frames.insert(client.frame, win);
        self.grips.insert(client.grip, win);
        self.list.push(win);
        self.raised.push(win);
        self.clients.insert(win, client);
        self.watch_children(win);
        self.watch_frames(win);
        self.read_shape(win);
        self.push_scale(win);
        self.apply_geometry(win, true);
        self.write_state(win);
        self.write_desktop(win);
        self.write_allowed_actions(win);
        self.update_client_list();
        self.update_struts();
        self.update_grab(win);
        self.update_alt_drag_grab(win);
        if adopt {
            return; // start() finishes the whole batch at once
        }
        if !self.clients[&win].kind.is_shell() {
            self.clear_app_starting();
        }

        // A dialog must never map invisibly: bring back the minimized window(s) it belongs to, so
        // it shows directly above its parent. Unknown / unmanaged parents need nothing: the dialog
        // stacks as a top-level window on the current desktop.
        if !self.clients[&win].state.hidden {
            for p in hidden_ancestors(&self.clients, win) {
                self.set_state(p, |s| s.hidden = false);
            }
        }
        if self.clients[&win].kind == WinType::Popup {
            self.consider_alpha_shape(win);
        }
        let c = &self.clients[&win];
        let ancestors = self.ancestors(win);
        // The dialog of the window in use takes the focus even without a user time (file choosers).
        let parent_active = self.focus.is_some_and(|f| ancestors.contains(&f));
        let eligible = c.kind.takes_focus_on_map() && c.focusable() && !c.state.hidden && c.on_desktop(self.desktop);
        let user_time = if eligible { self.x.read_user_time(win) } else { None };
        let focused_time = if eligible && user_time.is_some_and(|t| t != 0) {
            self.focus.filter(|f| !ancestors.contains(f)).and_then(|f| self.x.read_user_time(f))
        } else {
            None
        };
        let fullscreen_blocks = eligible && self.fullscreen_blocks_focus(win);
        // A password prompt always takes the keyboard: over a fullscreen window too, whatever the
        // user time says (the user is waiting for it, a program asked for it).
        let wants_focus = if c.secure {
            eligible
        } else {
            may_take_focus_on_map(eligible, user_time, parent_active, focused_time, fullscreen_blocks)
        };
        // Held back by a fullscreen game: it asks for attention instead (taskbar flash).
        if fullscreen_blocks && !self.clients[&win].state.attention {
            self.set_state(win, |s| s.attention = true);
        }
        let c = &self.clients[&win];
        // A dialog whose parent the WM does not know (gone, never mapped) has nothing to ride on:
        // it stays on top of the stack even without the focus, never hidden behind the active window.
        let orphan_dialog = c.transient_for.is_some() && ancestors.is_empty();
        if wants_focus {
            self.showing_desktop(false);
        } else if c.kind.takes_focus_on_map() && !orphan_dialog {
            self.lower_below_focus(win);
        }
        if self.clients.get(&win).is_some_and(|c| {
            !c.kind.is_shell()
                && self.should_show(c)
                && (c.state.fullscreen || self.is_borderless_fullscreen(c))
        }) {
            self.suspend_for_fullscreen_now();
        }
        self.restack();
        self.sync_visibility();
        self.update_fullscreen_active();
        if wants_focus {
            self.set_focus(Some(win));
        }
        // Only candidates for redirection can get the pop-in; everybody else simply appears.
        let c = &self.clients[&win];
        if self.physics.enabled() && self.may_glide(c) && (c.listed || !c.counters.is_empty()) {
            self.opening.insert(win, Instant::now());
        }
    }

    /// A window that must not steal the focus must not cover the focused one either.
    fn lower_below_focus(&mut self, win: Window) {
        if let Some(at) = self.focus.and_then(|f| self.raised.iter().position(|&w| w == f)) {
            self.raised.retain(|&w| w != win);
            self.raised.insert(at, win);
        }
    }

    /// Create the frame and move the client into it.
    fn frame_client(&self, c: &mut Client) -> Result<(), Box<dyn std::error::Error>> {
        let conn = &self.x.conn;
        c.frame = conn.generate_id()?;
        c.title = conn.generate_id()?;
        c.grip = conn.generate_id()?;
        let pointer = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        conn.create_window(
            0, c.grip, self.x.root, -10, -10, 1, 1, 0, WindowClass::INPUT_ONLY, x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().override_redirect(1).event_mask(pointer),
        )?;
        let mask = EventMask::SUBSTRUCTURE_REDIRECT
            | EventMask::SUBSTRUCTURE_NOTIFY
            | pointer
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW
            | EventMask::VISIBILITY_CHANGE;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT, c.frame, self.x.root, -10, -10, 1, 1, 0,
            WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .override_redirect(1)
                .background_pixmap(BackPixmap::NONE)
                .bit_gravity(Gravity::NORTH_WEST)
                .event_mask(mask),
        )?;
        // Immediately stack newly created override-redirect frame and grip below the ceiling
        // window so they can never map above xsecurelock on startup or crash-relaunch.
        let below_check = ConfigureWindowAux::new()
            .sibling(self.x.check)
            .stack_mode(StackMode::BELOW);
        let _ = conn.configure_window(c.grip, &below_check);
        let _ = conn.configure_window(c.frame, &below_check);
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT, c.title, c.frame, 0, 0, 1, 1, 0,
            WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().bit_gravity(Gravity::NORTH_WEST),
        )?;
        // If the WM ever dies, the server itself hands every client in the save-set back to the root.
        conn.change_save_set(SetMode::INSERT, c.win)?;
        conn.configure_window(c.win, &ConfigureWindowAux::new().border_width(0))?;
        conn.reparent_window(c.win, c.frame, 0, 0)?.check()?;
        Ok(())
    }

    pub fn unmanage(&mut self, win: Window, how: Leave) {
        self.alpha.left(win);
        self.physics.cancel(win);
        self.opening.remove(&win);
        self.remember(win);
        self.drop_redirect(win);
        self.hung_dialogs.dismiss(win);
        let Some(c) = self.clients.remove(&win) else { return };
        if self.drag.is_some_and(|d| d.win == win) || self.glued.iter().any(|p| p.win == win) {
            self.end_drag();
        }
        if self.flyout.as_ref().is_some_and(|f| f.target == win) {
            self.close_flyout();
        }
        if self.max_hover_due.is_some_and(|(w, _)| w == win) {
            self.max_hover_due = None;
        }
        if self.corner_desktop.is_some_and(|(desktop, _)| desktop == win) && how == Leave::Gone {
            // X destroys the associated damage object with its drawable.
            self.corner_desktop = None;
        }
        self.sync_corner_desktop();
        self.frames.remove(&c.frame);
        self.grips.remove(&c.grip);
        self.recheck.remove(&win);
        self.alt_drag_grabbed.remove(&win);
        self.pending_corner_settle.remove(&win);
        if self.pending_corner_settle.is_empty() {
            self.corner_settle_due = None;
        }
        if c.shown && self.any_halo_or_modern_active() {
            self.settle_overlapping_corners_now(c.outer, Some(win), None);
        }
        for l in [&mut self.list, &mut self.raised, &mut self.stacked, &mut self.mru, &mut self.minimized_all_stack] {
            l.retain(|&w| w != win);
        }
        if let Some((owner, ids)) = &mut self.minimized_others {
            if *owner == win {
                self.minimized_others = None;
            } else {
                ids.retain(|&w| w != win);
                if ids.is_empty() {
                    self.minimized_others = None;
                }
            }
        }
        self.hover = self.hover.filter(|h| h.0 != win);
        self.pressed = self.pressed.filter(|h| h.0 != win);

        let conn = &self.x.conn;
        let a = &self.x.atoms;
        if how != Leave::Gone {
            if c.unpainted != x11rb::NONE {
                let _ = damage::destroy(conn, c.unpainted);
            }
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            );
            let _ = shape::select_input(conn, win, false);
            let _ = conn.ungrab_button(ButtonIndex::ANY, win, ModMask::ANY);
            let (x, y) = client_origin_without_frame(c.outer.x, c.outer.y, c.hints.gravity, c.extents);
            let _ = conn.reparent_window(win, self.x.root, x as i16, y as i16);
            // Same stacking slot as the frame, so popups stay above and the order survives.
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .border_width(u32::from(c.orig_border))
                    .sibling(c.frame)
                    .stack_mode(StackMode::BELOW),
            );
            let _ = conn.delete_property(win, a._NET_FRAME_EXTENTS);
            let _ = conn.delete_property(win, a._NET_WM_ALLOWED_ACTIONS);
            if how == Leave::Release {
                let _ = conn.map_window(win);
            } else {
                for p in [a._NET_WM_STATE, a._NET_WM_DESKTOP, a._NFUA_WM_RESTORE, a._NFUA_WM_SNAP] {
                    let _ = conn.delete_property(win, p);
                }
                self.write_wm_state(win, WM_STATE_WITHDRAWN);
            }
            let _ = conn.change_save_set(SetMode::DELETE, win);
        }
        self.halo.remove_window(conn, win);
        let _ = conn.destroy_window(c.frame);
        let _ = conn.destroy_window(c.grip);
        if c.shown {
            let dirty_rect = c
                .shadows
                .applied
                .map_or(c.outer, |k| frame::shadow_bbox(k.outer, k.pads));
            self.halo.mark_overlapping_dirty(dirty_rect, Some(win), &self.stacked, None);
        }
        if how == Leave::Release {
            return;
        }
        self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
        self.sync.forget(&self.x.conn, win);

        self.update_client_list();
        if c.strut.is_some() {
            self.update_struts();
        }
        if self.focus == Some(win) {
            self.focus = None;
            self.focus_next(c.transient_for);
        }
        self.update_fullscreen_active();
        self.restack();
    }

    /// Starting geometry: frame origin plus client size.
    fn initial_geometry(&self, c: &Client, adopt: bool) -> Rect {
        let e = self.metrics_of(c).extents(c.decorated(), c.state.maximized());
        let mut r = c.float;
        let covering = c.state.fullscreen || c.state.max_h || c.state.max_v;
        if covering {
            if let Some(r) = self.read_restore(c.win).first() {
                return *r;
            }
        }
        let parent = c.transient_for.and_then(|p| self.clients.get(&p));
        let placed_by_client = adopt || c.hints.positioned || !c.kind.framed();
        if placed_by_client {
            (r.x, r.y) = frame_origin(r.x, r.y, c.hints.gravity, e);
        }
        if !c.kind.framed() {
            if c.kind == WinType::Splash && !c.hints.positioned && !adopt {
                return centred(r.w, r.h, self.workarea_at_pointer());
            }
            return r;
        }
        if let Some(r) = self.recall(c).filter(|_| !adopt) {
            return r;
        }
        let (ow, oh) = e.outer_size(r.w, r.h);
        let area = match (placed_by_client, parent) {
            (true, _) => self.workarea_of(Rect::new(r.x, r.y, ow, oh)),
            (false, Some(p)) => self.workarea_of(p.outer),
            (false, None) => self.workarea_at_pointer(),
        };
        // A client that already covers the screen (adopted maximized, borderless game) has no useful
        // floating size of its own to go back to.
        if covering && c.can_resize() && r.w >= area.w * 9 / 10 && r.h >= area.h * 9 / 10 {
            let (w, h) = e.inner_size(area.w * 3 / 4, area.h * 3 / 4);
            let o = centred(area.w * 3 / 4, area.h * 3 / 4, area);
            return Rect::new(o.x, o.y, w, h);
        }
        if c.decorated() && c.can_resize() && !adopt {
            let (w, h) = e.inner_size(ow.min(area.w), oh.min(area.h));
            (r.w, r.h) = c.hints.constrain(w, h, true);
        }
        let (ow, oh) = e.outer_size(r.w, r.h);
        let mut o = Rect::new(r.x, r.y, ow, oh);
        if !placed_by_client {
            o = match parent {
                Some(p) => clamp_into(centred(ow, oh, p.outer), area),
                None => self.cascade(clamp_into(centred(ow, oh, area), area), area, c.desktop),
            };
        } else {
            if c.decorated() && (self.monitors.iter().all(|m| m.overlap(o) == 0) || (o.y < area.y && !adopt)) {
                o = clamp_into(o, area);
            }
            // Programs that restore their own last spot (`USPosition`/`PPosition`) would open every
            // new instance exactly on top of the previous one. An undecorated window the client
            // placed itself (a launcher toast, a Wine popup anchored to a corner) stays exactly
            // where it asked: Wine reads the spot back and would offset its child popups.
            if !adopt && !covering && c.memorable() && c.decorated() {
                o = self.cascade(o, area, c.desktop);
            }
        }
        Rect::new(o.x, o.y, r.w, r.h)
    }

    /// `_NFUA_WM_RESTORE`: the floating geometry, then for a snapped window the frame it had and the zone.
    fn read_restore(&self, win: Window) -> Vec<Rect> {
        let v = self.x.get32(win, self.x.atoms._NFUA_WM_RESTORE, AtomEnum::CARDINAL, 8);
        v.as_chunks::<4>()
            .0
            .iter()
            .map(|r| Rect::new(r[0] as i32, r[1] as i32, (r[2] as i32).max(1), (r[3] as i32).max(1)))
            .collect()
    }

    /// Snap zone left by a previous run, unless the window was moved since.
    fn adopted_snap(&self, c: &Client) -> Option<(Rect, Zone)> {
        let &[float, was] = self.read_restore(c.win).as_slice() else { return None };
        let code = self.x.get32(c.win, self.x.atoms._NFUA_WM_SNAP, AtomEnum::CARDINAL, 1);
        let zone = Zone::from_code(*code.first()?)?;
        let e = self.metrics_of(c).extents(c.decorated(), false);
        let (x, y) = frame_origin(c.float.x, c.float.y, c.hints.gravity, e);
        let (w, h) = e.outer_size(c.float.w, c.float.h);
        (c.can_snap() && Rect::new(x, y, w, h) == was).then_some((float, zone))
    }

    /// Geometry this class had when it was last closed, fitted to its monitor as it is now.
    fn recall(&self, c: &Client) -> Option<Rect> {
        if !self.conf.window_memory || c.hints.user_position || !c.memorable() {
            return None;
        }
        // A borderless window that fills its monitor (a game) knows what it wants.
        if !c.wants_frame() && self.monitors.iter().any(|m| c.float.w >= m.w && c.float.h >= m.h) {
            return None;
        }
        // The role's own entry first, else the program's other windows.
        let saved = self.memory.recall(&memory::lookup_keys(&c.instance, &c.class, &c.role, c.wants_frame()))?;
        let m = self.metrics_of(c);
        if !memory::big_enough(saved, m.px(memory::MIN_LOGICAL_SIDE)) {
            return None;
        }
        let e = m.extents(c.decorated(), false);
        let size = if c.can_resize() && !c.hints.user_size { saved } else { c.float };
        let (ow, oh) = e.outer_size(size.w, size.h);
        let area = self.workarea_of(Rect::new(saved.x, saved.y, ow, oh));
        let mut r = memory::fit(Rect::new(saved.x, saved.y, size.w, size.h), e, area);
        if c.can_resize() {
            (r.w, r.h) = c.hints.constrain(r.w, r.h, true);
        } else {
            (r.w, r.h) = (size.w, size.h);
        }
        let (ow, oh) = e.outer_size(r.w, r.h);
        // A second window of the same program steps aside instead of hiding the first.
        let o = self.cascade(Rect::new(r.x, r.y, ow, oh), area, c.desktop);
        Some(Rect::new(o.x, o.y, r.w, r.h))
    }

    /// Note the geometry of a main window while it is neither maximized, fullscreen nor snapped.
    pub fn remember(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        if !self.conf.window_memory || !c.memorable() || !c.is_normal() || self.covers_monitor(c) {
            return;
        }
        // Splash screens, toasts and 1x1 helpers would decide the size of the next window.
        if !memory::big_enough(c.float, self.metrics_of(c).px(memory::MIN_LOGICAL_SIDE)) {
            return;
        }
        if let Some(k) = memory::key(&c.instance, &c.class, &c.role, c.wants_frame()) {
            self.memory.remember(&k, c.float, Instant::now());
        }
    }

    /// Step down-right while another floating window on `desktop` already starts at (nearly) the
    /// same spot, so every new window of a program shows its own title bar and left edge.
    fn cascade(&self, first: Rect, area: Rect, desktop: Option<u32>) -> Rect {
        let d = desktop.unwrap_or(self.desktop);
        let taken: Vec<(i32, i32)> = self
            .clients
            .values()
            .filter(|c| c.kind.framed() && c.is_normal() && !c.state.hidden && c.on_desktop(d))
            .map(|c| (c.outer.x, c.outer.y))
            .collect();
        let (cx, cy) = (area.x + area.w / 2, area.y + area.h / 2);
        let m = self.metrics_for(self.scale_at(cx, cy));
        geom::cascade_slot(first, area, m.title, m.px(CASCADE_NEAR_LPX), &taken)
    }

    // -----------------------------------------------------------------------------------------
    // Monitors, struts, workarea
    // -----------------------------------------------------------------------------------------

    pub fn monitor_of(&self, outer: Rect) -> usize {
        geom::monitor_for(&self.monitors, outer)
    }

    pub fn workarea_of(&self, outer: Rect) -> Rect {
        self.workarea_in(self.monitors[self.monitor_of(outer)])
    }

    /// What the docks leave of `monitor`.
    fn workarea_in(&self, monitor: Rect) -> Rect {
        geom::workarea(monitor, &self.struts, self.screen.w, self.screen.h)
    }

    fn workarea_at_pointer(&self) -> Rect {
        let p = self.x.conn.query_pointer(self.x.root).ok().and_then(|c| c.reply().ok());
        let (px, py) = p.map_or((0, 0), |p| (i32::from(p.root_x), i32::from(p.root_y)));
        self.workarea_of(Rect::new(px, py, 1, 1))
    }

    /// Whole-desktop workarea as published in `_NET_WORKAREA`.
    pub fn workarea(&self) -> Rect {
        geom::workarea(self.screen, &self.struts, self.screen.w, self.screen.h)
    }

    fn publish_workarea(&self) {
        let per_monitor: Vec<Rect> = self.monitors.iter().map(|m| self.workarea_in(*m)).collect();
        self.x.publish_geometry(self.screen, self.workarea(), &per_monitor, self.desktops);
    }

    /// Recollect struts; re-fit maximized windows when they changed.
    pub fn update_struts(&mut self) {
        let now: Vec<Strut> = self
            .list
            .iter()
            .filter_map(|w| self.clients.get(w))
            .filter(|c| !c.state.hidden)
            .filter_map(|c| c.strut)
            .collect();
        if now != self.struts {
            self.struts = now;
            self.publish_workarea();
            self.refit_all();
        }
    }

    fn refit_all(&mut self) {
        for w in self.list.clone() {
            self.apply_geometry(w, false);
        }
    }

    /// RandR or root size change.
    pub fn screen_changed(&mut self) {
        // The only place the output periods are read (RandR notifications), never per frame.
        self.sync.reload_outputs(&self.x);
        self.physics.set_frame_period(self.sync.refresh());
        self.halo.set_frame_period(self.sync.refresh());
        let screen = self.x.screen_rect();
        self.halo.screen_changed(&self.x.conn, screen);
        let live = self.x.monitors_named(screen);
        let monitors = rects_of(&live);
        if screen == self.screen && monitors == self.monitors {
            // Same rectangles, maybe another monitor behind one (cable moved): its scale may differ.
            if live != self.live_monitors {
                self.live_monitors = live;
                self.refresh_scales();
            }
            return;
        }
        self.screen = screen;
        self.monitors = monitors;
        self.live_monitors = live;
        // Indexes of the old list mean nothing now: every window finds its home again below.
        for c in self.clients.values_mut() {
            c.dpi.home = None;
        }
        self.publish_scales();
        self.physics.clear_bounds();
        for w in self.list.clone() {
            let strut = self.x.read_strut(w, screen);
            let Some(c) = self.clients.get_mut(&w) else { continue };
            c.strut = strut;
        }
        self.struts.clear();
        self.update_struts();
        self.publish_workarea();
        // Bring floating windows of a vanished monitor back (including client-decorated windows).
        for w in self.list.clone() {
            let c = &self.clients[&w];
            if c.kind.framed() && !c.kind.is_shell() && self.monitors.iter().all(|m| m.overlap(c.outer) == 0) {
                let o = clamp_into(c.outer, self.workarea_of(c.outer));
                if let Some(c) = self.clients.get_mut(&w) {
                    (c.float.x, c.float.y) = (o.x, o.y);
                }
            }
        }
        self.refit_all();
        self.rehome_all();
        for w in self.list.clone() {
            self.update_grip(w);
            self.update_alt_drag_grab(w);
        }
        self.update_fullscreen_active();
        self.restack();
    }

    // -----------------------------------------------------------------------------------------
    // Geometry
    // -----------------------------------------------------------------------------------------

    /// Outer frame rectangle and extents that the current state asks for.
    fn target(&self, c: &Client) -> (Rect, Extents) {
        let e = self.metrics_of(c).extents(c.decorated(), c.state.maximized());
        let (w, h) = e.outer_size(c.float.w, c.float.h);
        let mut r = Rect::new(c.float.x, c.float.y, w, h);
        if c.state.fullscreen {
            return (self.monitors[self.monitor_of(r)], Extents::NONE);
        }
        if c.state.max_h || c.state.max_v {
            let wa = self.workarea_of(r);
            if c.state.max_h {
                (r.x, r.w) = (wa.x, wa.w);
            }
            if c.state.max_v {
                (r.y, r.h) = (wa.y, wa.h);
            }
        } else if let Some(tp) = c.tile {
            r = tp.tile.fit(self.workarea_of(r), self.snap_gap_px(), &c.hints, e);
        } else if let Some(zone) = c.snap {
            let gap = self.snap_gap_px();
            r = if gap > 0 {
                TileRect::from_zone(zone).fit(self.workarea_of(r), gap, &c.hints, e)
            } else {
                zone.fit(self.workarea_of(r), &c.hints, e)
            };
        }
        (r, e)
    }

    /// Bring the server in line with [`Self::target`]. `force` also re-sends unchanged values.
    pub fn apply_geometry(&mut self, win: Window, force: bool) {
        let Some(c) = self.clients.get(&win) else { return };
        let (goal, e) = self.target(c);
        let m = self.metrics_of(c);
        let (old, old_e) = (c.outer, c.extents);
        let (frame, title) = (c.frame, c.title);
        let outer = self.motion_frame(win, goal).unwrap_or(goal);
        let gliding = self.physics.contains(win);
        let moved = force || (outer.x, outer.y) != (old.x, old.y);
        let resized = force || (outer.w, outer.h) != (old.w, old.h) || e != old_e;
        let redecorated = force || (e == Extents::NONE) != (old_e == Extents::NONE);
        if !moved && !resized {
            return;
        }
        if resized && e.inner_size(outer.w, outer.h) != old_e.inner_size(old.w, old.h) {
            self.announce_resize(win);
        }
        let blank = self.clients.get(&win).is_some_and(|c| {
            stale_pixels_would_move(c, (old.x + old_e.left, old.y + old_e.top), (outer.x + e.left, outer.y + e.top))
        });
        if blank {
            self.blank_unpainted(win);
        }
        let target_is_active_fs = self.clients.get(&win).is_some_and(|c| {
            !c.kind.is_shell()
                && self.should_show(c)
                && (c.state.fullscreen
                    || (c.kind == WinType::Normal && !c.decorated() && self.monitors.contains(&outer)))
        });
        if target_is_active_fs {
            self.suspend_for_fullscreen_now();
        }
        let old_dirty_rect = self.clients.get(&win).map_or(old, |c| {
            c.shadows
                .applied
                .map_or(old, |k| frame::shadow_bbox(k.outer, k.pads))
        });
        let frame_aux = ConfigureWindowAux::new()
            .x(outer.x)
            .y(outer.y)
            .width(outer.w.max(1) as u32)
            .height(outer.h.max(1) as u32);
        // If moving/resizing a mapped Modern floating window, GPU-compose the 4 shadow strips BEFORE grab_server!
        let atomic_shadow = if self.clients.get(&win).is_some_and(|c| c.shown) {
            self.shadow_spec_for_rect(win, outer, e)
        } else {
            None
        };
        if atomic_shadow.is_none() {
            self.hide_shadows(win);
        }
        let fallback_bg: frame::Rgb = (0, 0, 0);
        let prepared_shadows = atomic_shadow.as_ref().and_then(|spec| {
            let scene = crate::halo::HaloScene {
                clients: &self.clients,
                stacked: &self.stacked,
                monitors: &self.monitors,
                fallback_bg,
            };
            self.halo
                .prepare_window(&self.x.conn, win, spec, scene)
                .ok()
                .map(|(geoms, _)| (*spec, geoms))
        });
        let conn = &self.x.conn;
        let mut committed_shadows = None;
        {
            let _grab = (prepared_shadows.is_some() || resized).then(|| ServerGrabGuard::acquire(conn));
            if resized {
                let (cw, ch) = e.inner_size(outer.w, outer.h);
                let client_aux =
                    ConfigureWindowAux::new().x(e.left).y(e.top).width(cw as u32).height(ch as u32);
                // Growing: client first, so the frame background never shows where content belongs.
                let grow = outer.w >= old.w && outer.h >= old.h;
                if grow {
                    let _ = conn.configure_window(win, &client_aux);
                    let _ = conn.configure_window(frame, &frame_aux);
                } else {
                    let _ = conn.configure_window(frame, &frame_aux);
                    let _ = conn.configure_window(win, &client_aux);
                }
                if e != Extents::NONE {
                    let (tx, ty, tw, th) = m.title_rect(outer.w, e);
                    let aux = ConfigureWindowAux::new().x(tx).y(ty).width(tw as u32).height(th as u32);
                    let _ = conn.configure_window(title, &aux);
                }
            } else {
                let _ = conn.configure_window(frame, &frame_aux);
            }
            if redecorated {
                let _ = if e == Extents::NONE { conn.unmap_window(title) } else { conn.map_window(title) };
            }
            if blank {
                // Also where the window grew onto: one black picture until its first frame.
                fill_black(conn, win);
            }
            if let Some((spec, geoms)) = prepared_shadows {
                let grip = self.clients.get(&win).map_or(x11rb::NONE, |c| c.grip);
                self.halo.commit_window_grabbed(conn, win, grip, &geoms, true, &mut self.clients);
                committed_shadows = Some(spec);
            }
        }
        if let Some(spec) = committed_shadows {
            let scale_pct = pct_of(f64::from(spec.scale));
            let key = ShadowKey {
                outer: spec.outer,
                pads: spec.pads,
                inset_t: spec.inset_t,
                inset_b: spec.inset_b,
                r_milli: (spec.r_f * 1000.0).round() as i32,
                g2: spec.g2,
                active: spec.active,
                scale_pct,
            };
            if let Some(c) = self.clients.get_mut(&win) {
                c.shadows.applied = Some(key);
            }
        }
        let shown_now = self.clients.get(&win).is_some_and(|c| c.shown);
        let was_borderless_fs = self.clients.get(&win).is_some_and(|c| self.is_borderless_fullscreen(c));
        // Frame answers of this window follow the output it is shown on now (a pure lookup).
        self.sync.place(win, outer);
        if let Some(c) = self.clients.get_mut(&win) {
            // P4: Update c.outer & c.extents BEFORE marking/recomposing upper overlapping strips.
            c.outer = outer;
            c.extents = e;
            let inner = c.inner_in_frame();
            // A pure move keeps the client's place inside the frame: the back window stays as it is.
            if let Some(r) = c.redirect.as_mut().filter(|_| resized) {
                r.placed(&self.x.conn, inner, Instant::now());
            }
            // Looking again asks the server about every child (round trips): never on each tick of a
            // move or resize the user drags, end_drag does it once.
            // A glide asks once, when it comes to rest (see `motion_done`).
            let user_resizing = user_resizing(self.drag.as_ref(), &self.glued, win);
            let candidate = (c.listed || !c.counters.is_empty()) && !gliding && !user_resizing;
            if candidate && (resized || !user_moving(self.drag.as_ref(), win)) {
                self.recheck.insert(win);
            }
            if c.is_snapped() && !gliding {
                self.write_restore(win);
            }
        }
        if force || e != old_e {
            let v = [e.left as u32, e.right as u32, e.top as u32, e.bottom as u32];
            self.x.set_cardinals(win, self.x.atoms._NET_FRAME_EXTENTS, &v);
        }
        if shown_now {
            if resized {
                self.halo.invalidate_underlay_shape(win);
            }
            let new_dirty_rect = committed_shadows
                .map(|spec| frame::shadow_bbox(spec.outer, spec.pads))
                .or_else(|| {
                    self.clients
                        .get(&win)
                        .and_then(|c| c.shadows.applied)
                        .map(|k| frame::shadow_bbox(outer, k.pads))
                })
                .unwrap_or(outer);
            let win_pos = self.stacked.iter().position(|&w| w == win);
            self.halo.mark_overlapping_dirty(old_dirty_rect, Some(win), &self.stacked, win_pos);
            self.halo.mark_overlapping_dirty(new_dirty_rect, Some(win), &self.stacked, win_pos);
            self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
            self.flush_dirty_halos_now();
        }
        let now_borderless_fs = self.clients.get(&win).is_some_and(|c| self.is_borderless_fullscreen(c));
        if was_borderless_fs != now_borderless_fs {
            self.update_fullscreen_active();
            self.restack();
        }
        self.update_alt_drag_grab(win);
        self.update_grip(win);
        if resized || (moved && self.is_title_glass_active()) {
            self.update_title(win);
        }
        // A client shape only depends on the size and the decorations: a move never resends it (4
        // requests per tick of a dragged GTK window). Rounding is checked on moves too (snapping or
        // maximizing may keep the size and still square it); it sends nothing when it is right.
        let shaped = self.clients.get(&win).is_some_and(|c| c.shaped);
        let uses_modern = self.clients.get(&win).is_some_and(|c| self.client_uses_modern_corners(c));
        if shape_needed(shaped, resized, redecorated, force) {
            self.update_shape(win);
        } else if moved
            && uses_modern
            && !self.engine.is_fullscreen_suspended()
            && self.clients.get(&win).is_some_and(|c| c.shown && !c.shaped && c.rounding.applied.is_some())
        {
            if self.is_window_in_motion(win) {
                self.update_rounding(win);
            } else {
                // P4: Recompose corner pieces in the SAME compose epoch on programmatic moves
                // (zero 80 ms CORNER_SETTLE_DELAY mismatch!).
                self.settle_modern_corners_now(win);
            }
        }
        if moved && !gliding && self.any_halo_or_modern_active() && !self.engine.is_fullscreen_suspended() {
            let win_pos = self.stacked.iter().position(|&w| w == win);
            self.settle_overlapping_corners_now(old, Some(win), win_pos);
            self.settle_overlapping_corners_now(outer, Some(win), win_pos);
        }
        if redecorated {
            self.update_border(win);
        }
        self.send_configure(win);
        // Where the window now is decides its scale: only when it moved, never while the user drags
        // it (the pointer decides then) or while it glides (decided when it comes to rest).
        if moved && !gliding && !self.rescaling && !user_moving(self.drag.as_ref(), win) {
            self.rehome(win);
        }
        if !gliding
            && self.drag.is_none()
            && !self.clients.get(&win).is_some_and(|c| c.kind.is_shell())
        {
            self.bump_glass_backdrop_gen();
        }
    }

    /// Synthetic ConfigureNotify with root coordinates (ICCCM 4.1.5).
    pub fn send_configure(&self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let r = c.inner();
        let ev = ConfigureNotifyEvent {
            response_type: CONFIGURE_NOTIFY_EVENT,
            sequence: 0,
            event: win,
            window: win,
            above_sibling: x11rb::NONE,
            // Saturated, never wrapped: the sizes stay within `geom::MAX_DIM` anyway.
            x: r.x.clamp(i16::MIN.into(), i16::MAX.into()) as i16,
            y: r.y.clamp(i16::MIN.into(), i16::MAX.into()) as i16,
            width: r.w.clamp(1, u16::MAX.into()) as u16,
            height: r.h.clamp(1, u16::MAX.into()) as u16,
            border_width: 0,
            override_redirect: false,
        };
        let _ = self.x.conn.send_event(false, win, EventMask::STRUCTURE_NOTIFY, ev);
    }

    /// The client drew its first picture: from now on the server may carry its contents along.
    pub fn client_painted(&mut self, win: Window, watch: u32) -> bool {
        let (phase, shown) = {
            let Some(c) = self.clients.get_mut(&win).filter(|c| c.unpainted == watch && watch != x11rb::NONE) else {
                return false;
            };
            c.unpainted = x11rb::NONE;
            c.rounding.aa_cache = None;
            (c.rounding.phase, c.shown)
        };
        let refresh_aa = self
            .clients
            .get(&win)
            .is_some_and(|c| self.client_uses_modern_corners(c))
            && phase == CornerPhase::ModernSettledAa;
        let _ = damage::destroy(&self.x.conn, watch);
        if refresh_aa {
            if shown && !self.is_window_in_motion(win) {
                self.settle_modern_corners_now(win);
            } else {
                self.schedule_corner_settle(win);
            }
        }
        true
    }

    /// Replace the stale screen copy of a client that never drew by black, before it gets moved.
    fn blank_unpainted(&mut self, win: Window) {
        let Some(c) = self.clients.get_mut(&win) else { return };
        let watch = std::mem::replace(&mut c.unpainted, x11rb::NONE);
        let _ = damage::destroy(&self.x.conn, watch);
        fill_black(&self.x.conn, win);
    }

    /// Move / resize on behalf of the client or a pager. Axes owned by maximize or fullscreen are kept.
    pub fn request_geometry(&mut self, win: Window, req: GeomRequest) {
        let Some(c) = self.clients.get(&win) else { return };
        let e = self.metrics_of(c).extents(c.decorated(), c.state.maximized());
        let gravity = req.gravity.unwrap_or(c.hints.gravity);
        let s = c.state;
        // The user's tools take a window out of its snap zone, the client itself does not.
        let unsnap = req.constrain && c.is_snapped() && !s.fullscreen;
        let mut f = if unsnap { Rect { x: c.outer.x, y: c.outer.y, ..c.inner() } } else { c.float };
        let held = s.fullscreen || (c.is_snapped() && !unsnap);
        let (free_x, free_y) = (!held && !s.max_h, !held && !s.max_v);
        // While the user drags the window, its own position requests (games that keep re-asserting
        // where they think they are) must not yank it back: the pointer wins.
        let placed = !user_moving(self.drag.as_ref(), win);
        let pos = |v: Option<i32>| v.unwrap_or(0).clamp(-geom::MAX_DIM, geom::MAX_DIM);
        let (fx, fy) = frame_origin(pos(req.x), pos(req.y), gravity, e);
        if let (Some(_), true) = (req.x, free_x && placed) {
            f.x = fx;
        }
        if let (Some(_), true) = (req.y, free_y && placed) {
            f.y = fy;
        }
        if let (Some(w), true) = (req.w, free_x) {
            f.w = w.clamp(1, geom::MAX_DIM);
        }
        if let (Some(h), true) = (req.h, free_y) {
            f.h = h.clamp(1, geom::MAX_DIM);
        }
        if req.constrain {
            (f.w, f.h) = c.hints.constrain(f.w, f.h, true);
        }
        let changed = unsnap || f != c.float;
        if let Some(c) = self.clients.get_mut(&win) {
            c.float = f;
            if unsnap {
                c.snap = None;
                c.tile = None;
                self.write_restore(win);
            }
        }
        if changed {
            self.apply_geometry(win, false);
        }
        // A request that changes nothing still has to be answered.
        self.send_configure(win);
    }

    // -----------------------------------------------------------------------------------------
    // Shapes (rounded or click-through clients)
    // -----------------------------------------------------------------------------------------

    fn read_shape(&mut self, win: Window) {
        let _ = shape::select_input(&self.x.conn, win, true);
        self.refresh_shape(win);
    }

    /// Re-detect whether `win` has a custom bounding or input shape and mirror it onto the frame.
    pub fn refresh_shape(&mut self, win: Window) {
        let conn = &self.x.conn;
        let ext_c = shape::query_extents(conn, win).ok();
        let input_c = shape::get_rectangles(conn, win, SK::INPUT).ok();
        let geo_c = conn.get_geometry(win).ok();
        let (Some(ext), Some(input), Some(geo)) = (
            ext_c.and_then(|c| c.reply().ok()),
            input_c.and_then(|c| c.reply().ok()),
            geo_c.and_then(|c| c.reply().ok()),
        ) else { return };
        let whole = matches!(input.rectangles.as_slice(),
            [r] if r.x <= 0 && r.y <= 0
                && i32::from(r.x) + i32::from(r.width) >= i32::from(geo.width)
                && i32::from(r.y) + i32::from(r.height) >= i32::from(geo.height));
        let shaped = ext.bounding_shaped || !whole;
        let Some(c) = self.clients.get_mut(&win) else { return };
        let was = std::mem::replace(&mut c.shaped, shaped);
        if was != shaped {
            self.update_grip(win);
        }
        let Some(c) = self.clients.get(&win) else { return };
        if was && !shaped {
            for kind in [SK::BOUNDING, SK::INPUT] {
                let _ = shape::mask(&self.x.conn, SO::SET, kind, c.frame, 0, 0, x11rb::NONE);
            }
            self.halo.invalidate_underlay_shape(win);
        }
        self.update_shape(win);
    }

    fn update_shape(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        if !c.shaped {
            return self.update_rounding(win);
        }
        if c.rounding.applied.is_some() {
            // The client's own shape replaces the rounded one below.
            self.hide_corner_pieces(win);
        }
        let Some(c) = self.clients.get(&win) else { return };
        let (conn, e, o) = (&self.x.conn, c.extents, c.outer);
        for kind in [SK::BOUNDING, SK::INPUT] {
            let _ = shape::combine(conn, SO::SET, kind, kind, c.frame, e.left as i16, e.top as i16, win);
            if e == Extents::NONE {
                continue;
            }
            let r = |x: i32, y: i32, w: i32, h: i32| Rectangle {
                x: x as i16, y: y as i16, width: w.max(0) as u16, height: h.max(0) as u16,
            };
            let deco = [
                r(0, 0, o.w, e.top),
                r(0, 0, e.left, o.h),
                r(o.w - e.right, 0, e.right, o.h),
                r(0, o.h - e.bottom, o.w, e.bottom),
            ];
            let _ = shape::rectangles(conn, SO::UNION, kind, ClipOrdering::UNSORTED, c.frame, 0, 0, &deco);
        }
        self.halo.invalidate_underlay_shape(win);
    }

    /// True when `c` opts into Modern corners or WM halo shadows (globally or via client atoms).
    #[inline]
    fn client_uses_modern_corners(&self, c: &Client) -> bool {
        self.ui_style == UiStyle::Modern
            || c.window_shape.is_some_and(|s| s.shadow_enable || s.radius_milli_px > 0 || s.g2_enable)
            || c.client_csd_radius.is_some_and(|r| r > 0)
    }

    #[inline]
    fn any_halo_or_modern_active(&self) -> bool {
        self.ui_style == UiStyle::Modern
            || self.clients.values().any(|c| self.client_uses_modern_corners(c))
    }

    /// Resolve effective `(radius_f_px, g2_enable)` for `c` at `outer` / `extents`.
    fn resolved_radius_for_f(&self, c: &Client, outer: Rect, extents: Extents) -> (f32, bool) {
        if self.engine.is_fullscreen_suspended() {
            return (0.0, false);
        }
        let floating = c.kind.framed()
            && !self.is_borderless_fullscreen(c)
            && !c.is_snapped()
            && !c.state.max_h
            && !c.state.max_v
            && !c.state.fullscreen
            && !c.shaped;
        if !floating {
            return (0.0, false);
        }
        let m = self.metrics_of(c);
        let max_px = (frame::MAX_CORNER_LPX as f32 * m.scale).min((outer.w.min(outer.h) / 2).max(0) as f32);
        let g2 = c.window_shape.is_some_and(|s| s.g2_enable);
        let mut r = if let Some(ws) = c.window_shape {
            if ws.radius_milli_px > 0 {
                (ws.radius_milli_px as f32 / 1000.0).clamp(0.0, max_px)
            } else if let Some(cr) = c.client_csd_radius {
                (cr as f32).clamp(0.0, max_px)
            } else if ws.shadow_enable && self.ui_style == UiStyle::Modern {
                m.corner_radius_for_f((outer.w, outer.h), extents, true)
            } else {
                0.0
            }
        } else if let Some(cr) = c.client_csd_radius {
            (cr as f32).clamp(0.0, max_px)
        } else {
            m.corner_radius_for_f(
                (outer.w, outer.h),
                extents,
                extents != Extents::NONE || self.ui_style == UiStyle::Modern,
            )
        };
        if r > 0.0 && (self.ui_style == UiStyle::Modern || g2 || c.window_shape.is_some() || c.client_csd_radius.is_some()) {
            let mut max_patch = outer.w.min(outer.h) / 2;
            if extents != Extents::NONE {
                max_patch = max_patch.min(extents.top);
            }
            r = frame::clamp_corner_radius_for_patch_f(r, max_patch, g2);
        }
        (r, g2)
    }

    /// Size and radius the frame of `c` should be rounded with, `None` for the plain rectangle:
    /// no radius set, a client with its own shape, maximized, fullscreen, snapped/tiled, or
    /// Modern mode while `fullscreen_suspend` is active (`0.00 ns` esports game tax).
    pub fn rounding_for(&self, c: &Client) -> Option<(i32, i32, i32)> {
        self.rounding_for_f(c).map(|(w, h, r)| (w, h, r.round() as i32))
    }

    /// Continuous-radius variant of [`Self::rounding_for`] supporting `0.0..=23.6` lpx on both SSD & CSD.
    pub fn rounding_for_f(&self, c: &Client) -> Option<(i32, i32, f32)> {
        let (r, _) = self.resolved_radius_for_f(c, c.outer, c.extents);
        (r > 0.0).then_some((c.outer.w, c.outer.h, r))
    }

    /// Unified shadow-participation predicate shared by `wm.rs` and `halo.rs` (P2).
    pub fn shadow_participant(&self, c: &Client, outer: Rect, extents: Extents) -> bool {
        if !self.window_shadows
            || self.engine.is_fullscreen_suspended()
            || c.no_wm_shadow
            || c.state.hidden
            || !c.kind.framed()
            || c.kind.is_shell()
            || c.state.fullscreen
            || c.state.maximized()
            || c.is_snapped()
            || c.shaped
            || outer.w < 4
            || outer.h < 4
            || (extents == Extents::NONE && self.monitors.iter().any(|m| outer.w >= m.w && outer.h >= m.h))
        {
            return false;
        }
        self.ui_style == UiStyle::Modern || c.window_shape.is_some_and(|s| s.shadow_enable)
    }

    /// External T91 shadow specification for `c` when floating in Modern mode or opted-in, or `None` (`0/4`).
    fn shadow_spec_for(&self, c: &Client) -> Option<ShadowSpec> {
        if !c.shown || !c.client_mapped || c.state.hidden {
            return None;
        }
        self.shadow_spec_for_rect(c.win, c.outer, c.extents)
    }

    /// Compute T91 shadow spec for `win` at target `outer` and `extents` (before `c.outer` updates).
    fn shadow_spec_for_rect(&self, win: Window, outer: Rect, extents: Extents) -> Option<ShadowSpec> {
        let c = self.clients.get(&win)?;
        if !self.shadow_participant(c, outer, extents) {
            return None;
        }
        let m = self.metrics_of(c);
        let scale = m.scale;
        let pads = nfua_ui::math_ui::t91_shadow_pads(scale);
        let (r_f, g2) = self.resolved_radius_for_f(c, outer, extents);
        let patch = frame::corner_patch_side_for_f(r_f, g2);
        let inset_t = if r_f > 0.0 { patch.min(outer.h / 2 - 1).max(0) } else { 0 };
        let inset_b = if r_f > 0.0 { patch.min(outer.h - inset_t - 1).max(0) } else { 0 };
        Some(ShadowSpec {
            outer,
            pads,
            inset_t,
            inset_b,
            r_f,
            g2,
            active: c.state.focused,
            scale,
        })
    }

    /// Unmap all 4 shadow strips (`0/4`) immediately; call BEFORE `IconicState` / `unmap` / fullscreen.
    fn hide_shadows(&mut self, win: Window) {
        if self.halo.hide_window(&self.x.conn, win, &mut self.clients) {
            self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
        }
    }

    /// Synchronize external 4-side click-through drop shadows for `win` (`4/4` or `0/4`).
    fn sync_shadows(&mut self, win: Window, pre_map: bool) {
        let Some(c) = self.clients.get(&win) else { return };
        let spec = if pre_map {
            if !c.client_mapped || c.state.hidden {
                None
            } else {
                self.shadow_spec_for_rect(win, c.outer, c.extents)
            }
        } else {
            self.shadow_spec_for(c)
        };
        let Some(spec) = spec else {
            self.hide_shadows(win);
            return;
        };
        let scale_pct = pct_of(f64::from(spec.scale));
        let key = ShadowKey {
            outer: spec.outer,
            pads: spec.pads,
            inset_t: spec.inset_t,
            inset_b: spec.inset_b,
            r_milli: (spec.r_f * 1000.0).round() as i32,
            g2: spec.g2,
            active: spec.active,
            scale_pct,
        };
        if !pre_map && c.shadows.shown && c.shadows.applied == Some(key) {
            return;
        }
        let fallback_bg: frame::Rgb = (0, 0, 0);
        let Ok((geoms, _)) = self.halo.prepare_window(
            &self.x.conn,
            win,
            &spec,
            crate::halo::HaloScene {
                clients: &self.clients,
                stacked: &self.stacked,
                monitors: &self.monitors,
                fallback_bg,
            },
        ) else {
            return;
        };
        let grip = self.clients.get(&win).map_or(x11rb::NONE, |c| c.grip);
        {
            let _grab = ServerGrabGuard::acquire(&self.x.conn);
            self.halo.commit_window_grabbed(&self.x.conn, win, grip, &geoms, true, &mut self.clients);
        }
        if let Some(c) = self.clients.get_mut(&win) {
            c.shadows.applied = Some(key);
        }
    }

    /// Hide shadows immediately when a framed window becomes `FULLY_OBSCURED`, restore when visible.
    pub fn on_visibility(&mut self, frame_win: Window, state: Visibility) {
        let Some(&win) = self.frames.get(&frame_win) else { return };
        if state == Visibility::FULLY_OBSCURED {
            self.hide_shadows(win);
        } else if self.clients.get(&win).is_some_and(|c| c.shown && !c.shadows.shown) {
            self.sync_shadows(win, false);
        }
    }

    fn is_window_in_motion(&self, win: Window) -> bool {
        self.drag.is_some_and(|d| d.win == win)
            || self.glued.iter().any(|p| p.win == win)
            || self.physics.contains(win)
    }

    /// Arm a coalesced one-shot `80 ms` settle pass for `win` (`0` wakeups once flushed or while
    /// a fullscreen game is active).
    fn schedule_corner_settle(&mut self, win: Window) {
        if self.engine.is_fullscreen_suspended() {
            return;
        }
        if !self.clients.get(&win).is_some_and(|c| {
            c.shown && !c.shaped && self.client_uses_modern_corners(c) && self.rounding_for(c).is_some()
        }) {
            return;
        }
        self.pending_corner_settle.insert(win);
        self.corner_settle_due = Some(Instant::now() + CORNER_SETTLE_DELAY);
    }

    fn overlapping_corner_windows(&self, area: Rect, skip: Option<Window>, min_pos: Option<usize>) -> Vec<Window> {
        let mut hits = Vec::new();
        for (&w, c) in &self.clients {
            if Some(w) == skip || !c.shown || c.shaped || self.is_window_in_motion(w) || !self.client_uses_modern_corners(c) {
                continue;
            }
            if let Some(floor_pos) = min_pos {
                let Some(pos) = self.stacked.iter().position(|&sw| sw == w) else {
                    continue;
                };
                if pos <= floor_pos {
                    continue;
                }
            }
            let (r_f, g2) = self.resolved_radius_for_f(c, c.outer, c.extents);
            if r_f <= 0.0 {
                continue;
            }
            let patch = frame::corner_patch_side_for_f(r_f, g2);
            let any_hit = Corner::ALL.into_iter().any(|corner| {
                let (lx, ly) = corner.origin(c.outer.w, c.outer.h, patch);
                let cr = Rect::new(c.outer.x + lx - 1, c.outer.y + ly - 1, patch + 2, patch + 2);
                cr.intersect(area).is_some()
            });
            if any_hit {
                hits.push(w);
            }
        }
        hits
    }

    /// Immediately recompose corner pieces in the SAME compose epoch for overlapping windows.
    fn settle_overlapping_corners_now(&mut self, area: Rect, skip: Option<Window>, min_pos: Option<usize>) {
        if !self.any_halo_or_modern_active() || self.engine.is_fullscreen_suspended() {
            return;
        }
        for w in self.overlapping_corner_windows(area, skip, min_pos) {
            self.pending_corner_settle.remove(&w);
            self.settle_modern_corners_now(w);
        }
        if self.pending_corner_settle.is_empty() {
            self.corner_settle_due = None;
        }
    }

    /// True if any visible window stacked ABOVE `win` intersects root-space rectangle `rect`.
    fn corner_occluded_above(&self, win: Window, rect: Rect) -> bool {
        let Some(pos) = self.stacked.iter().position(|&w| w == win) else {
            return false;
        };
        for &above in &self.stacked[pos + 1..] {
            if let Some(c) = self.clients.get(&above) {
                if c.shown && c.outer.intersect(rect).is_some() {
                    return true;
                }
            }
        }
        false
    }

    /// Pipelined capture of the 4 tiny corner boxes directly from `c.frame` (never `root`)
    /// for sampling client corner interior colours, skipping occluded/off-screen corners cleanly.
    fn capture_corner_squares(
        &self,
        win: Window,
        outer: Rect,
        patch: i32,
        exclude: BackdropExclude,
    ) -> [Option<CornerCapture>; 4] {
        let Some(frame_win) = self.clients.get(&win).map(|c| c.frame) else {
            return [None, None, None, None];
        };
        let conn = &self.x.conn;
        let msb_first = conn.setup().image_byte_order == ImageOrder::MSB_FIRST;
        let Some(visible_frame) = outer.intersect(self.screen) else {
            return [None, None, None, None];
        };
        let mut cookies = [None, None, None, None];
        for (i, corner) in Corner::ALL.into_iter().enumerate() {
            let (lx, ly) = corner.origin(outer.w, outer.h, patch);
            let corner_x = outer.x + lx;
            let corner_y = outer.y + ly;
            let box_rect = Rect::new(corner_x, corner_y, patch, patch);
            if exclude != BackdropExclude::None && self.corner_occluded_above(win, box_rect) {
                continue;
            }
            let Some(clamped) = box_rect.intersect(visible_frame) else {
                continue;
            };
            let cw = clamped.w;
            let ch = clamped.h;
            if cw <= 0 || ch <= 0 {
                continue;
            }
            if let Ok(cookie) = conn.get_image(
                ImageFormat::Z_PIXMAP,
                frame_win,
                (clamped.x - outer.x) as i16,
                (clamped.y - outer.y) as i16,
                cw as u16,
                ch as u16,
                !0u32,
            ) {
                cookies[i] = Some((clamped.x - corner_x, clamped.y - corner_y, cw, ch, cookie));
            }
        }
        let mut out = [None, None, None, None];
        for (i, slot) in cookies.into_iter().enumerate() {
            if let Some((rx0, ry0, cw, ch, cookie)) = slot {
                if let Ok(rep) = cookie.reply() {
                    out[i] = CornerCapture::from_x11_zpixmap(rx0, ry0, cw, ch, &rep.data, msb_first);
                }
            }
        }
        out
    }

    fn ensure_corner_pieces(
        conn: &x11rb::rust_connection::RustConnection,
        frame_win: Window,
        pieces: &mut [Window; 4],
        colour: u32,
        click_through: bool,
    ) {
        for piece in pieces.iter_mut() {
            if *piece == x11rb::NONE {
                let Ok(id) = conn.generate_id() else { continue };
                let made = conn.create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    id,
                    frame_win,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new().background_pixel(colour),
                );
                if made.is_ok() {
                    *piece = id;
                    if click_through {
                        let _ = shape::rectangles(conn, SO::SET, SK::INPUT, ClipOrdering::UNSORTED, id, 0, 0, &[]);
                    }
                }
            }
        }
    }

    /// Switch a Modern (Soft) or opted-in window immediately into fast 1-bit corner drag shape
    /// (zero backdrop capture, zero stale corner trails at 144 Hz).
    fn apply_modern_drag_shape(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let (r_f, g2) = self.resolved_radius_for_f(c, c.outer, c.extents);
        if r_f <= 0.0 {
            return;
        }
        let (w, h, r) = (c.outer.w, c.outer.h, r_f.round() as i32);
        let patch = frame::corner_patch_side_for_f(r_f, g2).min(w / 2).min(h / 2);
        let border = self.metrics_of(c).border.min(c.extents.left);
        if c.rounding.applied == Some((w, h, r))
            && c.rounding.g2 == g2
            && c.rounding.phase == CornerPhase::ModernDragShape
            && c.rounding.border == border
        {
            return;
        }
        let frame_win = c.frame;
        let colour = frame::pixel(self.renderer.palette.border(c.state.focused));
        let mut pieces = c.rounding.pieces;
        let rects: Vec<Rectangle> = frame::g2_drag_shape_for_f(w, h, r_f, g2)
            .into_iter()
            .map(x_rect)
            .collect();
        let conn = &self.x.conn;
        let _ = shape::rectangles(conn, SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, frame_win, 0, 0, &rects);
        self.halo.invalidate_underlay_shape(win);
        Self::ensure_corner_pieces(conn, frame_win, &mut pieces, colour, true);
        for (i, corner) in Corner::ALL.into_iter().enumerate() {
            if pieces[i] == x11rb::NONE {
                continue;
            }
            let (x, y) = corner.origin(w, h, patch);
            let aux = ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .width(patch as u32)
                .height(patch as u32)
                .stack_mode(StackMode::ABOVE);
            let _ = conn.configure_window(pieces[i], &aux);
            let band: Vec<Rectangle> = frame::g2_drag_corner_band_for_f(corner, r_f, patch, border, g2)
                .into_iter()
                .map(x_rect)
                .collect();
            let _ = shape::rectangles(conn, SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, pieces[i], 0, 0, &band);
            let _ = shape::rectangles(conn, SO::SET, SK::INPUT, ClipOrdering::UNSORTED, pieces[i], 0, 0, &[]);
            let _ = conn.change_window_attributes(pieces[i], &ChangeWindowAttributesAux::new().background_pixel(colour));
            let _ = conn.map_window(pieces[i]);
            let _ = conn.clear_area(false, pieces[i], 0, 0, 0, 0);
        }
        if let Some(c) = self.clients.get_mut(&win) {
            c.rounding = Rounding {
                pieces,
                applied: Some((w, h, r)),
                r_milli: (r_f * 1000.0).round() as i32,
                g2,
                border,
                phase: CornerPhase::ModernDragShape,
                aa_cache: None,
            };
        }
    }

    /// Paint silky 8-bit anti-aliased G2 curvature-continuous corners from `cache` onto
    /// `pieces[0..4]` and update `c.frame`'s outer AA XShape.
    #[allow(clippy::too_many_arguments)]
    fn paint_modern_aa_corners(
        &self,
        frame_win: Window,
        pieces: &mut [Window; 4],
        w: i32,
        h: i32,
        r_f: f32,
        g2: bool,
        border: i32,
        focused: bool,
        cache: &AaCornerCache,
        shadow_ctx: Option<CornerShadowContext>,
        top_glass: Option<[Rgb; 2]>,
        update_shapes: bool,
    ) {
        let conn = &self.x.conn;
        let depth = conn.setup().roots[self.x.screen].root_depth;
        let msb_first = conn.setup().image_byte_order == ImageOrder::MSB_FIRST;
        let patch = cache.patch;
        let border_rgb = self.renderer.palette.border(focused);
        let title_rgb = if focused {
            self.renderer.palette.title_active
        } else {
            self.renderer.palette.title_inactive
        };
        let border_px = frame::pixel(border_rgb);
        Self::ensure_corner_pieces(conn, frame_win, pieces, border_px, true);

        if update_shapes {
            let rects: Vec<Rectangle> = frame::g2_aa_outer_shape_for_f(w, h, r_f, g2)
                .into_iter()
                .map(x_rect)
                .collect();
            let _ = shape::rectangles(conn, SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, frame_win, 0, 0, &rects);
        }

        for (i, corner) in Corner::ALL.into_iter().enumerate() {
            let piece = pieces[i];
            if piece == x11rb::NONE {
                continue;
            }
            if update_shapes {
                let (x, y) = corner.origin(w, h, patch);
                let aux = ConfigureWindowAux::new()
                    .x(x)
                    .y(y)
                    .width(patch as u32)
                    .height(patch as u32)
                    .stack_mode(StackMode::ABOVE);
                let _ = conn.configure_window(piece, &aux);
                let band: Vec<Rectangle> = frame::g2_aa_corner_piece_shape_for_f(corner, r_f, patch, border, g2)
                    .into_iter()
                    .map(x_rect)
                    .collect();
                let _ = shape::rectangles(conn, SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, piece, 0, 0, &band);
                let _ = shape::rectangles(conn, SO::SET, SK::INPUT, ClipOrdering::UNSORTED, piece, 0, 0, &[]);
            }
            let interior_rgb = if border > 0 && i < 2 {
                top_glass.map_or(title_rgb, |g| g[i])
            } else {
                cache.interiors[i]
            };
            let bgra = frame::render_aa_corner_bgra_for_f(
                corner,
                r_f,
                patch,
                border,
                &cache.backdrops[i],
                if border == 0 { interior_rgb } else { border_rgb },
                interior_rgb,
                msb_first,
                shadow_ctx,
                g2,
            );
            let _ = frame::apply_corner_pixmap(conn, depth, piece, patch, &bgra);
            if update_shapes {
                let _ = conn.map_window(piece);
            }
        }
    }

    /// Capture fresh behind-frame corner backdrops and settle `win` into `ModernSettledAa`.
    fn settle_modern_corners_now(&mut self, win: Window) {
        if self.engine.is_fullscreen_suspended() || self.is_window_in_motion(win) {
            return;
        }
        let Some(c) = self.clients.get(&win) else { return };
        if !self.client_uses_modern_corners(c) {
            return;
        }
        let (r_f, g2) = self.resolved_radius_for_f(c, c.outer, c.extents);
        if r_f <= 0.0 {
            return self.update_rounding(win);
        }
        let (w, h) = (c.outer.w, c.outer.h);
        let r = r_f.round() as i32;
        let r_milli = (r_f * 1000.0).round() as i32;
        let patch = frame::corner_patch_side_for_f(r_f, g2).min(w / 2).min(h / 2);
        let border = self.metrics_of(c).border.min(c.extents.left);
        let outer = c.outer;
        let extents = c.extents;
        let frame_win = c.frame;
        let focused = c.state.focused;
        let shown = c.shown;
        let scale = self.metrics_of(c).scale;
        let client_ready = shown && c.unpainted == x11rb::NONE;
        let prev_phase = c.rounding.phase;
        let prev_cache = c.rounding.aa_cache.clone();
        let mut pieces = c.rounding.pieces;

        if shown
            && self.clients.get(&win).is_some_and(|c| !c.shadows.shown)
            && self.shadow_spec_for_rect(win, outer, extents).is_some()
        {
            self.sync_shadows(win, false);
        }

        let interior_fallback = self.renderer.palette.title_inactive;
        let fallback_bg: frame::Rgb = (0, 0, 0);
        let gpu_backdrops = {
            let scene = crate::halo::HaloScene {
                clients: &self.clients,
                stacked: &self.stacked,
                monitors: &self.monitors,
                fallback_bg,
            };
            self.halo.capture_corner_backdrops(&self.x.conn, scene, win, outer, patch)
        };
        let shadow_spec = self.clients.get(&win).and_then(|c| self.shadow_spec_for_rect(win, c.outer, c.extents));
        let shadow_ctx = shadow_spec.map(|sp| CornerShadowContext {
            outer: sp.outer,
            pads: sp.pads,
            scale: sp.scale,
            active: focused,
            g2: sp.g2,
        });

        let exclude = if !shown {
            BackdropExclude::None
        } else if prev_phase == CornerPhase::ModernDragShape {
            BackdropExclude::DragShape
        } else {
            BackdropExclude::SettledAaShape
        };

        // P4: Only capture `c.frame` for client interior color sampling — NEVER use GetImage(c.frame)
        // as a shadowless corner backdrop fallback!
        let need_interior_capture = client_ready
            && (border == 0 || prev_cache.as_ref().is_none_or(|k| !k.interiors_sampled));
        let captures = if need_interior_capture {
            self.capture_corner_squares(win, outer, patch, exclude)
        } else {
            [None, None, None, None]
        };
        let prev_backdrops = prev_cache
            .as_ref()
            .filter(|k| k.r_milli == r_milli && k.patch == patch && k.outer == (outer.x, outer.y, w, h));
        let used_shadow_ctx = if gpu_backdrops.is_some() { shadow_ctx } else { None };
        let backdrops: [Vec<Rgb>; 4] = if let Some(bds) = gpu_backdrops {
            bds
        } else {
            std::array::from_fn(|i| {
                if let Some(prev) = prev_backdrops {
                    prev.backdrops[i].clone()
                } else {
                    vec![fallback_bg; (patch.max(0) as usize) * (patch.max(0) as usize)]
                }
            })
        };
        let interiors = std::array::from_fn(|i| {
            let fallback = prev_cache.as_ref().map_or(interior_fallback, |cache| cache.interiors[i]);
            if client_ready && (border == 0 || i >= 2) {
                frame::sample_client_corner_interior_f(
                    Corner::ALL[i], r_f, patch, border, captures[i].as_ref(), fallback,
                )
            } else {
                fallback
            }
        });
        let sampled_now = client_ready
            && if border == 0 {
                captures.iter().all(Option::is_some)
            } else {
                captures[2].is_some() && captures[3].is_some()
            };
        let interiors_sampled = sampled_now || prev_cache.as_ref().is_some_and(|k| k.interiors_sampled);
        let cache = AaCornerCache {
            r,
            r_milli,
            patch,
            outer: (outer.x, outer.y, w, h),
            backdrops,
            interiors,
            interiors_sampled,
        };
        let update_shapes = prev_phase != CornerPhase::ModernSettledAa
            || self.clients.get(&win).is_none_or(|c| {
                c.rounding.applied != Some((w, h, r))
                    || c.rounding.r_milli != r_milli
                    || c.rounding.g2 != g2
                    || c.rounding.border != border
            });
        let top_glass = if border > 0 && self.is_title_glass_active() {
            let light = self.renderer.palette.is_light;
            let strength = self.glass_cfg.glass_strength;
            self.renderer
                .sample_glass_top_interiors(outer, border, focused, light, strength)
        } else {
            None
        };
        self.paint_modern_aa_corners(
            frame_win,
            &mut pieces,
            w,
            h,
            r_f,
            g2,
            border,
            focused,
            &cache,
            used_shadow_ctx,
            top_glass,
            update_shapes,
        );
        if update_shapes {
            self.halo.invalidate_underlay_shape(win);
        }
        if let Some(c) = self.clients.get_mut(&win) {
            c.rounding = Rounding {
                pieces,
                applied: Some((w, h, r)),
                r_milli,
                g2,
                border,
                phase: CornerPhase::ModernSettledAa,
                aa_cache: Some(cache),
            };
        }
        let _ = scale;
        if self.corner_desktop.is_none() && shown {
            self.sync_corner_desktop();
        }
    }

    /// Animated wallpaper changes the backdrop under fractional pixels.
    /// Watch the desktop itself, never the root (which includes our own writes).
    fn sync_corner_desktop(&mut self) {
        let wanted = self.any_halo_or_modern_active()
            && self.engine.has_damage()
            && !self.engine.is_fullscreen_suspended()
            && self.clients.values().any(|c| c.shown && c.rounding.phase == CornerPhase::ModernSettledAa);
        let desktop = if wanted {
            self.clients.values().find(|c| c.shown && c.kind == WinType::Desktop).map(|c| c.win)
        } else {
            None
        };
        if desktop == self.corner_desktop.map(|(win, _)| win) {
            return;
        }
        if let Some((_, watch)) = self.corner_desktop.take() {
            let _ = damage::destroy(&self.x.conn, watch);
        }
        if let Some(win) = desktop {
            if let Ok(watch) = self.x.conn.generate_id() {
                if damage::create(&self.x.conn, watch, win, ReportLevel::NON_EMPTY).is_ok() {
                    self.corner_desktop = Some((win, watch));
                }
            }
        }
    }

    pub fn desktop_damaged(&mut self, win: Window, watch: u32) -> bool {
        if self.corner_desktop != Some((win, watch)) {
            return false;
        }
        let _ = damage::subtract(&self.x.conn, watch, x11rb::NONE, x11rb::NONE);
        // Coalesce bursts without postponing an existing deadline. Repainting
        // settled pieces only replaces their pixmaps, never their geometry.
        for (&id, c) in &mut self.clients {
            if c.shown && c.rounding.phase == CornerPhase::ModernSettledAa {
                c.shadows.applied = None;
                self.pending_corner_settle.insert(id);
            }
        }
        let active_motion: Vec<Window> = self
            .pending_corner_settle
            .iter()
            .copied()
            .filter(|&id| self.is_window_in_motion(id))
            .collect();
        for id in active_motion {
            self.pending_corner_settle.remove(&id);
        }
        if !self.pending_corner_settle.is_empty() {
            self.corner_settle_due.get_or_insert_with(|| Instant::now() + Duration::from_millis(16));
        }
        true
    }

    pub fn halo_damaged(&mut self, watch: u32, drawable: Window, area: Rectangle) -> bool {
        let handled = self.halo.on_damage(
            &self.x.conn,
            watch,
            drawable,
            area,
            &self.clients,
            &self.stacked,
        );
        if handled && self.any_halo_or_modern_active() && !self.engine.is_fullscreen_suspended() {
            let owner = self
                .frames
                .get(&drawable)
                .copied()
                .or_else(|| self.clients.contains_key(&drawable).then_some(drawable));
            if let Some(owner_win) = owner {
                if let Some(c) = self.clients.get(&owner_win).filter(|c| c.shown) {
                    let hit = if area.width > 0 && area.height > 0 {
                        Rect::new(
                            c.outer.x + i32::from(area.x),
                            c.outer.y + i32::from(area.y),
                            i32::from(area.width),
                            i32::from(area.height),
                        )
                    } else {
                        c.outer
                    };
                    if let Some(owner_pos) = self.stacked.iter().position(|&w| w == owner_win) {
                        for w in self.overlapping_corner_windows(hit, Some(owner_win), Some(owner_pos)) {
                            self.pending_corner_settle.insert(w);
                        }
                    }
                }
            }
        }
        handled
    }

    fn flush_dirty_halos_inner(&mut self, now: Instant, force: bool) -> bool {
        let fallback: frame::Rgb = (0, 0, 0);
        let scene = crate::halo::HaloScene {
            clients: &self.clients,
            stacked: &self.stacked,
            monitors: &self.monitors,
            fallback_bg: fallback,
        };
        let flushed = self.halo.flush_dirty_with_wins(&self.x.conn, now, force, scene);
        if flushed.is_empty() {
            return false;
        }
        // P4: Recompose overlapping corner pieces in the SAME compose epoch as flushed strips!
        for w in flushed {
            self.pending_corner_settle.remove(&w);
            if !self.is_window_in_motion(w)
                && self.clients.get(&w).is_some_and(|c| c.shown && self.client_uses_modern_corners(c))
            {
                self.settle_modern_corners_now(w);
            }
        }
        if self.pending_corner_settle.is_empty() {
            self.corner_settle_due = None;
        }
        true
    }

    pub fn flush_dirty_halos(&mut self, now: Instant) {
        if self.flush_dirty_halos_inner(now, false) {
            let _ = self.x.conn.flush();
        }
    }

    fn flush_dirty_halos_now(&mut self) {
        let _ = self.flush_dirty_halos_inner(Instant::now(), true);
    }

    pub fn on_client_shape_changed(&mut self, win: Window) {
        self.halo.invalidate_underlay_shape(win);
        if let Some(outer) = self.clients.get(&win).filter(|c| c.shown).map(|c| c.outer) {
            let pos = self.stacked.iter().position(|&w| w == win);
            self.halo.mark_overlapping_dirty(outer, Some(win), &self.stacked, pos);
            self.flush_dirty_halos_now();
        }
    }

    pub fn on_client_bypass_changed(&mut self, win: Window) {
        self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
        if let Some(outer) = self.clients.get(&win).filter(|c| c.shown).map(|c| c.outer) {
            let pos = self.stacked.iter().position(|&w| w == win);
            self.halo.mark_overlapping_dirty(outer, Some(win), &self.stacked, pos);
            self.flush_dirty_halos_now();
            self.settle_overlapping_corners_now(outer, Some(win), pos);
        }
    }

    pub fn on_client_window_shape_changed(&mut self, win: Window, next: Option<WindowShapeHint>) {
        if let Some(c) = self.clients.get_mut(&win) {
            if c.window_shape == next {
                return;
            }
            c.window_shape = next;
            c.rounding.aa_cache = None;
            c.shadows.applied = None;
        } else {
            return;
        }
        self.update_shape(win);
        self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
        if let Some(outer) = self.clients.get(&win).filter(|c| c.shown).map(|c| c.outer) {
            let pos = self.stacked.iter().position(|&w| w == win);
            let dirty_rect = self
                .clients
                .get(&win)
                .and_then(|c| c.shadows.applied)
                .map_or(outer, |k| frame::shadow_bbox(k.outer, k.pads));
            self.halo.mark_overlapping_dirty(dirty_rect, Some(win), &self.stacked, pos);
            self.flush_dirty_halos_now();
        }
    }

    pub fn on_client_no_wm_shadow_changed(&mut self, win: Window, next: bool) {
        if let Some(c) = self.clients.get_mut(&win) {
            if c.no_wm_shadow == next {
                return;
            }
            c.no_wm_shadow = next;
            c.shadows.applied = None;
        } else {
            return;
        }
        self.update_shape(win);
        self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
        if let Some(outer) = self.clients.get(&win).filter(|c| c.shown).map(|c| c.outer) {
            let pos = self.stacked.iter().position(|&w| w == win);
            self.halo.mark_overlapping_dirty(outer, Some(win), &self.stacked, pos);
            self.flush_dirty_halos_now();
        }
    }

    pub fn on_client_csd_radius_changed(&mut self, win: Window, next: Option<u32>) {
        if let Some(c) = self.clients.get_mut(&win) {
            if next.is_some() && next == c.last_written_csd_radius {
                return;
            }
            if c.client_csd_radius == next {
                return;
            }
            c.client_csd_radius = next;
            c.rounding.aa_cache = None;
            c.shadows.applied = None;
        } else {
            return;
        }
        self.update_shape(win);
        self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
        if let Some(outer) = self.clients.get(&win).filter(|c| c.shown).map(|c| c.outer) {
            let pos = self.stacked.iter().position(|&w| w == win);
            self.halo.mark_overlapping_dirty(outer, Some(win), &self.stacked, pos);
            self.flush_dirty_halos_now();
        }
    }

    fn flush_pending_corner_settles(&mut self) {
        if !self.any_halo_or_modern_active() || self.engine.is_fullscreen_suspended() {
            self.pending_corner_settle.clear();
            return;
        }
        let wins: Vec<Window> = self.pending_corner_settle.drain().collect();
        for w in wins {
            if !self.is_window_in_motion(w)
                && self.clients.get(&w).is_some_and(|c| self.client_uses_modern_corners(c))
            {
                self.sync_shadows(w, false);
                self.settle_modern_corners_now(w);
            }
        }
        let _ = self.x.conn.flush();
    }

    /// Bring the frame's bounding shape and corner pieces in line with [`Self::rounding_for`].
    /// Nothing is sent while it is already right (every move of a drag comes through here).
    fn update_rounding(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let (r_f, g2) = self.resolved_radius_for_f(c, c.outer, c.extents);
        let want_f = (r_f > 0.0).then_some((c.outer.w, c.outer.h, r_f));
        let want = want_f.map(|(w, h, r)| (w, h, r.round() as i32));
        let target_echo = (c.extents == Extents::NONE).then(|| want.map_or(0u32, |v| v.2.max(0) as u32));
        let need_echo = target_echo.is_some_and(|val| {
            c.echoed_csd_radius != Some(val)
                && (val != 0 || c.echoed_csd_radius.is_some() || c.client_csd_radius.is_some_and(|r| r != 0))
        });
        if need_echo {
            if let Some(val) = target_echo {
                self.x.set_cardinals(win, self.x.atoms._NFUA_CSD_RADIUS, &[val]);
                if let Some(cm) = self.clients.get_mut(&win) {
                    cm.echoed_csd_radius = Some(val);
                    cm.last_written_csd_radius = Some(val);
                }
            }
        }
        let Some(c) = self.clients.get(&win) else { return };
        let Some((w, h, r_f)) = want_f else {
            if c.rounding.applied.is_some() || c.rounding.phase != CornerPhase::None {
                let _ = shape::mask(&self.x.conn, SO::SET, SK::BOUNDING, c.frame, 0, 0, x11rb::NONE);
                self.hide_corner_pieces(win);
            }
            self.sync_shadows(win, false);
            return;
        };
        let r = r_f.round() as i32;
        let r_milli = (r_f * 1000.0).round() as i32;
        let border = self.metrics_of(c).border.min(c.extents.left);
        let shown = c.shown;
        let frame_win = c.frame;
        let focused = c.state.focused;
        let applied = c.rounding.applied;
        let applied_r_milli = c.rounding.r_milli;
        let applied_g2 = c.rounding.g2;
        let applied_phase = c.rounding.phase;
        let applied_border = c.rounding.border;
        let client_ready = shown && c.unpainted == x11rb::NONE;
        let aa_cache_outer = c.rounding.aa_cache.as_ref().map(|k| k.outer);
        let aa_cache_sampled = c.rounding.aa_cache.as_ref().is_some_and(|k| k.interiors_sampled);
        let outer = (c.outer.x, c.outer.y, w, h);
        let mut pieces = c.rounding.pieces;
        let in_motion = self.is_window_in_motion(win);
        let effective_style = if self.client_uses_modern_corners(c) {
            UiStyle::Modern
        } else {
            self.ui_style
        };
        let phase = desired_corner_phase_for(
            effective_style,
            r,
            self.engine.is_fullscreen_suspended(),
            in_motion,
        );
        match phase {
            CornerPhase::None => {
                if applied.is_some() || applied_phase != CornerPhase::None {
                    let _ = shape::mask(&self.x.conn, SO::SET, SK::BOUNDING, frame_win, 0, 0, x11rb::NONE);
                    self.hide_corner_pieces(win);
                }
                self.hide_shadows(win);
            }
            CornerPhase::ModernDragShape => {
                self.pending_corner_settle.remove(&win);
                self.apply_modern_drag_shape(win);
                if shown {
                    self.sync_shadows(win, false);
                }
            }
            CornerPhase::ModernSettledAa => {
                if applied == Some((w, h, r))
                    && applied_r_milli == r_milli
                    && applied_g2 == g2
                    && applied_phase == CornerPhase::ModernSettledAa
                    && applied_border == border
                    && aa_cache_outer == Some(outer)
                    && (!client_ready || aa_cache_sampled)
                {
                    if shown {
                        self.sync_shadows(win, false);
                    }
                    return;
                }
                if !self.is_window_in_motion(win) {
                    if shown {
                        self.sync_shadows(win, false);
                    }
                    self.settle_modern_corners_now(win);
                }
            }
            CornerPhase::ClassicShape => {
                self.hide_shadows(win);
                if applied == want
                    && applied_phase == CornerPhase::ClassicShape
                    && applied_border == border
                {
                    return;
                }
                let colour = frame::pixel(self.renderer.palette.border(focused));
                let rects: Vec<Rectangle> = frame::squircle_shape(w, h, r).into_iter().map(x_rect).collect();
                let conn = &self.x.conn;
                let _ = shape::rectangles(conn, SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, frame_win, 0, 0, &rects);
                self.halo.invalidate_underlay_shape(win);
                Self::ensure_corner_pieces(conn, frame_win, &mut pieces, colour, false);
                for (i, corner) in Corner::ALL.into_iter().enumerate() {
                    if pieces[i] == x11rb::NONE {
                        continue;
                    }
                    let (x, y) = corner.origin(w, h, r);
                    let aux = ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(r as u32)
                        .height(r as u32)
                        .stack_mode(StackMode::ABOVE);
                    let _ = conn.configure_window(pieces[i], &aux);
                    let band: Vec<Rectangle> = frame::squircle_corner_band(corner, r, border)
                        .into_iter()
                        .map(x_rect)
                        .collect();
                    let _ = shape::rectangles(conn, SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, pieces[i], 0, 0, &band);
                    let _ = conn.change_window_attributes(pieces[i], &ChangeWindowAttributesAux::new().background_pixel(colour));
                    let _ = conn.map_window(pieces[i]);
                    let _ = conn.clear_area(false, pieces[i], 0, 0, 0, 0);
                }
                if let Some(c) = self.clients.get_mut(&win) {
                    c.rounding = Rounding {
                        pieces,
                        applied: want,
                        r_milli: r * 1000,
                        g2: false,
                        border,
                        phase: CornerPhase::ClassicShape,
                        aa_cache: None,
                    };
                }
            }
        }
    }

    fn hide_corner_pieces(&mut self, win: Window) {
        self.pending_corner_settle.remove(&win);
        if self.pending_corner_settle.is_empty() {
            self.corner_settle_due = None;
        }
        let Some(c) = self.clients.get_mut(&win) else { return };
        for p in c.rounding.pieces.into_iter().filter(|&p| p != x11rb::NONE) {
            let _ = self.x.conn.unmap_window(p);
        }
        c.rounding.applied = None;
        c.rounding.r_milli = 0;
        c.rounding.border = 0;
        c.rounding.phase = CornerPhase::None;
        c.rounding.aa_cache = None;
        self.sync_corner_desktop();
        self.halo.invalidate_underlay_shape(win);
    }

    // -----------------------------------------------------------------------------------------
    // Painting
    // -----------------------------------------------------------------------------------------

    pub fn update_title(&mut self, win: Window) {
        let Some((m, r_f, g2)) = self.clients.get(&win).map(|c| {
            let m = self.metrics_of(c);
            let (r_f, g2) = self.resolved_radius_for_f(c, c.outer, c.extents);
            (m, r_f, g2)
        }) else {
            return;
        };
        let glass_active = self.is_title_glass_active();
        let glass_strength = self.glass_cfg.glass_strength.as_u32() as u8;
        let blur_seq = self.wallpaper_blur_seq;
        let light = self.renderer.palette.is_light;
        let Some(c) = self.clients.get_mut(&win).filter(|c| c.extents != Extents::NONE) else { return };
        let (tx, ty, w, h) = m.title_rect(c.outer.w, c.extents);
        let of = |b: Option<(Window, Button)>| b.filter(|b| b.0 == win).map(|b| b.1);
        let hung = c.life == Life::Hung;
        let glass = glass_active.then(|| TitleGlassKey {
            screen_x: c.outer.x + tx,
            screen_y: c.outer.y + ty,
            blur_seq,
            strength: glass_strength,
            corner_r_milli: if r_f > 0.0 { (r_f * 1000.0).round() as i32 } else { 0 },
            border_px: m.border.min(c.extents.left),
            g2,
            light,
        });
        let look = TitleLook {
            w,
            h,
            text: frame::format_title(&c.name, hung),
            icon: c.icon.clone().filter(|_| self.look.show_icon),
            side: m.side,
            style: m.style,
            align: self.look.title_align,
            scale_pct: pct_of(f64::from(m.scale)),
            active: c.state.focused,
            hung,
            maximized: c.state.maximized(),
            buttons: buttons_of(c),
            hover: of(self.hover),
            pressed: of(self.pressed),
            glass,
        };
        if c.painted.as_ref() == Some(&look) {
            return;
        }
        match self.renderer.paint(&self.x.conn, c.title, &look, &m) {
            Ok(()) => c.painted = Some(look),
            Err(e) => debug(&e),
        }
    }

    fn update_border(&mut self, win: Window) {
        if !self.engine.is_fullscreen_suspended()
            && self.clients.get(&win).is_some_and(|c| self.client_uses_modern_corners(c))
        {
            self.sync_shadows(win, false);
        }
        let Some(c) = self.clients.get(&win) else { return };
        let aux = if c.extents == Extents::NONE {
            // Nothing of the frame is ever visible: no background, no flash on map.
            ChangeWindowAttributesAux::new().background_pixmap(BackPixmap::NONE)
        } else {
            let colour = self.renderer.palette.border(c.state.focused);
            ChangeWindowAttributesAux::new().background_pixel(frame::pixel(colour))
        };
        let _ = self.x.conn.change_window_attributes(c.frame, &aux);
        if c.extents != Extents::NONE {
            let _ = self.x.conn.clear_area(false, c.frame, 0, 0, 0, 0);
        }
        let c_shown = c.shown;
        let c_outer = c.outer;
        let c_focused = c.state.focused;
        let c_border = c.rounding.border;
        let c_g2 = c.rounding.g2;
        if c.rounding.applied.is_some() {
            if c.rounding.phase == CornerPhase::ModernSettledAa {
                if let (Some((w, h, _)), Some(cache)) = (c.rounding.applied, c.rounding.aa_cache.as_ref()) {
                    let r_f = self.rounding_for_f(c).map_or(cache.r as f32, |v| v.2);
                    let shadow_ctx = self.shadow_spec_for(c).map(|sp| CornerShadowContext {
                        outer: sp.outer,
                        pads: sp.pads,
                        scale: sp.scale,
                        active: c_focused,
                        g2: sp.g2,
                    });
                    let top_glass = if c_border > 0 && self.is_title_glass_active() {
                        let light = self.renderer.palette.is_light;
                        let strength = self.glass_cfg.glass_strength;
                        self.renderer.sample_glass_top_interiors(
                            c_outer, c_border, c_focused, light, strength,
                        )
                    } else {
                        None
                    };
                    let mut pieces = c.rounding.pieces;
                    self.paint_modern_aa_corners(
                        c.frame,
                        &mut pieces,
                        w,
                        h,
                        r_f,
                        c_g2,
                        c_border,
                        c_focused,
                        cache,
                        shadow_ctx,
                        top_glass,
                        false,
                    );
                    if c_shown {
                        let pos = self.stacked.iter().position(|&w| w == win);
                        self.halo.mark_overlapping_dirty(c_outer, Some(win), &self.stacked, pos);
                    }
                    return;
                } else if c_shown && !self.is_window_in_motion(win) {
                    self.settle_modern_corners_now(win);
                    return;
                }
            }
            let colour = frame::pixel(self.renderer.palette.border(c_focused));
            let aux = ChangeWindowAttributesAux::new().background_pixel(colour);
            for p in c.rounding.pieces.into_iter().filter(|&p| p != x11rb::NONE) {
                let _ = self.x.conn.change_window_attributes(p, &aux);
                let _ = self.x.conn.clear_area(false, p, 0, 0, 0, 0);
            }
        }
        if c_shown {
            let pos = self.stacked.iter().position(|&w| w == win);
            self.halo.mark_overlapping_dirty(c_outer, Some(win), &self.stacked, pos);
        }
    }

    /// Theme, font or title height changed.
    pub fn repaint_all(&mut self) {
        for w in self.list.clone() {
            if let Some(c) = self.clients.get_mut(&w) {
                c.painted = None;
            }
            self.update_title(w);
            self.update_border(w);
        }
    }

    pub fn set_hover(&mut self, now: Option<(Window, Button)>) {
        if self.hover == now {
            return;
        }
        let old = std::mem::replace(&mut self.hover, now);
        for (w, _) in old.into_iter().chain(now) {
            self.update_title(w);
        }
        match now {
            Some((w, Button::Maximize))
                if self.conf.edge_snap
                    && self.conf.snap_layouts_hover
                    && self.drag.is_none()
                    && self.pressed.is_none()
                    && self.clients.get(&w).is_some_and(Client::can_snap) =>
            {
                self.flyout_leave_due = None;
                if self.flyout.as_ref().is_none_or(|f| f.target != w) {
                    self.max_hover_due = Some((w, Instant::now() + MAX_HOVER_DELAY));
                }
            }
            _ => {
                self.max_hover_due = None;
                if self.flyout.as_ref().is_some_and(|f| !f.keyboard_mode) {
                    self.flyout_leave_due = Some(Instant::now() + FLYOUT_LEAVE_GRACE);
                }
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Stacking
    // -----------------------------------------------------------------------------------------

    fn ancestors(&self, win: Window) -> Vec<Window> {
        transient_ancestors(&self.clients, win)
    }

    /// A fullscreen window covers docks unless another window or the shell is being used on the same
    /// monitor.
    fn fullscreen_on_top(&self, c: &Client) -> bool {
        let here = self.monitor_of(c.outer);
        let dock = self.focused_dock.and_then(|d| self.clients.get(&d)).map(|d| d.outer);
        if self.shell_popups.values().copied().chain(dock).any(|r| self.monitor_of(r) == here) {
            return false;
        }
        // With nothing but the wallpaper in focus the window raised last counts as the one in use.
        let used = self.focus.and_then(|f| self.clients.get(&f)).filter(|f| !f.kind.is_shell()).or_else(|| {
            self.raised.iter().rev().filter_map(|w| self.clients.get(w)).find(|o| {
                o.kind.framed() && self.should_show(o) && self.monitor_of(o.outer) == here
            })
        });
        used.is_none_or(|f| {
            f.win == c.win || self.ancestors(f.win).contains(&c.win) || self.monitor_of(f.outer) != here
        })
    }

    /// Query the X server's authenticated local client PID for `win` via XRes.
    fn xres_pid(&self, win: Window) -> Option<u32> {
        let spec = ClientIdSpec {
            client: win,
            mask: ClientIdMask::LOCAL_CLIENT_PID,
        };
        res::query_client_ids(&self.x.conn, &[spec])
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| {
                r.ids
                    .into_iter()
                    .find_map(|id| id.value.first().copied().filter(|&p| p > 1))
            })
    }

    /// Verify via XRes that `win` belongs to a same-UID NFUA shell binary (shell popups, security
    /// surfaces).
    fn is_trusted_nfua_client(&self, win: Window) -> bool {
        let Some(pid) = self.xres_pid(win) else {
            return false;
        };
        let proc_dir = std::path::PathBuf::from(format!("/proc/{pid}"));
        let Ok(meta) = std::fs::metadata(&proc_dir) else {
            return false;
        };
        if meta.uid() != paths::effective_uid() {
            return false;
        }
        let exe_name = std::fs::read_link(proc_dir.join("exe"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
        let comm_name = std::fs::read_to_string(proc_dir.join("comm"))
            .ok()
            .map(|s| s.trim().to_string());
        let in_test = paths::in_test();
        exe_name
            .as_deref()
            .is_some_and(|n| is_trusted_shell_binary_name(n, in_test))
            || comm_name
                .as_deref()
                .is_some_and(|n| is_trusted_shell_binary_name(n, in_test))
    }

    /// A window that manages itself appeared. Those of the shell bring the taskbar back over a
    /// fullscreen window while they are open.
    pub fn popup_mapped(&mut self, win: Window) {
        if self.clients.contains_key(&win) || self.frames.contains_key(&win) {
            return;
        }
        if self.x.get32(win, self.x.atoms._NFUA_SHELL_POPUP, AtomEnum::CARDINAL, 1) != [1] {
            return;
        }
        if !self.is_trusted_nfua_client(win) {
            return;
        }
        let attrs = self.x.conn.get_window_attributes(win).ok().and_then(|c| c.reply().ok());
        let geo = self.x.conn.get_geometry(win).ok().and_then(|c| c.reply().ok());
        if let (Some(MapState::VIEWABLE), Some(g)) = (attrs.map(|a| a.map_state), geo) {
            let r = Rect::new(g.x.into(), g.y.into(), g.width.into(), g.height.into());
            self.shell_popups.insert(win, r);
            self.restack();
        }
    }

    pub fn popup_gone(&mut self, win: Window) {
        if self.shell_popups.remove(&win).is_some() {
            self.restack();
        }
    }

    /// The keyboard went into a dock, or left it.
    pub fn set_focused_dock(&mut self, dock: Option<Window>) {
        if self.focused_dock != dock {
            self.focused_dock = dock;
            self.restack();
        }
    }

    /// Raise `win` together with its parent and sibling dialogs.
    pub fn raise(&mut self, win: Window) {
        let top = self.ancestors(win).last().copied().unwrap_or(win);
        let (mut group, mut rest): (Vec<Window>, Vec<Window>) =
            self.raised.iter().partition(|&&w| w == top || self.ancestors(w).contains(&top));
        group.retain(|&w| w != win);
        rest.extend(group);
        if self.clients.contains_key(&win) {
            rest.push(win);
        }
        self.raised = rest;
        self.restack();
    }

    pub fn lower(&mut self, win: Window) {
        self.raised.retain(|&w| w != win);
        self.raised.insert(0, win);
        self.restack();
    }

    /// Place `win` directly above or below `sibling` in raise order.
    pub fn stack_beside(&mut self, win: Window, sibling: Window, above: bool) {
        if win == sibling || !self.clients.contains_key(&sibling) {
            return;
        }
        self.raised.retain(|&w| w != win);
        let at = self.raised.iter().position(|&w| w == sibling).unwrap_or(0);
        self.raised.insert(at + usize::from(above), win);
        self.restack();
    }

    /// Push the wanted order to the server, touching only frames that really move. Everything goes
    /// below the ceiling window, so menus, OSDs and the lock screen are never covered.
    pub fn restack(&mut self) {
        let items: Vec<stack::Item> = self
            .raised
            .iter()
            .filter_map(|w| self.clients.get(w))
            .map(|c| stack::Item {
                win: c.win,
                layer: stack::popup_layer(
                    c.layer(self.is_borderless_fullscreen(c), self.fullscreen_on_top(c)),
                    c.kind == WinType::Popup && self.fullscreen_blocks_focus(c.win),
                ),
                parent: c.transient_for,
            })
            .collect();
        let new = stack::order(&items);
        if new == self.stacked {
            return;
        }
        // P4: Restack frames + strips and flush affected shadow strips atomically inside ServerGrabGuard.
        {
            let _grab = ServerGrabGuard::acquire(&self.x.conn);
            for i in stack::changed_span(&self.stacked, &new).rev() {
                // Frame -> resize ring -> 4 shadow strips [T, B, L, R] stay stacked together.
                let above = new.get(i + 1).map_or(self.x.check, |w| {
                    let oc = &self.clients[w];
                    oc.shadows
                        .strips
                        .iter()
                        .rev()
                        .copied()
                        .find(|&s| s != x11rb::NONE)
                        .unwrap_or(oc.grip)
                });
                let c = &self.clients[&new[i]];
                let mut prev = above;
                for w in std::iter::once(c.frame)
                    .chain(std::iter::once(c.grip))
                    .chain(c.shadows.strips.into_iter().filter(|&s| s != x11rb::NONE))
                {
                    let aux = ConfigureWindowAux::new().sibling(prev).stack_mode(StackMode::BELOW);
                    let _ = self.x.conn.configure_window(w, &aux);
                    prev = w;
                }
            }
            self.x.set_windows(self.x.root, self.x.atoms._NET_CLIENT_LIST_STACKING, &new);
            self.stacked = new;
            self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
            self.halo.mark_all_dirty();
            if self.any_halo_or_modern_active() && !self.engine.is_fullscreen_suspended() {
                let fallback: frame::Rgb = (0, 0, 0);
                let scene = crate::halo::HaloScene {
                    clients: &self.clients,
                    stacked: &self.stacked,
                    monitors: &self.monitors,
                    fallback_bg: fallback,
                };
                let _ = self.halo.flush_dirty_with_wins(&self.x.conn, Instant::now(), true, scene);
            }
        }
        self.bump_glass_backdrop_gen();
        if self.any_halo_or_modern_active() && !self.engine.is_fullscreen_suspended() {
            let visible_modern: Vec<Window> = self
                .stacked
                .iter()
                .copied()
                .filter(|w| {
                    self.clients.get(w).is_some_and(|c| {
                        c.shown
                            && !c.shaped
                            && self.client_uses_modern_corners(c)
                            && self.rounding_for(c).is_some()
                    })
                })
                .collect();
            for w in visible_modern {
                self.pending_corner_settle.remove(&w);
                self.settle_modern_corners_now(w);
            }
            if self.pending_corner_settle.is_empty() {
                self.corner_settle_due = None;
            }
        }
        if let Some(f) = self.focus {
            self.update_grab(f);
        }
    }

    fn update_client_list(&self) {
        self.x.set_windows(self.x.root, self.x.atoms._NET_CLIENT_LIST, &self.list);
        let live: Vec<Window> = self.stacked.iter().copied().filter(|w| self.clients.contains_key(w)).collect();
        self.x.set_windows(self.x.root, self.x.atoms._NET_CLIENT_LIST_STACKING, &live);
    }

    // -----------------------------------------------------------------------------------------
    // Visibility, desktops, minimize
    // -----------------------------------------------------------------------------------------

    fn should_show(&self, c: &Client) -> bool {
        !c.state.hidden
            && c.on_desktop(self.desktop)
            && !(self.showing_desktop && c.kind.framed())
            && !self.ancestors(c.win).iter().any(|p| self.clients[p].state.hidden)
    }

    /// Map what has to be visible (top first), then unmap the rest, so nothing flashes in between.
    pub fn sync_visibility(&mut self) {
        let order: Vec<Window> = self.raised.iter().rev().copied().collect();
        let (show, hide): (Vec<Window>, Vec<Window>) =
            order.into_iter().partition(|w| self.should_show(&self.clients[w]));
        let has_fs_showing = show.iter().any(|w| {
            self.clients.get(w).is_some_and(|c| {
                !c.kind.is_shell() && (c.state.fullscreen || self.is_borderless_fullscreen(c))
            })
        });
        if has_fs_showing {
            self.suspend_for_fullscreen_now();
        }
        let mut vis_changed = false;
        for w in show {
            let need_map = {
                let Some(c) = self.clients.get_mut(&w) else { continue };
                if !c.client_mapped {
                    c.client_mapped = true;
                    let _ = self.x.conn.map_window(w);
                }
                !c.shown
            };
            if need_map {
                self.sync_shadows(w, true);
                if self.clients.get(&w).is_some_and(|c| self.client_uses_modern_corners(c))
                    && !self.engine.is_fullscreen_suspended()
                {
                    self.settle_modern_corners_now(w);
                }
                if let Some(c) = self.clients.get_mut(&w) {
                    c.shown = true;
                    vis_changed = true;
                    let frame = c.frame;
                    self.write_wm_state(w, WM_STATE_NORMAL);
                    let _ = self.x.conn.map_window(frame);
                }
                self.update_grip(w);
                self.recheck.insert(w);
            }
        }
        for w in hide {
            self.drop_redirect(w);
            // Zero-Orphan rule: ALWAYS hide 4/4 -> 0/4 shadows BEFORE IconicState(3) and Unmap!
            self.hide_shadows(w);
            let Some(c) = self.clients.get_mut(&w) else { continue };
            if c.shown {
                c.shown = false;
                vis_changed = true;
                let _ = self.x.conn.unmap_window(c.frame);
                self.update_grip(w);
            }
            let Some(c) = self.clients.get_mut(&w) else { continue };
            if c.state.hidden {
                if c.client_mapped {
                    c.client_mapped = false;
                    c.ignore_unmaps += 1;
                    let _ = self.x.conn.unmap_window(w);
                }
                self.write_wm_state(w, WM_STATE_ICONIC);
            } else {
                self.write_wm_state(w, WM_STATE_NORMAL);
            }
        }
        if vis_changed {
            self.sync_corner_desktop();
            self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
            self.halo.mark_all_dirty();
            self.flush_dirty_halos_now();
            self.bump_glass_backdrop_gen();
            if self.any_halo_or_modern_active() && !self.engine.is_fullscreen_suspended() {
                let visible_modern: Vec<Window> = self
                    .stacked
                    .iter()
                    .copied()
                    .filter(|w| {
                        self.clients.get(w).is_some_and(|c| {
                            c.shown
                                && !c.shaped
                                && self.client_uses_modern_corners(c)
                                && self.rounding_for(c).is_some()
                        })
                    })
                    .collect();
                for w in visible_modern {
                    self.pending_corner_settle.remove(&w);
                    self.settle_modern_corners_now(w);
                }
                if self.pending_corner_settle.is_empty() {
                    self.corner_settle_due = None;
                }
            }
        }
        if self.focus.is_some_and(|f| !self.clients.get(&f).is_some_and(|c| c.shown)) {
            self.focus_next(None);
        }
    }

    pub fn minimize(&mut self, win: Window) {
        if self.clients.get(&win).is_some_and(|c| !c.kind.is_shell() && !c.state.hidden) {
            self.close_flyout();
            self.set_state(win, |s| s.hidden = true);
        }
    }

    pub fn showing_desktop(&mut self, on: bool) {
        if self.showing_desktop != on {
            self.close_flyout();
            self.showing_desktop = on;
            self.x.set_cardinals(self.x.root, self.x.atoms._NET_SHOWING_DESKTOP, &[u32::from(on)]);
            self.sync_visibility();
        }
    }

    /// `Super+M`: minimize all normal visible windows on the current desktop and record them so
    /// `Super+Shift+M` can restore them in stacking order.
    pub fn minimize_all(&mut self) {
        let order = if self.stacked.is_empty() { &self.raised } else { &self.stacked };
        let targets = minimize_all_targets(&self.clients, order, self.desktop);
        if targets.is_empty() {
            return;
        }
        self.close_flyout();
        self.minimized_all_stack = targets.clone();
        self.minimized_others = None;
        for &w in &targets {
            self.remember(w);
            if let Some(c) = self.clients.get_mut(&w) {
                c.state.hidden = true;
            }
            self.write_state(w);
            self.update_alt_drag_grab(w);
            self.recheck.insert(w);
        }
        self.update_struts();
        self.sync_visibility();
        self.update_fullscreen_active();
    }

    /// `Super+Shift+M`: restore the windows minimized by `Super+M` (or fall back to all currently
    /// iconified normal windows on the current desktop), preserving stacking order and focusing
    /// the top restored window.
    pub fn restore_minimized_all(&mut self) {
        let order = if self.stacked.is_empty() { &self.raised } else { &self.stacked };
        let to_restore = restore_minimized_all_targets(
            &self.clients,
            order,
            self.desktop,
            &self.minimized_all_stack,
        );
        self.minimized_all_stack.clear();
        if to_restore.is_empty() {
            return;
        }
        self.close_flyout();
        if self.showing_desktop {
            self.showing_desktop(false);
        }
        let mut unhidden = Vec::new();
        for &w in &to_restore {
            for p in hidden_ancestors(&self.clients, w) {
                if !unhidden.contains(&p) {
                    unhidden.push(p);
                }
            }
            if !unhidden.contains(&w) {
                unhidden.push(w);
            }
        }
        for &w in &unhidden {
            if let Some(c) = self.clients.get_mut(&w) {
                c.state.hidden = false;
            }
            self.write_state(w);
            self.update_alt_drag_grab(w);
            self.recheck.insert(w);
        }
        raise_windows_in_order(&mut self.raised, &to_restore);
        self.update_struts();
        self.restack();
        self.sync_visibility();
        self.update_fullscreen_active();
        let top = to_restore.iter().rev().copied().find(|w| {
            self.clients
                .get(w)
                .is_some_and(|c| c.shown && c.focusable() && c.kind.takes_focus_on_map())
        });
        if let Some(w) = top {
            self.set_focus(Some(w));
        }
    }

    /// `Super+Home`: minimize all other normal visible windows on the current desktop while keeping
    /// `active` focused, or restore those remembered windows behind `active` when pressed again.
    pub fn minimize_others_toggle(&mut self, active: Window) {
        let order = if self.stacked.is_empty() { &self.raised } else { &self.stacked };
        match plan_minimize_others_toggle(
            &self.clients,
            order,
            self.desktop,
            active,
            self.minimized_others.as_ref(),
        ) {
            MinimizeOthersDecision::Minimize(others) => {
                self.close_flyout();
                for &w in &others {
                    self.remember(w);
                    if let Some(c) = self.clients.get_mut(&w) {
                        c.state.hidden = true;
                    }
                    self.write_state(w);
                    self.update_alt_drag_grab(w);
                    self.recheck.insert(w);
                }
                self.minimized_others = Some((active, others));
                self.update_struts();
                self.sync_visibility();
                self.update_fullscreen_active();
                self.set_focus(Some(active));
            }
            MinimizeOthersDecision::Restore(to_restore) => {
                self.close_flyout();
                self.minimized_others = None;
                let mut unhidden = Vec::new();
                for &w in &to_restore {
                    for p in hidden_ancestors(&self.clients, w) {
                        if !unhidden.contains(&p) {
                            unhidden.push(p);
                        }
                    }
                    if !unhidden.contains(&w) {
                        unhidden.push(w);
                    }
                }
                for &w in &unhidden {
                    if let Some(c) = self.clients.get_mut(&w) {
                        c.state.hidden = false;
                    }
                    self.write_state(w);
                    self.update_alt_drag_grab(w);
                    self.recheck.insert(w);
                }
                splice_windows_below(&mut self.raised, active, &to_restore);
                self.update_struts();
                self.restack();
                self.sync_visibility();
                self.update_fullscreen_active();
                self.set_focus(Some(active));
            }
            MinimizeOthersDecision::None => {}
        }
    }

    pub fn switch_desktop(&mut self, d: u32) {
        if d >= self.desktops || d == self.desktop {
            return;
        }
        self.close_flyout();
        self.desktop = d;
        self.x.set_cardinals(self.x.root, self.x.atoms._NET_CURRENT_DESKTOP, &[d]);
        self.showing_desktop(false);
        self.sync_visibility();
        self.update_fullscreen_active();
        // Coming from an empty desktop nothing (or only the wallpaper) holds the focus.
        let idle = self.focus.and_then(|f| self.clients.get(&f)).is_none_or(|c| c.kind.is_shell());
        if idle {
            self.focus_next(None);
        }
    }

    pub fn set_desktop_count(&mut self, n: u32) {
        let n = n.clamp(1, MAX_DESKTOPS);
        if n == self.desktops {
            return;
        }
        if n < self.desktops {
            self.x.drop_gtk_workareas(n..self.desktops);
        }
        self.desktops = n;
        for w in self.list.clone() {
            let Some(c) = self.clients.get_mut(&w) else { continue };
            if c.desktop.is_some_and(|d| d >= n) {
                c.desktop = Some(n - 1);
                self.write_desktop(w);
            }
        }
        self.desktop = self.desktop.min(n - 1);
        self.x.publish_desktops(n, self.desktop);
        self.publish_workarea();
        self.sync_visibility();
        self.update_fullscreen_active();
    }

    /// Move a window and its dialogs to desktop `d` (`None` = all).
    pub fn send_to_desktop(&mut self, win: Window, d: Option<u32>) {
        if d.is_some_and(|d| d >= self.desktops) {
            return;
        }
        for w in self.list.clone() {
            if w != win && !self.ancestors(w).contains(&win) {
                continue;
            }
            if let Some(c) = self.clients.get_mut(&w).filter(|c| !c.kind.is_shell()) {
                c.desktop = d;
                self.write_desktop(w);
            }
        }
        self.sync_visibility();
        self.update_fullscreen_active();
    }

    // -----------------------------------------------------------------------------------------
    // States and properties
    // -----------------------------------------------------------------------------------------

    /// Change `_NET_WM_STATE` through `f` and bring geometry, stacking and visibility in line.
    pub fn set_state(&mut self, win: Window, f: impl FnOnce(&mut State)) {
        self.remember(win);
        let Some(c) = self.clients.get_mut(&win) else { return };
        let old = c.state;
        let mut new = old;
        f(&mut new);
        if !c.can_maximize() {
            // Never start maximizing such a window, but always allow leaving the state.
            new.max_h &= old.max_h;
            new.max_v &= old.max_v;
        }
        if c.kind.is_shell() {
            (new.hidden, new.fullscreen) = (false, false);
        }
        if new.above && new.below {
            (new.above, new.below) = (!old.above, !old.below);
        }
        if new == old {
            return;
        }
        c.state = new;
        if (new.max_h && !old.max_h) || (new.max_v && !old.max_v) {
            c.snap = None;
            c.tile = None;
        }
        if (old.hidden, old.fullscreen, old.max_h, old.max_v) != (new.hidden, new.fullscreen, new.max_h, new.max_v)
            || self.flyout.as_ref().is_some_and(|f| f.target == win)
        {
            self.close_flyout();
        }
        let will_suspend = new.fullscreen
            && self
                .clients
                .get(&win)
                .is_some_and(|c| !c.kind.is_shell() && self.should_show(c));
        if will_suspend {
            // Before anything else: a game must never run through an off-screen pixmap or carry shadows.
            self.suspend_for_fullscreen_now();
        } else if new.fullscreen {
            // Hidden or other-desktop fullscreen: drop only its own redirect & shadows without
            // suspending the currently active desktop's shadows.
            self.drop_redirect(win);
            self.hide_shadows(win);
        } else if new.hidden || new.maximized() {
            self.hide_shadows(win);
        }
        self.write_state(win);
        let geometry = (old.fullscreen, old.max_h, old.max_v) != (new.fullscreen, new.max_h, new.max_v);
        if geometry {
            self.apply_geometry(win, false);
            self.update_title(win);
        }
        if (old.hidden, old.sticky) != (new.hidden, new.sticky) {
            self.update_struts();
            self.sync_visibility();
        }
        if geometry || (old.above, old.below) != (new.above, new.below) {
            self.restack();
        }
        self.update_alt_drag_grab(win);
        self.update_fullscreen_active();
        self.recheck.insert(win);
    }

    pub fn toggle_maximize(&mut self, win: Window) {
        self.with_motion(None, |wm| {
            wm.set_state(win, |s| {
                let on = !s.maximized();
                (s.max_h, s.max_v) = (on, on);
            });
        });
    }

    pub fn write_state(&self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let (conn, a) = (&self.x.conn, &self.x.atoms);
        let _ = conn.change_property32(
            PropMode::REPLACE, win, a._NET_WM_STATE, AtomEnum::ATOM, &c.state.to_atoms(a),
        );
        self.write_restore(win);
    }

    /// Keep what a successor needs to bring the floating geometry and the snap zone back.
    fn write_restore(&self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let (conn, a) = (&self.x.conn, &self.x.atoms);
        let words = |r: Rect| [r.x as u32, r.y as u32, r.w as u32, r.h as u32];
        if c.is_normal() {
            let _ = conn.delete_property(win, a._NFUA_WM_RESTORE);
        } else if c.is_snapped() {
            self.x.set_cardinals(win, a._NFUA_WM_RESTORE, &[words(c.float), words(c.outer)].concat());
        } else {
            self.x.set_cardinals(win, a._NFUA_WM_RESTORE, &words(c.float));
        }
        match c.snap {
            Some(z) => self.x.set_cardinals(win, a._NFUA_WM_SNAP, &[z.code()]),
            None => {
                let _ = conn.delete_property(win, a._NFUA_WM_SNAP);
            }
        }
    }

    fn write_wm_state(&self, win: Window, state: u32) {
        let a = self.x.atoms.WM_STATE;
        let _ = self.x.conn.change_property32(PropMode::REPLACE, win, a, a, &[state, x11rb::NONE]);
    }

    fn write_desktop(&self, win: Window) {
        if let Some(c) = self.clients.get(&win) {
            self.x.set_cardinals(win, self.x.atoms._NET_WM_DESKTOP, &[c.desktop.unwrap_or(ALL_DESKTOPS)]);
        }
    }

    pub fn write_allowed_actions(&self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let a = &self.x.atoms;
        let mut v = vec![a._NET_WM_ACTION_CLOSE];
        if !c.kind.is_shell() {
            v.extend([
                a._NET_WM_ACTION_MOVE, a._NET_WM_ACTION_FULLSCREEN, a._NET_WM_ACTION_CHANGE_DESKTOP,
                a._NET_WM_ACTION_ABOVE, a._NET_WM_ACTION_BELOW,
            ]);
        }
        if c.can_resize() {
            v.push(a._NET_WM_ACTION_RESIZE);
        }
        if c.can_minimize() {
            v.push(a._NET_WM_ACTION_MINIMIZE);
        }
        if c.can_maximize() {
            v.extend([a._NET_WM_ACTION_MAXIMIZE_HORZ, a._NET_WM_ACTION_MAXIMIZE_VERT]);
        }
        let _ = self.x.conn.change_property32(
            PropMode::REPLACE, win, a._NET_WM_ALLOWED_ACTIONS, AtomEnum::ATOM, &v,
        );
    }

    /// Ask the client to close, or disconnect it when it does not speak `WM_DELETE_WINDOW`.
    ///
    /// The request goes along with a ping. When that stays unanswered the title says so, and closing
    /// once more opens a detached `End Process / Wait` dialog without blocking the WM loop.
    pub fn close(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        if c.life == Life::Hung {
            if self.xres_pid(win).is_some_and(crate::hung::pid_is_stopped) {
                self.set_life(win, Life::Fine);
                return;
            }
            self.open_hung_dialog(win);
            return;
        }
        if !c.protocols.delete {
            let _ = self.x.conn.kill_client(win);
            return;
        }
        let ping = c.protocols.ping && c.life == Life::Fine;
        // The click, key or message that asked for this already brought a timestamp: no round trip.
        let time = self.cached_server_time();
        self.send_protocol(win, self.x.atoms.WM_DELETE_WINDOW, time, [0; 3]);
        if ping {
            self.send_protocol(win, self.x.atoms._NET_WM_PING, time, [win, 0, 0]);
            if let Some(c) = self.clients.get_mut(&win) {
                c.life = Life::Asked(Instant::now());
            }
        }
    }

    fn open_hung_dialog(&mut self, win: Window) {
        let Some(title) = self.clients.get(&win).map(|c| c.name.clone()) else { return };
        // Prefer the server-authenticated XRes PID instead of untrusted client `_NET_WM_PID`.
        // When XRes reports no local PID (remote/sandboxed/unavailable), pass 0 so the helper
        // falls back safely to `XKillClient` without signaling an arbitrary host PID.
        let pid = self.xres_pid(win).unwrap_or(0);
        self.hung_dialogs.spawn(win, pid, &title);
    }

    pub fn pong(&mut self, win: Window) {
        self.set_life(win, Life::Fine);
    }

    fn set_life(&mut self, win: Window, life: Life) {
        if let Some(c) = self.clients.get_mut(&win) {
            let old = c.life;
            c.life = life;
            if old != life && (old == Life::Hung || life == Life::Hung) {
                c.painted = None;
            }
            self.update_title(win);
            if old == Life::Hung && life != Life::Hung {
                self.hung_dialogs.dismiss(win);
            }
        }
    }

    fn send_protocol(&self, win: Window, what: u32, time: u32, more: [u32; 3]) {
        let data = [what, time, more[0], more[1], more[2]];
        let ev = ClientMessageEvent::new(32, win, self.x.atoms.WM_PROTOCOLS, data);
        let _ = self.x.conn.send_event(false, win, EventMask::NO_EVENT, ev);
    }

    /// Record a non-zero server timestamp from an incoming X11 event.
    pub fn note_server_time(&mut self, time: u32) {
        if time != 0 {
            self.last_server_time = time;
        }
    }

    /// Fresh server timestamp; events read on the way are handled later in order.
    fn server_time(&mut self) -> u32 {
        let queue = &mut self.queue;
        let t = self.x.server_time(&mut |e| queue.push_back(e)).unwrap_or(CURRENT_TIME);
        self.note_server_time(t);
        t
    }

    /// Cached server timestamp from recent X11 events, falling back to a live round-trip only when
    /// no timestamped event has arrived yet.
    fn cached_server_time(&mut self) -> u32 {
        if self.last_server_time != 0 {
            self.last_server_time
        } else {
            self.server_time()
        }
    }

    // -----------------------------------------------------------------------------------------
    // Focus
    // -----------------------------------------------------------------------------------------

    /// Give the keyboard to `win` (or park it on the check window) following the ICCCM input models.
    pub fn set_focus(&mut self, win: Option<Window>) {
        let target = win.and_then(|w| self.clients.get(&w)).filter(|c| c.shown && c.focusable());
        let Some(c) = target else {
            let _ = self.x.conn.set_input_focus(InputFocus::POINTER_ROOT, self.x.check, CURRENT_TIME);
            self.mark_active(None);
            return;
        };
        let (win, input, take) = (c.win, c.input, c.protocols.take_focus);
        if input {
            let _ = self.x.conn.set_input_focus(InputFocus::POINTER_ROOT, win, CURRENT_TIME);
        }
        if take {
            // Toolkits hand this timestamp back to SetInputFocus, so it must be a real one.
            let time = self.cached_server_time();
            self.send_protocol(win, self.x.atoms.WM_TAKE_FOCUS, time, [0; 3]);
        }
        self.mark_active(Some(win));
    }

    /// Record which client is active without touching the server focus.
    pub fn mark_active(&mut self, win: Option<Window>) {
        let old = std::mem::replace(&mut self.focus, win);
        if let Some(w) = win {
            self.mru.retain(|&m| m != w);
            self.mru.push(w);
        }
        if old != win {
            for (w, on) in [(old, false), (win, true)] {
                let Some(c) = w.and_then(|w| self.clients.get_mut(&w)) else { continue };
                c.state.focused = on;
                c.state.attention &= !on;
                let w = c.win;
                self.write_state(w);
                if !self.pending_paints.contains(&w) {
                    self.pending_paints.push(w);
                }
                self.update_grab(w);
            }
            self.restack(); // fullscreen layering depends on the focus
            self.update_fullscreen_active();
        }
        self.x.set_windows(self.x.root, self.x.atoms._NET_ACTIVE_WINDOW, &[win.unwrap_or(x11rb::NONE)]);
    }

    /// Windows glued to the one being resized.
    pub(crate) fn glued(&self) -> &[GluedPartner] {
        &self.glued
    }

    /// Repaint the titles and borders whose focus state changed (end of every event drain),
    /// plus any live-wallpaper glass titlebar refreshes coalesced during the batch.
    pub fn paint_pending(&mut self) {
        let glass_refresh = std::mem::take(&mut self.pending_glass_refresh) && self.is_title_glass_active();
        if glass_refresh {
            self.wallpaper_blur_seq = self.wallpaper_blur_seq.wrapping_add(1).max(1);
        }
        let mut any = false;
        while let Some(w) = self.pending_paints.pop() {
            self.update_border(w);
            self.update_title(w);
            any = true;
        }
        if glass_refresh {
            for w in self.list.clone() {
                if self.clients.get(&w).is_some_and(|c| {
                    c.shown
                        && !c.state.hidden
                        && !c.state.fullscreen
                        && c.extents != Extents::NONE
                        && c.kind.framed()
                }) {
                    self.update_title(w);
                }
            }
        }
        if any {
            self.flush_dirty_halos_now();
        }
    }

    /// Size limits of windows shaped from their alpha.
    fn alpha_limits(&self) -> crate::alpha_shape::Limits {
        let max_side = self.renderer.metrics.px(crate::alpha_shape::MAX_LOGICAL_SIDE);
        crate::alpha_shape::Limits { max_side, screen: self.screen }
    }

    /// Start shaping `win` from its alpha when it is a small depth-32 window (menus, toasts). While
    /// a fullscreen game is in use it only waits, without asking the server anything.
    pub fn consider_alpha_shape(&mut self, win: Window) {
        let setup = self.x.conn.setup();
        if win & !setup.resource_id_mask == setup.resource_id_base {
            return; // our own windows are shaped where they are made
        }
        let (limits, paused) = (self.alpha_limits(), self.fullscreen_active());
        self.alpha.consider(&self.x.conn, win, limits, paused);
    }

    /// Alpha shapes: damage report (`true` when it was ours), size change, shape change, end of life.
    pub fn alpha_damaged(&mut self, damage: u32, win: Window, area: x11rb::protocol::xproto::Rectangle) -> bool {
        self.alpha.damaged(damage, win, area)
    }

    pub fn alpha_resized(&mut self, win: Window, w: u16, h: u16) {
        let limits = self.alpha_limits();
        self.alpha.resized(&self.x.conn, win, w, h, limits);
    }

    pub fn alpha_shape_changed(&mut self, win: Window, kind: SK, seq: u16) {
        self.alpha.shape_changed(win, kind, seq);
    }

    /// Unmapped or reparented away; the WM's shape comes off at the end of the drain.
    pub fn alpha_left(&mut self, win: Window) {
        self.alpha.left(win);
    }

    pub fn alpha_destroyed(&mut self, win: Window) {
        self.alpha.destroyed(win);
    }

    /// Watched and WM-shaped windows, and those waiting for a fullscreen game to end.
    pub fn alpha_counts(&self) -> (usize, usize, usize) {
        (self.alpha.len(), self.alpha.shaped(), self.alpha.deferred())
    }

    /// End of every event drain: let go of windows that left; enroll waiting windows and read back
    /// damaged alpha within the budget, never while a fullscreen game runs.
    pub fn flush_alpha_shapes(&mut self, now: Instant) {
        let (limits, paused) = (self.alpha_limits(), self.fullscreen_active());
        self.alpha.flush(&self.x.conn, self.x.root, now, paused, limits);
    }

    /// Focus the best remaining window: `prefer`, then the most recently used one, then the desktop.
    pub fn focus_next(&mut self, prefer: Option<Window>) {
        let ok = |w: &Window| {
            self.clients.get(w).is_some_and(|c| c.shown && c.focusable() && c.kind.takes_focus_on_map())
        };
        let pick = prefer
            .filter(|w| ok(w))
            .or_else(|| self.mru.iter().rev().copied().find(|w| ok(w)))
            .or_else(|| self.stacked.iter().rev().copied().find(|w| ok(w)))
            .or_else(|| {
                let desk = |c: &&Client| c.kind == WinType::Desktop && c.shown && c.focusable();
                self.clients.values().find(desk).map(|c| c.win)
            });
        self.set_focus(pick);
    }

    /// Bring a window to the user: right desktop, not minimized, raised, focused.
    pub fn activate(&mut self, win: Window) {
        self.close_flyout();
        let Some(c) = self.clients.get(&win) else { return };
        let desktop = c.desktop.filter(|_| !c.on_desktop(self.desktop));
        self.showing_desktop(false);
        for w in self.ancestors(win).into_iter().chain([win]) {
            self.set_state(w, |s| s.hidden = false);
        }
        if let Some(d) = desktop {
            self.switch_desktop(d);
        }
        self.raise(win);
        self.set_focus(Some(win));
    }

    /// The clients as the fullscreen focus guards see them.
    fn focus_view(&self) -> FocusView<'_> {
        FocusView { clients: &self.clients, focus: self.focus, desktop: self.desktop, monitors: &self.monitors }
    }

    /// A background program's `_NET_ACTIVE_WINDOW` request for `win` only asks for attention.
    pub(crate) fn fullscreen_blocks_activation(&self, win: Window) -> bool {
        self.fullscreen_active() && self.focus_view().blocks_activation(win)
    }

    /// `win` must not take the keyboard by mapping or by its own `XSetInputFocus`.
    pub(crate) fn fullscreen_blocks_focus(&self, win: Window) -> bool {
        self.fullscreen_active() && self.focus_view().blocks_focus(win)
    }

    /// `win` took the keyboard by its own `XSetInputFocus` while a security surface has it.
    pub(crate) fn secure_keeps_focus(&self, win: Window) -> bool {
        secure_keeps_focus(&self.clients, self.focus, win)
    }

    /// Handle a client `_NET_ACTIVE_WINDOW` request (`source` = EWMH `d[0]`).
    /// Prevents focus stealing or virtual-desktop switches during drags or by background apps over
    /// fullscreen games, setting `_NET_WM_STATE_DEMANDS_ATTENTION` instead.
    pub fn activate_request(&mut self, win: Window, source: u32) {
        if !self.clients.contains_key(&win) {
            return;
        }
        let blocks = self.fullscreen_blocks_activation(win) || self.secure_keeps_focus(win);
        if should_block_activate(source, self.drag.is_some(), blocks) {
            if self.focus != Some(win) {
                self.set_state(win, |s| s.attention = true);
            }
            return;
        }
        self.activate(win);
    }

    /// Install the click-to-focus grab on every window a click should focus or raise.
    pub fn update_grab(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let on_top = || {
            // Own dialogs above do not count, they are raised together with the window.
            self.stacked
                .iter()
                .rev()
                .filter_map(|w| self.clients.get(w))
                .filter(|o| o.shown && o.kind.framed() && !self.ancestors(o.win).contains(&win))
                .find(|o| {
                    o.layer(self.is_borderless_fullscreen(o), true)
                        <= c.layer(self.is_borderless_fullscreen(c), true)
                })
                .is_none_or(|o| o.win == win)
        };
        let want = c.kind.takes_focus_on_click() && !(self.focus == Some(win) && on_top());
        if want == c.grabbed {
            return;
        }
        let conn = &self.x.conn;
        for b in FOCUS_BUTTONS {
            let _ = if want {
                conn.grab_button(
                    false, win, EventMask::BUTTON_PRESS, GrabMode::SYNC, GrabMode::ASYNC,
                    x11rb::NONE, x11rb::NONE, b, ModMask::ANY,
                )
            } else {
                conn.ungrab_button(b, win, ModMask::ANY)
            };
        }
        if let Some(c) = self.clients.get_mut(&win) {
            c.grabbed = want;
        }
    }

    /// Keep the passive `Alt+Button1` grab on `c.frame` installed only when `conf.alt_drag` is on
    /// and the client is movable (never on exclusive or borderless fullscreen windows, eliminating
    /// both borderless game drag hijacks and `GrabMode::SYNC` pointer freezes on `Alt+LMB`).
    pub fn update_alt_drag_grab(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else {
            self.alt_drag_grabbed.remove(&win);
            return;
        };
        let want = self.conf.alt_drag && may_move(c, &self.monitors);
        let have = self.alt_drag_grabbed.contains(&win);
        if want == have {
            return;
        }
        let frame = c.frame;
        let conn = &self.x.conn;
        if want {
            let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
            for m in alt_drag_modifiers() {
                let _ = conn.grab_button(
                    false, frame, mask, GrabMode::SYNC, GrabMode::ASYNC, x11rb::NONE, x11rb::NONE,
                    ButtonIndex::M1, m,
                );
            }
            self.alt_drag_grabbed.insert(win);
        } else {
            for m in alt_drag_modifiers() {
                let _ = conn.ungrab_button(ButtonIndex::M1, frame, m);
            }
            self.alt_drag_grabbed.remove(&win);
        }
    }

    /// Click anywhere on a window.
    pub fn clicked(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        if !c.kind.takes_focus_on_click() {
            return;
        }
        let focusable = c.focusable();
        self.raise(win);
        if focusable && self.focus != Some(win) {
            self.set_focus(Some(win));
        }
    }

    pub fn pointer_entered(&mut self, win: Window) {
        let wanted = self.conf.focus_mode == FocusMode::Sloppy
            && self.drag.is_none()
            && self.focus != Some(win)
            && self.clients.get(&win).is_some_and(|c| c.kind.takes_focus_on_map() && c.focusable());
        if wanted {
            self.set_focus(Some(win));
        }
    }

    // -----------------------------------------------------------------------------------------
    // Interactive move / resize
    // -----------------------------------------------------------------------------------------

    /// Physical pixel gap between tiled windows from `conf.snap_gap_px`.
    pub fn snap_gap_px(&self) -> i32 {
        if self.conf.snap_gap_px <= 0 {
            0
        } else {
            self.renderer.metrics.px(self.conf.snap_gap_px)
        }
    }

    /// Grab the pointer and start dragging. `button` (1-based) must still be held when given.
    pub fn begin_drag(&mut self, win: Window, op: DragOp, at: (i32, i32), button: Option<u8>, mods: u16) {
        self.close_flyout();
        self.max_hover_due = None;
        let Some(c) = self.clients.get(&win) else { return };
        let allowed = match op {
            DragOp::Move => may_move(c, &self.monitors),
            DragOp::Resize(_) => !c.state.fullscreen && !c.state.maximized() && c.can_resize(),
        };
        if !allowed || self.drag.is_some() {
            return;
        }
        let cursor = match op {
            DragOp::Move => x11rb::NONE,
            DragOp::Resize(e) => {
                let scale = c.dpi.scale;
                let conn = &self.x.conn;
                let cursors = cursors_at(&mut self.cursors, &mut self.cursors_by_pct, self.renderer.metrics.scale, scale, conn, self.x.screen);
                cursors.cursor_id(conn, frame::edge_cursor(e))
            }
        };
        let conn = &self.x.conn;
        let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let grab = conn
            .grab_pointer(
                false, self.x.root, mask, GrabMode::ASYNC, GrabMode::ASYNC, x11rb::NONE, cursor, CURRENT_TIME,
            )
            .ok();
        // Asked together with the grab: one round trip before the drag starts, not two.
        let button = button.filter(|b| (1..=5).contains(b));
        let pointer = button.and_then(|_| conn.query_pointer(self.x.root).ok());
        let status = grab.and_then(|c| c.reply().ok()).map(|r| r.status);
        if status != Some(GrabStatus::SUCCESS) {
            return;
        }
        // The button can be up again by the time a client's request arrives: never stick to the pointer.
        let reply = pointer.and_then(|c| c.reply().ok());
        if let Some(b) = button {
            let held = reply.is_some_and(|p| u16::from(p.mask) & (0x80 << b) != 0);
            if !held {
                let _ = conn.ungrab_pointer(CURRENT_TIME);
                return;
            }
        }
        // Grabbed mid-flight: it stops right where it is, so the pointer takes it from there.
        let resume = self.stop_motion_for_drag(win);
        let Some((origin, origin_outer, snapped, desktop)) =
            self.clients.get(&win).map(|c| (c.float, c.outer, c.is_snapped(), c.desktop))
        else {
            let _ = self.x.conn.ungrab_pointer(CURRENT_TIME);
            return;
        };

        // Detect adjacent snapped neighbors along the dragged border for glued seam resize.
        // Holding Alt (Mod1 = 1 << 3) temporarily detaches to resize only this window.
        self.glued.clear();
        let mut glued_float = None;
        if let DragOp::Resize(edges) = op {
            const ALT_MASK: u16 = 1 << 3;
            if self.conf.snap_resize_adjacent && snapped && (mods & ALT_MASK) == 0 {
                let here_mon = self.monitor_of(origin_outer);
                let m = &self.metrics_of(&self.clients[&win]);
                let cands: Vec<SeamCandidate> = self
                    .clients
                    .values()
                    .filter(|o| {
                        o.win != win
                            && o.shown
                            && !o.state.hidden
                            && !o.state.fullscreen
                            && !o.state.maximized()
                            && o.can_resize()
                            && o.is_snapped()
                            && o.on_desktop(desktop.unwrap_or(self.desktop))
                            && self.monitor_of(o.outer) == here_mon
                    })
                    .map(|o| {
                        let (mcw, mch) = m.min_client(o.decorated());
                        let min_cw = o.hints.min.0.max(mcw);
                        let min_ch = o.hints.min.1.max(mch);
                        SeamCandidate {
                            win: o.win,
                            outer: o.outer,
                            min_outer: o.extents.outer_size(min_cw, min_ch),
                            snapped: true,
                        }
                    })
                    .collect();
                self.glued = organize::find_glued_partners(
                    win,
                    origin_outer,
                    snapped,
                    edges,
                    &cands,
                    self.snap_gap_px(),
                );
                if !self.glued.is_empty() {
                    glued_float = Some(origin);
                }
            }
        }

        self.pointer_track.clear();
        let mut drag = Drag::new(win, op, at, origin);
        drag.resume = resume;
        drag.origin_outer = origin_outer;
        drag.glued_float = glued_float;
        drag.drag_button = button;
        let period = self.sync.period_for_rect(origin_outer);
        drag.resize_pace = resize_pace_for(period);
        drag.move_pace = move_pace_for(period);
        self.drag = Some(drag);
        if !self.engine.is_fullscreen_suspended()
            && self.clients.get(&win).is_some_and(|c| self.client_uses_modern_corners(c))
        {
            self.update_rounding(win);
            for p in self.glued.clone() {
                self.update_rounding(p.win);
            }
        }
    }

    /// Record an X11 `MotionNotify` pointer sample before motion coalescing for throw velocity.
    pub(crate) fn record_drag_motion(&mut self, x: i32, y: i32, time_ms: u32) {
        if self.physics.enabled() && self.drag.is_some_and(|d| d.op == DragOp::Move) {
            self.pointer_track.push_x11(x, y, time_ms, Instant::now());
        }
    }

    /// Record the X11 `ButtonRelease` server timestamp so release stillness matches the motion stream.
    pub(crate) fn note_drag_release(&mut self, time_ms: u32) {
        if self.physics.enabled() && self.drag.is_some_and(|d| d.op == DragOp::Move) {
            self.pointer_track.note_release_x11(time_ms, Instant::now());
        }
    }

    pub fn drag_motion(&mut self, x: i32, y: i32, mods: u16) {
        const SHIFT_MASK: u16 = 1;
        const CTRL_MASK: u16 = 1 << 2;
        let Some(mut d) = self.drag else { return };
        let Some(c) = self.clients.get(&d.win) else { return };
        if d.op == DragOp::Move && self.physics.enabled() && !self.pointer_track.used_x11() {
            self.pointer_track.push(x, y, Instant::now());
        }
        let threshold = (4.0 * c.dpi.scale) as i32;
        if !d.began {
            let hit_stretch_edge = match d.op {
                DragOp::Resize(e) if self.glued.is_empty() && (y - d.start.1).abs() >= 1 => {
                    self.resize_stretch_target(c, e, y).is_some()
                }
                _ => false,
            };
            if !hit_stretch_edge && (x - d.start.0).abs() < threshold && (y - d.start.1).abs() < threshold {
                return;
            }
            d.began = true;
            if self.glued.is_empty() && (c.state.max_h || c.state.max_v || c.is_snapped()) {
                let snapped = c.is_snapped();
                let (float, outer, inner) = (c.float, c.outer, c.inner());
                d.origin = match d.op {
                    DragOp::Move if snapped => {
                        let (w, _) = c.extents.outer_size(float.w, float.h);
                        let (x, y) = snap::unsnap_origin(d.start.0, outer.y, w);
                        Rect { x, y, ..float }
                    }
                    // Restore under the pointer, keeping its relative place on the title bar.
                    DragOp::Move => {
                        let grab = i64::from(d.start.0 - outer.x) * i64::from(float.w) / i64::from(outer.w.max(1));
                        Rect { x: d.start.0 - grab as i32, y: outer.y, ..float }
                    }
                    DragOp::Resize(_) => Rect::new(outer.x, outer.y, inner.w, inner.h),
                };
                let origin = d.origin;
                d.before = origin;
                if let Some(c) = self.clients.get_mut(&d.win) {
                    c.float = origin;
                    c.snap = None;
                    c.tile = None;
                }
                self.set_state(d.win, |s| (s.max_h, s.max_v) = (false, false));
                self.write_restore(d.win);
            }
            self.drag = Some(d);
        }

        // Glued seam resize: update primary + every adjacent partner in lockstep!
        if let DragOp::Resize(edges) = d.op {
            if !self.glued.is_empty() {
                let (dx, dy) = (x - d.start.0, y - d.start.1);
                let wa = self.workarea_of(d.origin_outer);
                let gap = self.snap_gap_px();
                let c = &self.clients[&d.win];
                let m = &self.metrics_of(c);
                let (mcw, mch) = m.min_client(c.decorated());
                let p_min = c.extents.outer_size(c.hints.min.0.max(mcw), c.hints.min.1.max(mch));
                let (p_next, partners_next) = organize::solve_glued_resize(
                    d.origin_outer, p_min, edges, dx, dy, &self.glued, wa,
                );
                let now = Instant::now();
                let apply = d.may_apply(now);
                let p_tile = TileRect::from_outer(p_next, wa, gap);
                if let (Some(c), Some(t)) = (self.clients.get_mut(&d.win), p_tile) {
                    c.snap = t.to_zone();
                    c.tile = Some(TilePlacement::custom(t, None));
                }
                for &(pw, pr) in &partners_next {
                    if let (Some(pc), Some(pt)) = (self.clients.get_mut(&pw), TileRect::from_outer(pr, wa, gap)) {
                        pc.snap = pt.to_zone();
                        pc.tile = Some(TilePlacement::custom(pt, None));
                    }
                }
                if apply {
                    d.sync_wait = None;
                    self.drag = Some(d);
                    self.apply_geometry(d.win, false);
                    for &(pw, _) in &partners_next {
                        self.apply_geometry(pw, false);
                    }
                    d.sync_wait = self.drag.and_then(|cur| cur.sync_wait);
                }
                d.note_geometry(now, apply);
                self.drag = Some(d);
                return;
            }
        }

        // Dragged onto a monitor of another scale: rescaled around the pointer, then the drag goes on
        // from there.
        if d.op == DragOp::Move && d.began {
            self.drag_rehome(&mut d, x, y);
        }
        let c = &self.clients[&d.win];
        let (dx, dy) = (x - d.start.0, y - d.start.1);
        let m = &self.metrics_of(c);
        let next = match d.op {
            DragOp::Move => {
                let wa = self.workarea_of(Rect::new(x, y, 1, 1));
                let mut r = Rect { x: d.origin.x + dx, y: d.origin.y + dy, ..d.origin };
                if c.decorated() {
                    // The title bar stays reachable: never above the workarea or below its end.
                    r.y = r.y.clamp(wa.y, (wa.bottom() - m.title / 2).max(wa.y));
                }
                if c.is_normal() {
                    let (w, h) = m.extents(c.decorated(), false).outer_size(r.w, r.h);
                    // A reused buffer: nothing is allocated per motion.
                    let mut areas = std::mem::take(&mut self.drag_areas);
                    areas.clear();
                    areas.extend(self.monitors.iter().map(|&a| self.workarea_in(a)));
                    r.x = d.magnet.pull(Rect { w, h, ..r }, &areas, m.px(self.conf.edge_magnet_px));
                    self.drag_areas = areas;
                }
                r
            }
            DragOp::Resize(e) => e.apply(d.origin, dx, dy, &c.hints, m.min_client(c.decorated())),
        };
        let can_snap = self.conf.edge_snap && c.can_snap();
        let shift_zones_active =
            d.op == DragOp::Move && can_snap && self.conf.shift_zones && (mods & SHIFT_MASK) != 0;

        let target = if shift_zones_active {
            self.top_bar.hide(&self.x.conn);
            let wa = self.workarea_of(Rect::new(x, y, 1, 1));
            let preset = self.conf.zone_preset;
            let gap = self.snap_gap_px();
            let span_multi = (mods & CTRL_MASK) != 0;
            self.power_zones
                .update(
                    &self.x.conn,
                    self.x.root,
                    &mut self.renderer,
                    PowerZonesInput { wa, preset, gap_px: gap, x, y, span_multi },
                )
                .map(|(tile, slot)| Target::Tile(TilePlacement { tile, layout: Some(preset), slot }))
        } else {
            if self.power_zones.is_open() {
                self.power_zones.hide(&self.x.conn);
            }
            match d.op {
                DragOp::Move if can_snap && self.conf.snap_bar => {
                    let mon = self.monitors.iter().copied().find(|m| m.contains(x, y));
                    let scale = self.scale_at(x, y);
                    self.renderer.ui_scale = scale;
                    if let Some(monitor) = mon.filter(|&m| organize::top_bar_trigger(x, y, m, scale, self.top_bar.is_open())) {
                        let hovered = self.top_bar.update(&self.x.conn, self.x.root, &mut self.renderer, monitor, x, y);
                        hovered.and_then(|(layout, slot)| TilePlacement::from_layout(layout, slot).map(Target::Tile))
                    } else {
                        self.top_bar.hide(&self.x.conn);
                        let c = &self.clients[&d.win];
                        self.snap_target(c, x, y)
                    }
                }
                DragOp::Move => {
                    let c = &self.clients[&d.win];
                    self.snap_target(c, x, y)
                }
                DragOp::Resize(e) => {
                    let c = &self.clients[&d.win];
                    self.resize_stretch_target(c, e, y)
                }
            }
        };

        let c_float = self.clients[&d.win].float;
        // The same geometry again (pointer jitter inside a clamp or the magnet): nothing to send, and
        // the pace is left for the next real change.
        if next != c_float || d.pending {
            if let Some(c) = self.clients.get_mut(&d.win) {
                c.float = next;
            }
            // The first geometry goes out at once, then one per pace; a held-back one goes out from the
            // main loop when its pace is over, or on release.
            let now = Instant::now();
            let apply = d.may_apply(now);
            if apply {
                d.sync_wait = None;
                self.drag = Some(d);
                self.apply_geometry(d.win, false);
                d.sync_wait = self.drag.and_then(|cur| cur.sync_wait);
                // Dragged onto another monitor: one move per scanout of that one (a pure lookup).
                if let Some(c) = self.clients.get(&d.win).filter(|_| d.op == DragOp::Move) {
                    d.move_pace = move_pace_for(self.sync.period_for_rect(c.outer));
                }
            }
            d.note_geometry(now, apply);
        }
        let old_target = d.target;
        d.target = target;
        self.drag = Some(d);
        if shift_zones_active {
            // PowerZonesOverlay draws its own live frame highlight.
            self.preview.hide(&self.x.conn);
        } else if target != old_target {
            self.show_preview(d.win, target, x, y);
        }
    }

    /// Re-evaluate Shift/Ctrl drag modifiers immediately on raw key press/release while moving.
    pub fn refresh_drag_modifiers(&mut self) {
        if !self.drag.is_some_and(|d| d.op == DragOp::Move && self.conf.shift_zones && self.conf.edge_snap) {
            return;
        }
        if let Some(p) = self.x.conn.query_pointer(self.x.root).ok().and_then(|c| c.reply().ok()) {
            self.drag_motion(p.root_x.into(), p.root_y.into(), u16::from(p.mask));
        }
    }

    fn snap_target(&self, c: &Client, x: i32, y: i32) -> Option<Target> {
        if !self.conf.edge_snap || !c.can_snap() {
            return None;
        }
        let monitor = *self.monitors.iter().find(|m| m.contains(x, y))?;
        snap::zone_at(x, y, monitor, self.scale_at(x, y))
            .filter(|t| *t != Target::Maximize || c.can_maximize())
    }

    /// Top-edge or bottom-edge resize pushed all the way to the top or bottom of the workarea
    /// triggers vertical full-height stretch (keeping the window's horizontal position and width).
    fn resize_stretch_target(&self, c: &Client, e: ResizeEdges, y: i32) -> Option<Target> {
        if !self.conf.edge_snap || !self.conf.vertical_stretch || !c.can_maximize() || !c.is_normal() {
            return None;
        }
        snap::stretch_at(e, y, self.workarea_of(c.outer), c.dpi.scale)
    }

    fn show_preview(&mut self, win: Window, target: Option<Target>, x: i32, y: i32) {
        let (Some(target), Some(c)) = (target, self.clients.get(&win)) else {
            return self.preview.hide(&self.x.conn);
        };
        let wa = self.workarea_of(Rect::new(x, y, 1, 1));
        let gap = self.snap_gap_px();
        let r = match target {
            Target::Maximize => wa,
            Target::Zone(z) => {
                if gap > 0 {
                    TileRect::from_zone(z).fit(wa, gap, &c.hints, c.extents)
                } else {
                    z.fit(wa, &c.hints, c.extents)
                }
            }
            Target::Tile(tp) => tp.tile.fit(wa, gap, &c.hints, c.extents),
            Target::VerticalStretch => {
                let wa = self.workarea_of(c.outer);
                Rect::new(c.outer.x, wa.y, c.outer.w, wa.h)
            }
        };
        // The theme file is read once per look change, not on every zone the pointer crosses.
        let accent = self.theme_accent();
        if let Some(d) = self.drag.as_mut() {
            d.accent = Some(accent);
        }
        let scale = self.scale_of_rect(r);
        self.preview.show(&self.x.conn, self.x.root, r, scale, accent);
    }

    /// Exact duration the main loop may sleep before a held-back move or resize is due.
    pub fn next_drag_wait(&self) -> Option<Duration> {
        self.drag.and_then(|d| d.wait(Instant::now()))
    }

    /// Shortest frame period the WM is pacing right now (a drag, a glide, owed frame answers);
    /// `None` while idle. The main loop sizes its timer slack from it.
    pub fn pacing_period(&self) -> Option<Duration> {
        let drag = self.drag.filter(|d| d.began).map(|d| d.pace());
        [drag, self.physics.min_frame(), self.sync.owed_period()].into_iter().flatten().min()
    }

    /// Whether a held-back drag geometry is currently ready to flush.
    pub fn drag_flush_due_now(&self) -> bool {
        let now = Instant::now();
        self.drag.is_some_and(|d| d.pending && d.may_apply(now))
    }

    /// Send the held-back move or resize once its pace is over, so the window lands exactly under
    /// the pointer the moment the mouse stops.
    pub fn flush_pending_drag(&mut self) {
        let Some(mut d) = self.drag else { return };
        let now = Instant::now();
        if d.pending && d.may_apply(now) {
            d.sync_wait = None;
            self.drag = Some(d);
            self.apply_geometry(d.win, false);
            for p in self.glued.clone() {
                self.apply_geometry(p.win, false);
            }
            // The poll timeout fired with no event behind it: nothing else flushes this request.
            let _ = self.x.conn.flush();
            d.sync_wait = self.drag.and_then(|cur| cur.sync_wait);
            d.note_geometry(now, true);
            self.drag = Some(d);
        }
    }

    /// Send a held-back move or resize now, whatever the pace says, and flush: what the control
    /// socket reports (`--status`) is then what the server shows.
    pub fn commit_pending_drag(&mut self) {
        let Some(mut d) = self.drag.filter(|d| d.pending) else { return };
        let now = Instant::now();
        d.sync_wait = None;
        self.drag = Some(d);
        self.apply_geometry(d.win, false);
        for p in self.glued.clone() {
            self.apply_geometry(p.win, false);
        }
        d.sync_wait = self.drag.and_then(|cur| cur.sync_wait);
        d.note_geometry(now, true);
        self.drag = Some(d);
        let _ = self.x.conn.flush();
    }

    /// Stop dragging; the window stays where it is (with the held-back move or resize sent first,
    /// whatever the pace says, so the window lands exactly at the pointer).
    pub fn end_drag(&mut self) {
        if let Some(d) = self.drag.filter(|d| d.pending) {
            self.apply_geometry(d.win, false);
            for p in self.glued.clone() {
                self.apply_geometry(p.win, false);
            }
        }
        if let Some(d) = self.drag.take() {
            self.preview.hide(&self.x.conn);
            self.top_bar.hide(&self.x.conn);
            self.power_zones.hide(&self.x.conn);
            let glued = std::mem::take(&mut self.glued);
            let _ = self.x.conn.ungrab_pointer(CURRENT_TIME);
            // The window's place decides its scale from here on (the pointer only did during a
            // move): a resize that took its centre over a seam, or a drop whose centre is on another
            // monitor than the pointer, gets its home now, not on some later unrelated move.
            if d.began {
                self.rehome(d.win);
                for p in &glued {
                    self.rehome(p.win);
                }
                self.bump_glass_backdrop_gen();
            }
            if self.any_halo_or_modern_active() && !self.engine.is_fullscreen_suspended() {
                self.flush_dirty_halos_now();
                self.pending_corner_settle.remove(&d.win);
                self.settle_modern_corners_now(d.win);
                if d.began {
                    self.settle_overlapping_corners_now(d.origin_outer, Some(d.win), None);
                    if let Some(now_outer) = self.clients.get(&d.win).map(|c| c.outer) {
                        self.settle_overlapping_corners_now(now_outer, Some(d.win), None);
                    }
                }
                for p in &glued {
                    self.pending_corner_settle.remove(&p.win);
                    self.settle_modern_corners_now(p.win);
                }
                if self.pending_corner_settle.is_empty() {
                    self.corner_settle_due = None;
                }
            }
            // Skipped on every move tick: whether the window now covers a monitor, once.
            if self.clients.get(&d.win).is_some_and(|c| c.listed || !c.counters.is_empty()) {
                self.recheck.insert(d.win);
            }
            for p in glued {
                if self.clients.get(&p.win).is_some_and(|c| c.listed || !c.counters.is_empty()) {
                    self.recheck.insert(p.win);
                }
            }
        }
    }

    /// The button was released: stop dragging and fill the snap zone under the pointer, if any.
    pub fn finish_drag(&mut self, x: i32, y: i32) {
        let drag = self.drag;
        let was_glued = !self.glued.is_empty();
        // Measured before anything else moves: how fast the pointer went as the button came up.
        let velocity = drag
            .filter(|d| d.op == DragOp::Move && self.physics.enabled())
            .map_or((0.0, 0.0), |_| self.pointer_track.release_velocity(Instant::now()));
        self.pointer_track.clear();
        self.end_drag();
        let Some(d) = drag else { return };
        if !d.began {
            // A plain click on a window that was gliding: it glides on.
            if let Some(float) = d.resume {
                if let Some(c) = self.clients.get_mut(&d.win) {
                    c.float = float;
                }
                self.with_motion(None, |wm| wm.apply_geometry(d.win, false));
            }
            return;
        }
        if was_glued {
            // Keep pre-snap floating restore geometry intact after glued seam resize.
            if let Some(orig_float) = d.glued_float {
                if let Some(c) = self.clients.get_mut(&d.win) {
                    c.float = orig_float;
                }
                self.write_restore(d.win);
            }
            return;
        }
        let Some(target) = d.target else {
            if d.op == DragOp::Move {
                self.glide(d.win, velocity);
            }
            return self.remember(d.win);
        };
        let monitor = self.monitor_of(Rect::new(x, y, 1, 1));
        // Un-snapping later gives back the geometry from before this drag (where it began, even
        // when it changed scale on the way).
        if let Some(c) = self.clients.get_mut(&d.win) {
            c.float = d.before;
        }
        // The zone fills with the speed of the throw that brought the window there.
        let throw = physics::is_throw(velocity).then_some(velocity);
        self.with_motion(throw, |wm| match target {
            Target::Zone(z) => wm.snap_to(d.win, z, monitor),
            Target::Tile(tp) => wm.snap_tile(d.win, tp, monitor, true),
            Target::Maximize => {
                wm.move_float(d.win, monitor);
                wm.set_state(d.win, |s| (s.max_h, s.max_v) = (true, true));
            }
            Target::VerticalStretch => {
                wm.set_state(d.win, |s| s.max_v = true);
            }
        });
    }

    /// A window flicked free carries on with momentum ([`physics::flick`]): `elastic` a little way
    /// with friction and a soft bounce off the workarea edges, `springs` half as far, eased in with no
    /// bounce. It always comes to rest fully inside the workarea (when it fits); `off` stays put.
    fn glide(&mut self, win: Window, velocity: (f64, f64)) {
        let Some(c) = self.clients.get(&win).filter(|c| self.may_glide(c)) else { return };
        if c.is_snapped() || c.state.maximized() {
            return;
        }
        let area = self.workarea_of(c.outer);
        let Some((to, start)) = physics::flick(self.physics.mode(), c.outer, velocity, area) else { return };
        if let Some(c) = self.clients.get_mut(&win) {
            (c.float.x, c.float.y) = (to.x, to.y);
        }
        self.with_motion(Some(start), |wm| wm.apply_geometry(win, false));
    }

    // -----------------------------------------------------------------------------------------
    // Snapping, organizing layouts, Snap Assist and window keys
    // -----------------------------------------------------------------------------------------

    /// Move the floating geometry to `monitor`, keeping its place relative to the monitor corner.
    fn move_float(&mut self, win: Window, monitor: usize) {
        self.prescale_for(win, monitor);
        let Some(c) = self.clients.get(&win) else { return };
        let e = self.metrics_of(c).extents(c.decorated(), false);
        let (w, h) = e.outer_size(c.float.w, c.float.h);
        let outer = Rect::new(c.float.x, c.float.y, w, h);
        let from = self.monitor_of(outer);
        if from == monitor {
            return;
        }
        let (a, b) = (self.monitors[from], self.monitors[monitor]);
        let area = geom::workarea(b, &self.struts, self.screen.w, self.screen.h);
        let o = clamp_into(Rect { x: outer.x - a.x + b.x, y: outer.y - a.y + b.y, ..outer }, area);
        if let Some(c) = self.clients.get_mut(&win) {
            (c.float.x, c.float.y) = (o.x, o.y);
        }
    }

    /// Fill `zone` of `monitor`, remembering the floating geometry and notifying Snap Assist.
    pub fn snap_to(&mut self, win: Window, zone: Zone, monitor: usize) {
        self.snap_tile(win, TilePlacement::from_zone(zone), monitor, true);
    }

    /// Fill an arbitrary layout `placement` on `monitor`, remembering the floating geometry.
    pub fn snap_tile(&mut self, win: Window, placement: TilePlacement, monitor: usize, offer_assist: bool) {
        self.with_motion(None, |wm| wm.snap_tile_now(win, placement, monitor, offer_assist));
    }

    fn snap_tile_now(&mut self, win: Window, placement: TilePlacement, monitor: usize, offer_assist: bool) {
        if !self.clients.get(&win).is_some_and(Client::can_snap) {
            return;
        }
        self.remember(win);
        self.move_float(win, monitor);
        if let Some(c) = self.clients.get_mut(&win) {
            c.snap = placement.tile.to_zone();
            c.tile = Some(placement);
        }
        self.set_state(win, |s| (s.max_h, s.max_v) = (false, false));
        self.apply_geometry(win, false);
        self.write_restore(win);
        if offer_assist {
            self.fire_snap_assist(win, placement, monitor);
        }
    }

    /// Handle `_NFUA_WM_SNAP_RECT` from Snap Assist (`nfua-alttab`): snap `win` natively into the
    /// offered fractional tile so it preserves `float`, joins glued seams, and glides if enabled.
    pub fn on_snap_rect_message(&mut self, win: Window, d: &[u32; 5]) {
        let Some(c) = self.clients.get(&win).filter(|c| c.can_snap()) else { return };
        let tile = TileRect::new(d[0] as u16, d[1] as u16, d[2] as u16, d[3] as u16);
        if !tile.is_valid() {
            return;
        }
        let packed = d[4];
        let layout = LayoutId::from_code((packed >> 8) & 0xff);
        let slot_raw = (packed & 0xff) as usize;
        let slot = (slot_raw < 255).then_some(slot_raw);
        let chain = (packed & (1 << 16)) != 0;
        let mon_idx = ((packed >> 17) & 0x1f) as usize;
        let monitor = if mon_idx < self.monitors.len() && (packed & (1 << 22)) != 0 {
            mon_idx
        } else {
            self.monitor_of(c.outer)
        };
        if c.state.hidden {
            self.set_state(win, |s| s.hidden = false);
        }
        self.activate(win);
        let placement = TilePlacement { tile, layout, slot };
        self.snap_tile(win, placement, monitor, chain);
    }

    /// Ask `nfua-alttab` to open Snap Assist inside the next unoccupied sibling slot on `monitor`.
    fn fire_snap_assist(&self, win: Window, placed: TilePlacement, monitor: usize) {
        if !self.conf.snap_assist {
            return;
        }
        let Some(mon_rect) = self.monitors.get(monitor).copied() else { return };
        let wa = self.workarea_in(mon_rect);
        let gap = self.snap_gap_px();
        let desktop = self.clients.get(&win).and_then(|c| c.desktop).unwrap_or(self.desktop);
        let mut occupied = Vec::new();
        let mut has_other_candidate = false;
        for o in self.clients.values() {
            if o.win == win || !o.kind.framed() || o.state.skip_taskbar {
                continue;
            }
            if o.shown && !o.state.hidden && o.on_desktop(desktop) {
                has_other_candidate = true;
                if self.monitor_of(o.outer) == monitor {
                    occupied.push(o.outer);
                }
            }
        }
        if !has_other_candidate {
            return;
        }
        if let Some((next_tile, next_rect, next_layout, next_slot)) =
            organize::next_free_slot(placed, wa, gap, &occupied)
        {
            let _ = organize::notify_snap_assist(win, next_rect, next_tile, next_layout, next_slot);
        }
    }

    /// Back to the floating geometry from maximized or snapped.
    pub fn restore(&mut self, win: Window) {
        self.with_motion(None, |wm| wm.restore_now(win));
    }

    fn restore_now(&mut self, win: Window) {
        if let Some(c) = self.clients.get_mut(&win).filter(|c| !c.state.fullscreen) {
            c.snap = None;
            c.tile = None;
            self.set_state(win, |s| (s.max_h, s.max_v) = (false, false));
            self.apply_geometry(win, false);
            self.write_restore(win);
        }
    }

    /// Immediately release any active WM overlays and input grabs when the session is locking.
    pub fn on_session_locking(&mut self) {
        self.end_drag();
        self.close_flyout();
        self.max_hover_due = None;
        self.flyout_leave_due = None;
        let _ = self.x.conn.ungrab_keyboard(CURRENT_TIME);
        let _ = self.x.conn.ungrab_pointer(CURRENT_TIME);
        let _ = self.x.conn.flush();
    }

    /// Open the Snap Layouts Flyout for `win`. When `keyboard_mode` is true (`Super+Z`), grab the
    /// keyboard so arrows / Tab / 1..6 / Enter / Esc work without touching the mouse.
    pub fn open_flyout(&mut self, win: Window, keyboard_mode: bool) {
        self.close_flyout();
        self.max_hover_due = None;
        self.flyout_leave_due = None;
        if lockwatch::is_session_locked_fast() {
            return;
        }
        let Some(c) = self.clients.get(&win).filter(|c| c.can_snap() && c.shown && !c.state.hidden) else {
            return;
        };
        let wa = self.workarea_of(c.outer);
        let m = self.metrics_of(c);
        self.renderer.ui_scale = m.scale;
        let anchor = if c.decorated() && c.extents.top > 0 {
            let bx = match m.side {
                frame::ButtonSide::Right => c.outer.right() - m.button_w * 2 + m.button_w / 2,
                frame::ButtonSide::Left => c.outer.x + m.button_w * 2,
            };
            (bx, c.outer.y + c.extents.top)
        } else {
            // Frameless CSD window (e.g. web browser / IDE): anchor near its top-right corner.
            (c.outer.right() - m.px(48), c.outer.y + m.px(36))
        };
        let Some(fly) = LayoutFlyout::open(
            &self.x.conn,
            self.x.root,
            &mut self.renderer,
            win,
            anchor,
            wa,
            keyboard_mode,
        ) else {
            return;
        };
        if keyboard_mode {
            let _ = self.x.conn.grab_keyboard(
                false,
                self.x.root,
                CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            );
            // Also grab pointer (`owner_events = true`) so clicking any window outside the flyout
            // cleanly dismisses it and releases the keyboard grab.
            let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
            let _ = self.x.conn.grab_pointer(
                true,
                self.x.root,
                mask,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                CURRENT_TIME,
            );
        }
        let initial_hover = fly.hovered;
        self.flyout = Some(fly);
        if let Some((layout, slot)) = initial_hover {
            self.preview_flyout_slot(win, layout, slot);
        }
    }

    pub fn close_flyout(&mut self) {
        self.flyout_leave_due = None;
        if let Some(fly) = self.flyout.take() {
            if fly.keyboard_mode {
                let _ = self.x.conn.ungrab_keyboard(CURRENT_TIME);
                if self.drag.is_none() {
                    let _ = self.x.conn.ungrab_pointer(CURRENT_TIME);
                }
            }
            fly.destroy(&self.x.conn);
            if self.drag.is_none() {
                self.preview.hide(&self.x.conn);
            }
        }
    }

    /// The theme accent pixel of snap previews: read from the theme once, again only after the
    /// look was reloaded (the theme file is watched), never per hovered zone or flyout slot.
    fn theme_accent(&mut self) -> u32 {
        if let Some(px) = self.accent_px {
            return px;
        }
        let rgb = theme::hex_to_rgb(&theme::current_theme().accent);
        let px = frame::pixel(rgb.unwrap_or(self.renderer.palette.border_active));
        self.accent_px = Some(px);
        px
    }

    fn preview_flyout_slot(&mut self, target_win: Window, layout: LayoutId, slot: usize) {
        let Some(tp) = TilePlacement::from_layout(layout, slot) else { return };
        let Some(c) = self.clients.get(&target_win) else { return };
        let wa = self.workarea_of(c.outer);
        let r = tp.tile.fit(wa, self.snap_gap_px(), &c.hints, c.extents);
        let accent = self.theme_accent();
        let scale = self.scale_of_rect(r);
        self.preview.show(&self.x.conn, self.x.root, r, scale, accent);
        // Keep the Flyout stacked cleanly above the full-screen Preview outline.
        if let Some(fly) = self.flyout.as_ref() {
            let _ = self
                .x
                .conn
                .configure_window(fly.win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        }
    }

    pub fn flyout_motion(&mut self, root_x: i32, root_y: i32) {
        self.flyout_leave_due = None;
        let (target_win, changed, hovered) = {
            let Some(fly) = self.flyout.as_mut() else { return };
            let ch = fly.set_hover(&self.x.conn, &mut self.renderer, root_x, root_y);
            (fly.target, ch, fly.hovered)
        };
        if changed {
            match hovered {
                Some((layout, slot)) => self.preview_flyout_slot(target_win, layout, slot),
                None => self.preview.hide(&self.x.conn),
            }
        }
    }

    pub fn flyout_click(&mut self, root_x: i32, root_y: i32) {
        let picked = self.flyout.as_ref().and_then(|f| f.geom.hit(root_x, root_y).map(|p| (f.target, p)));
        self.close_flyout();
        if let Some((target_win, (layout, slot))) = picked {
            self.apply_flyout_pick(target_win, layout, slot);
        }
    }

    pub fn flyout_leave(&mut self) {
        if self.flyout.as_ref().is_some_and(|f| !f.keyboard_mode) {
            self.flyout_leave_due = Some(Instant::now() + FLYOUT_LEAVE_GRACE);
        }
    }

    pub fn flyout_enter(&mut self) {
        self.flyout_leave_due = None;
    }

    /// Handle a KeyPress while the `Super+Z` Snap Layouts Flyout is open. Returns true if consumed.
    pub fn flyout_key(&mut self, keycode: u8) -> bool {
        if self.flyout.is_none() {
            return false;
        }
        let map = nfua_common_rs::shm_surface::PhysicalKeys::from_connection(&self.x.conn);
        let is = |sym: u32| map.code_for_keysym(sym) == Some(keycode);
        const XK_ESCAPE: u32 = 0xff1b;
        const XK_RETURN: u32 = 0xff0d;
        const XK_KP_ENTER: u32 = 0xff8d;
        const XK_TAB: u32 = 0xff09;
        const XK_LEFT: u32 = 0xff51;
        const XK_UP: u32 = 0xff52;
        const XK_RIGHT: u32 = 0xff53;
        const XK_DOWN: u32 = 0xff54;

        if is(XK_ESCAPE) {
            self.close_flyout();
            return true;
        }
        if is(XK_RETURN) || is(XK_KP_ENTER) {
            let picked = self.flyout.as_ref().and_then(|f| f.hovered.map(|p| (f.target, p)));
            self.close_flyout();
            if let Some((target_win, (layout, slot))) = picked {
                self.apply_flyout_pick(target_win, layout, slot);
            }
            return true;
        }
        let delta = if is(XK_RIGHT) || is(XK_TAB) {
            Some(1)
        } else if is(XK_LEFT) {
            Some(-1)
        } else if is(XK_DOWN) {
            Some(3)
        } else if is(XK_UP) {
            Some(-3)
        } else {
            None
        };
        if let Some(d) = delta {
            let (target_win, hovered) = {
                let Some(fly) = self.flyout.as_mut() else { return true };
                fly.step_keyboard(&self.x.conn, &mut self.renderer, d);
                (fly.target, fly.hovered)
            };
            if let Some((layout, slot)) = hovered {
                self.preview_flyout_slot(target_win, layout, slot);
            }
            return true;
        }
        // Digits 1..=6 jump straight to layout card 1..6 (pressing again cycles its slots).
        for idx in 0..6u32 {
            if is(0x31 + idx) {
                let (target_win, hovered) = {
                    let Some(fly) = self.flyout.as_mut() else { return true };
                    fly.jump_layout(&self.x.conn, &mut self.renderer, idx as usize);
                    (fly.target, fly.hovered)
                };
                if let Some((layout, slot)) = hovered {
                    self.preview_flyout_slot(target_win, layout, slot);
                }
                return true;
            }
        }
        true
    }

    fn apply_flyout_pick(&mut self, win: Window, layout: LayoutId, slot: usize) {
        let Some(tp) = TilePlacement::from_layout(layout, slot) else { return };
        let Some(monitor) = self.clients.get(&win).map(|c| self.monitor_of(c.outer)) else { return };
        self.activate(win);
        self.snap_tile(win, tp, monitor, true);
    }

    fn snap_key(&mut self, win: Window, dir: Dir) {
        self.with_motion(None, |wm| wm.snap_key_now(win, dir));
    }

    fn snap_key_now(&mut self, win: Window, dir: Dir) {
        let Some(c) = self.clients.get(&win).filter(|c| c.kind.framed() && !c.state.fullscreen) else { return };
        match snap::step(c.place(), dir) {
            Step::Nothing => {}
            Step::Minimize => {
                if c.can_minimize() {
                    self.minimize(win);
                }
            }
            Step::Restore => self.restore(win),
            Step::Maximize => self.set_state(win, |s| (s.max_h, s.max_v) = (true, true)),
            Step::Zone { zone, shift } => {
                let mut order: Vec<usize> = (0..self.monitors.len()).collect();
                order.sort_by_key(|&i| (self.monitors[i].x, self.monitors[i].y));
                let here = self.monitor_of(c.outer);
                let at = order.iter().position(|&i| i == here).unwrap_or(0) as i32;
                let next = (at + shift).rem_euclid(order.len() as i32) as usize;
                self.snap_to(win, zone, order[next]);
            }
        }
    }

    /// Super+Shift+Left/Right: carry `win` to the monitor `delta` places away (left to right,
    /// wrapping). The floating geometry keeps its place and size relative to the workarea, clamped
    /// into the new one; a maximized, snapped or fullscreen window takes that state along, since its
    /// frame follows the monitor of the floating geometry.
    pub fn move_to_monitor(&mut self, win: Window, delta: i32) {
        self.with_motion(None, |wm| wm.move_to_monitor_now(win, delta));
    }

    fn move_to_monitor_now(&mut self, win: Window, delta: i32) {
        let Some(c) = self.clients.get(&win).filter(|c| c.kind.framed()) else { return };
        let Some((_, to)) = geom::monitor_step(&self.monitors, c.outer, delta) else { return };
        self.prescale_for(win, to);
        let Some(c) = self.clients.get(&win) else { return };
        let e = self.metrics_of(c).extents(c.decorated(), false);
        let (w, h) = e.outer_size(c.float.w, c.float.h);
        let outer = Rect::new(c.float.x, c.float.y, w, h);
        let from_area = self.workarea_of(outer);
        let to_area = self.workarea_in(self.monitors[to]);
        if self.monitor_of(outer) == to && self.monitor_of(c.outer) == to {
            return;
        }
        let normal = c.is_normal();
        let o = geom::transfer_rect(outer, from_area, to_area);
        let (iw, ih) = if (o.w, o.h) == (w, h) { (c.float.w, c.float.h) } else { e.inner_size(o.w, o.h) };
        if let Some(c) = self.clients.get_mut(&win) {
            c.float = Rect::new(o.x, o.y, iw, ih);
        }
        self.apply_geometry(win, false);
        self.write_restore(win);
        if normal {
            self.remember(win);
        }
    }

    pub fn run_key(&mut self, action: Action) {
        if lockwatch::is_session_locked_fast() {
            self.on_session_locking();
            return;
        }
        let win = key_target(self.focus, &self.clients);
        match (action, win) {
            (Action::ShowDesktop, _) => self.showing_desktop(!self.showing_desktop),
            (Action::MinimizeAll, _) => self.minimize_all(),
            (Action::RestoreMinimizedAll, _) => self.restore_minimized_all(),
            (Action::MinimizeOthersToggle, Some(w)) => self.minimize_others_toggle(w),
            (Action::OpenSystemAbout, _) => self.open_system_about(),
            (Action::QuickFullScreenshot, _) => self.quick_full_screenshot(),
            (Action::Desktop(n), _) => {
                if let Some(d) = self.desktop.checked_add_signed(n) {
                    self.switch_desktop(d);
                }
            }
            (Action::Close, Some(w)) => self.close(w),
            // The desktop, the taskbar or nothing has the keyboard: ask how to leave instead.
            (Action::Close, None) => self.open_shutdown_dialog(),
            (Action::Snap(dir), Some(w)) => self.snap_key(w, dir),
            (Action::SnapLayouts, Some(w)) => {
                if self.flyout.is_some() {
                    self.close_flyout();
                } else {
                    self.open_flyout(w, true);
                }
            }
            (Action::MoveMonitor(delta), Some(w)) => self.move_to_monitor(w, delta),
            (Action::Menu, Some(w)) => {
                let r = self.clients[&w].inner();
                self.open_menu(w, (r.x, r.y));
            }
            _ => {}
        }
    }

    /// Alt+F4 with no window of its own focused: start the Shut Down box, detached and reaped.
    pub fn open_shutdown_dialog(&mut self) {
        let now = Instant::now();
        if self.shutdown_dialog_at.is_some_and(|t| now.duration_since(t) < SHUTDOWN_DIALOG_DEBOUNCE) {
            return;
        }
        self.shutdown_dialog_at = Some(now);
        // The key that got us here may still hold the keyboard the new window needs.
        let _ = self.x.conn.ungrab_keyboard(CURRENT_TIME);
        let _ = self.x.conn.flush();
        launch_shutdown_dialog();
    }

    /// `Super+Pause`: open Settings on the System About page, detached and reaped.
    pub fn open_system_about(&mut self) {
        let now = Instant::now();
        if self.system_about_at.is_some_and(|t| now.duration_since(t) < SHUTDOWN_DIALOG_DEBOUNCE) {
            return;
        }
        self.system_about_at = Some(now);
        let _ = self.x.conn.ungrab_keyboard(CURRENT_TIME);
        let _ = self.x.conn.flush();
        launch_system_about();
    }

    /// `Super+Print`: take an instant full-screen screenshot via `nfua-snip --quick-save`, detached and reaped.
    pub fn quick_full_screenshot(&mut self) {
        let now = Instant::now();
        if self.quick_screenshot_at.is_some_and(|t| now.duration_since(t) < QUICK_SCREENSHOT_DEBOUNCE) {
            return;
        }
        self.quick_screenshot_at = Some(now);
        let _ = self.x.conn.ungrab_keyboard(CURRENT_TIME);
        let _ = self.x.conn.flush();
        launch_quick_screenshot();
    }

    pub fn open_menu(&mut self, win: Window, at: (i32, i32)) {
        let Some(c) = self.clients.get(&win).filter(|c| c.kind.framed() && !c.state.fullscreen) else { return };
        if self.menu.is_some() || self.drag.is_some() {
            return;
        }
        let can = menu::Can {
            restore: !c.is_normal(),
            minimize: c.can_minimize(),
            maximize: c.can_maximize() && !c.state.maximized(),
            above: c.state.above,
        };
        // The key or click that got us here still holds a grab the menu needs for itself.
        let _ = self.x.conn.ungrab_keyboard(CURRENT_TIME);
        let _ = self.x.conn.ungrab_pointer(CURRENT_TIME);
        let _ = self.x.conn.sync();
        let scale = self.clients.get(&win).map_or(self.renderer.metrics.scale, |c| c.dpi.scale);
        self.menu = menu::Open::start(win, can, at, scale);
    }

    /// The menu thread is done.
    pub fn menu_done(&mut self) {
        let Some((win, choice)) = self.menu.take().and_then(menu::Open::finish) else { return };
        match choice {
            Choice::Restore => self.restore(win),
            Choice::Minimize => self.minimize(win),
            Choice::Maximize => self.set_state(win, |s| (s.max_h, s.max_v) = (true, true)),
            Choice::Above => self.set_state(win, |s| {
                s.above = !s.above;
                s.below = false;
            }),
            Choice::Close => self.close(win),
        }
    }

    /// Keep the invisible resize ring with its frame, or away when there is nothing to resize.
    pub fn update_grip(&mut self, win: Window) {
        let ring = |c: &Client| self.metrics_of(c).ring_rect(c.outer);
        let Some(c) = self.clients.get(&win) else { return };
        let want = wants_grip_on(c, &self.monitors).then(|| ring(c));
        if want == c.grip_at {
            return;
        }
        let conn = &self.x.conn;
        if let Some(r) = want {
            let aux = ConfigureWindowAux::new().x(r.x).y(r.y).width(r.w as u32).height(r.h as u32);
            let _ = conn.configure_window(c.grip, &aux);
        }
        let _ = match (c.grip_at, want) {
            (None, Some(_)) => conn.map_window(c.grip),
            (Some(_), None) => conn.unmap_window(c.grip),
            _ => conn.no_operation(),
        };
        if let Some(c) = self.clients.get_mut(&win) {
            c.grip_at = want;
        }
    }

    // -----------------------------------------------------------------------------------------
    // Selective compositing
    // -----------------------------------------------------------------------------------------

    /// Only clients with a frame counter can match by their children, so only those are watched.
    pub fn watch_children(&self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let mut mask = EventMask::PROPERTY_CHANGE | EventMask::FOCUS_CHANGE;
        if !c.counters.is_empty() {
            mask |= EventMask::SUBSTRUCTURE_NOTIFY;
        }
        let _ = self.x.conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().event_mask(mask));
    }

    /// Follow the frame counter of a managed client.
    pub fn watch_frames(&mut self, win: Window) {
        if let Some(c) = self.clients.get(&win) {
            self.sync.watch(&self.x.conn, win, &c.counters, Instant::now());
            self.sync.place(win, c.outer);
        }
    }

    /// Follow the frame counter of a window somebody else looks after: a menu, a tooltip, an embedded one.
    /// `at_root`: the window is a child of the root, so its geometry is in root coordinates and says
    /// which output paces it (others follow the fastest output).
    pub fn watch_unmanaged(&mut self, win: Window, at_root: bool) {
        let setup = self.x.conn.setup();
        let own = win & !setup.resource_id_mask == setup.resource_id_base;
        if !own && !self.clients.contains_key(&win) {
            // Asked together with the counters: its reply is in by the time they are read.
            let geometry = at_root.then(|| self.x.conn.get_geometry(win).ok()).flatten();
            let counters = self.x.read_counters(win);
            self.sync.watch(&self.x.conn, win, &counters, Instant::now());
            if self.sync.watches(win) {
                if let Some(g) = geometry.and_then(|c| c.reply().ok()) {
                    let r = Rect::new(g.x.into(), g.y.into(), g.width.into(), g.height.into());
                    self.sync.place(win, r);
                }
            }
        }
    }

    /// Clear an active resize sync wait when the client's sync counter or protocol changes.
    pub fn clear_resize_sync(&mut self, win: Window) {
        if let Some(d) = self.drag.as_mut().filter(|d| d.sync_wait.is_some_and(|w| w.win == win)) {
            d.sync_wait = None;
        }
    }

    /// A frame counter moved: show the finished frame or let it settle, then decide when the client may go on.
    pub fn counter_moved(&mut self, win: Window, value: i64, now: Instant) {
        if let Some(d) = self.drag.as_mut() {
            if d.sync_wait.is_some_and(|w| w.satisfied_by(win, value)) {
                d.sync_wait = None;
            }
        }
        let redirect = self.clients.get_mut(&win).and_then(|c| c.redirect.as_mut());
        let redirected = redirect.is_some();
        let shown_by = redirect.and_then(|r| {
            r.counter(&self.x.conn, value, now);
            r.shown_by()
        });
        self.sync.finished(win, value, redirected, shown_by, now);
    }

    /// An undecorated window exactly as large as its monitor: a game in borderless mode.
    fn covers_monitor(&self, c: &Client) -> bool {
        covers_monitor_on(c, &self.monitors)
    }

    /// Undecorated normal window sized to fill a whole monitor (borderless fullscreen games that
    /// omit `_NET_WM_STATE_FULLSCREEN`, e.g. SDL2 borderless windowed mode).
    fn is_borderless_fullscreen(&self, c: &Client) -> bool {
        is_borderless_fullscreen_on(c, &self.monitors)
    }

    /// `None` = direct drawing. Otherwise the embedded children that fill the client.
    fn wants_redirect(&self, c: &Client) -> Option<Vec<Window>> {
        if self.engine.is_fullscreen_suspended() {
            return None;
        }
        let mut facts = Facts {
            shown: c.shown && c.client_mapped,
            normal: c.kind == WinType::Normal,
            fullscreen: c.state.fullscreen || self.covers_monitor(c),
            bypass: c.bypass,
            listed: c.listed,
            sync_counter: !c.counters.is_empty(),
            full_child: true,
        };
        // Children are only looked up when everything else already fits.
        let auto = self.conf.selective_composite_auto;
        if !composite::wanted(auto, facts) {
            return None;
        }
        let r = c.inner();
        let children = self.x.full_children(c.win, (r.w, r.h));
        facts.full_child = !children.is_empty();
        composite::wanted(auto, facts).then_some(children)
    }

    /// Decide again for every client something relevant happened to.
    pub fn settle_redirects(&mut self) {
        for win in std::mem::take(&mut self.recheck) {
            let Some(c) = self.clients.get(&win) else { continue };
            let Some(children) = self.wants_redirect(c) else {
                self.drop_redirect(win);
                continue;
            };
            let new = if c.redirect.is_none() {
                let copy_first = self.conf.prefers_copy(&c.instance, &c.class, self.vendor_gpu);
                self.engine.engage(
                    &self.x, win, c.frame, c.inner_in_frame(), self.sync.state(win), Instant::now(), copy_first,
                )
            } else {
                None
            };
            let engaged = new.is_some();
            if let Some(c) = self.clients.get_mut(&win) {
                c.redirect = new.or(c.redirect.take());
                if let Some(r) = c.redirect.as_mut() {
                    r.set_embedded(!children.is_empty());
                    if r.mode == Mode::Manual && !children.is_empty() {
                        self.x.stop_clears(win, &children);
                    }
                }
            }
            if engaged {
                self.pop_in(win);
            }
        }
    }

    /// The open pop-in (scale 0.94 to 1 and a fade) of a window that just opened and is now shown
    /// through OpenGL. Every other window, and every window once it has been open for a moment, simply
    /// shows: nothing here ever holds back a frame or starts a timer for them.
    fn pop_in(&mut self, win: Window) {
        let now = Instant::now();
        self.opening.retain(|_, at| now.saturating_duration_since(*at) < Duration::from_secs(1));
        if self.opening.remove(&win).is_none() {
            return;
        }
        let Some(c) = self.clients.get(&win).filter(|c| self.may_glide(c)) else { return };
        if c.redirect.as_ref().and_then(|r| r.backend()) != Some(composite::Backend::Glx) {
            return;
        }
        let outer = c.outer;
        if self.physics.appear(win, outer, now) {
            self.physics.set_body_period(win, self.sync.period_for_rect(outer));
            self.show_appearance(win, Appearance::at(0.0));
        }
    }

    /// Draw a window shown through OpenGL at `a` (a no-op for every other window).
    fn show_appearance(&mut self, win: Window, a: Appearance) {
        if let Some(r) = self.clients.get_mut(&win).and_then(|c| c.redirect.as_mut()) {
            r.set_appearance(&self.x.conn, a.scale, a.alpha);
        }
    }

    /// Let a client draw straight to the screen again, effective at once.
    pub fn drop_redirect(&mut self, win: Window) {
        if let Some(r) = self.clients.get_mut(&win).and_then(|c| c.redirect.take()) {
            r.release(&self.x.conn);
            let _ = self.x.conn.flush();
        }
    }

    /// Tell a sync-capable client about the coming resize so it synchronizes its next rendered
    /// frame with the new size (and, during interactive resize, paces the next configure until the
    /// client acknowledges or `RESIZE_SYNC_TIMEOUT` elapses).
    fn announce_resize(&mut self, win: Window) {
        let now = Instant::now();
        let period = self.clients.get(&win).map_or(self.sync.refresh(), |c| self.sync.period_for_rect(c.outer));
        let Some((v, ext)) = (|| -> Option<(i64, bool)> {
            let c = self.clients.get_mut(&win).filter(|c| c.protocols.sync && c.shown && c.client_mapped)?;
            if let Some(r) = c.redirect.as_mut().filter(|r| r.follows_sync()) {
                let req = r.resize_request(now, period)?;
                self.sync.note_sync_request(win, req.0, now);
                Some(req)
            } else {
                self.sync.resize_request(win, now, RESIZE_SYNC_TIMEOUT)
            }
        })() else {
            return;
        };
        let time = self.cached_server_time();
        let data = [v as u32, (v >> 32) as u32, u32::from(ext)];
        self.send_protocol(win, self.x.atoms._NET_WM_SYNC_REQUEST, time, data);
        if let Some(d) = self.drag.as_mut() {
            let matches_drag = d.win == win || (d.sync_wait.is_none() && self.glued.iter().any(|p| p.win == win));
            if matches!(d.op, DragOp::Resize(_)) && matches_drag {
                d.sync_wait = Some(SyncWait { win, target: v, extended: ext, sent_at: now });
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Timers
    // -----------------------------------------------------------------------------------------

    /// Ignore `_NFUA_APP_STARTING` root cursor changes so the pointer stays a crisp arrow
    /// instead of flashing an animated loading cursor on every menu/app launch.
    pub fn on_app_starting(&mut self, _timeout_ms: u32) {
        self.clear_app_starting();
    }

    /// Restore the crisp default arrow on the root window when app startup finishes or times out.
    pub fn clear_app_starting(&mut self) {
        if self.app_starting_until.take().is_some() {
            self.cursors.set_root_cursor(&self.x.conn, CursorKind::Arrow);
        }
    }

    /// Keep the scratch MIT-SHM surface warm while drags, glides, or UI overlays are active, and
    /// arm/bump the 2 s idle release grace timer.
    pub fn sync_shm_idle(&mut self, now: Instant, saw_activity: bool) {
        if !self.renderer.is_shm_allocated() {
            self.shm_idle_at = None;
            return;
        }
        let active = self.drag.is_some()
            || self.physics.is_active()
            || self.flyout.is_some()
            || self.max_hover_due.is_some();
        if active || saw_activity {
            self.shm_idle_at = Some(now + SHM_IDLE_GRACE);
        } else {
            self.shm_idle_at.get_or_insert(now + SHM_IDLE_GRACE);
        }
    }

    /// When [`Self::tick`] has something to do next.
    pub fn next_deadline(&self) -> Option<Instant> {
        let of_client = |c: &Client| {
            let ping = if let Life::Asked(at) = c.life { Some(at + PING_TIMEOUT) } else { None };
            let frame = c.redirect.as_ref().and_then(|r| r.due());
            ping.into_iter().chain(frame).min()
        };
        self.clients
            .values()
            .filter_map(of_client)
            .chain(self.memory.due())
            .chain(self.sync.due())
            .chain(self.app_starting_until)
            .chain(self.max_hover_due.map(|(_, t)| t))
            .chain(self.flyout_leave_due)
            .chain(self.shm_idle_at)
            .chain(self.physics.next_frame())
            .chain(self.alpha.due(self.fullscreen_active()))
            .chain(self.corner_settle_due.filter(|_| !self.engine.is_fullscreen_suspended()))
            .chain(self.halo.next_flush_due())
            .min()
    }

    /// A child process exited (SIGCHLD): collect finished helpers right away, no zombies.
    pub fn reap_children(&mut self) {
        self.hung_dialogs.reap();
    }

    pub fn tick(&mut self, now: Instant) {
        if self.app_starting_until.is_some_and(|u| u <= now) {
            self.clear_app_starting();
        }
        if let Some((w, due)) = self.max_hover_due {
            if due <= now {
                self.max_hover_due = None;
                if !lockwatch::is_session_locked_fast()
                    && self.hover == Some((w, Button::Maximize))
                    && self.drag.is_none()
                    && self.pressed.is_none()
                {
                    self.open_flyout(w, false);
                }
            }
        }
        if self.flyout_leave_due.is_some_and(|due| due <= now) {
            self.close_flyout();
        }
        if self.physics.next_frame().is_some_and(|t| t <= now) {
            self.motion_tick(now);
        }
        if self.corner_settle_due.is_some_and(|due| due <= now) {
            self.corner_settle_due = None;
            self.flush_pending_corner_settles();
        }
        if self.halo.next_flush_due().is_some_and(|due| due <= now) {
            self.flush_dirty_halos(now);
        }
        let mut hung = Vec::new();
        for c in self.clients.values_mut() {
            if let Some(r) = c.redirect.as_mut() {
                if let Some(serial) = r.tick(&self.x.conn, now) {
                    self.sync.shown(c.win, serial, now);
                }
            }
            if matches!(c.life, Life::Asked(at) if at + PING_TIMEOUT <= now) {
                hung.push(c.win);
            }
        }
        self.sync.answer(&self.x, now);
        for w in hung {
            // A stopped (SIGSTOP / Ctrl+Z) client is frozen on purpose, not hung: no
            // `(Not Responding)` title and no `End Process` offer for it.
            if self.xres_pid(w).is_some_and(crate::hung::pid_is_stopped) {
                self.set_life(w, Life::Fine);
            } else {
                self.set_life(w, Life::Hung);
            }
        }
        self.hung_dialogs.reap();
        self.memory.save_if_due(now);
        if self.shm_idle_at.is_some_and(|due| due <= now)
            && self.drag.is_none()
            && !self.physics.is_active()
            && self.flyout.is_none()
            && self.max_hover_due.is_none()
        {
            self.renderer.idle(&self.x.conn);
            self.shm_idle_at = None;
        } else {
            self.sync_shm_idle(now, self.physics.is_active());
        }
    }

    // -----------------------------------------------------------------------------------------
    // Window physics
    // -----------------------------------------------------------------------------------------

    /// Run `f` with geometry changes gliding (when `window_physics` is on). `throw` is the release
    /// speed of a drag for the spring that starts.
    pub(crate) fn with_motion<R>(&mut self, throw: Option<(f64, f64)>, f: impl FnOnce(&mut Self) -> R) -> R {
        let was = std::mem::replace(&mut self.motion, self.physics.enabled());
        self.throw = throw;
        let r = f(self);
        self.motion = was;
        self.throw = None;
        r
    }

    /// Whether a window may glide at all: a framed, shown, non-fullscreen client that the user does not
    /// hold. Fullscreen windows, the desktop, docks and anything unmanaged (menus, tooltips, the start
    /// menu) are always placed at once.
    fn may_glide(&self, c: &Client) -> bool {
        c.kind.framed()
            && !c.kind.is_shell()
            && !c.state.fullscreen
            && !c.state.hidden
            && c.shown
            && !self.is_borderless_fullscreen(c)
            && self.drag.is_none_or(|d| d.win != c.win)
    }

    /// The frame to show now on the way to `goal`, or `None` = straight to `goal`. Starts a glide for a
    /// user transition ([`Self::with_motion`]), moves the target of one in flight, or stops it for
    /// good when the window may no longer glide (fullscreen, minimized, grabbed).
    fn motion_frame(&mut self, win: Window, goal: Rect) -> Option<Rect> {
        let c = self.clients.get(&win)?;
        let may = self.may_glide(c);
        let from = c.outer;
        let area = self.workarea_of(goal);
        let throw = self.throw.take();
        let want_bounds = motion_bounds_for(self.physics.mode(), throw.is_some(), goal, area);
        if self.physics.contains(win) {
            if !may {
                self.physics.cancel(win);
                self.show_appearance(win, Appearance::SHOWN);
                return None;
            }
            if !self.motion && self.physics.only_appearing(win) {
                self.physics.place(win, goal);
                return None;
            }
            if let Some(v) = throw {
                self.physics.animate(win, from, goal, Some(v), Instant::now());
            } else {
                self.physics.retarget(win, goal);
            }
            self.physics.set_bounds(win, want_bounds);
            return self.physics.current(win);
        }
        if !self.motion || !may || from.w <= 0 || from.h <= 0 || from == goal {
            return None;
        }
        if !self.physics.animate(win, from, goal, throw, Instant::now()) {
            return None;
        }
        // Glides at the pace of the output it starts on (re-checked every frame it moves).
        self.physics.set_body_period(win, self.sync.period_for_rect(from));
        // Soft bounce only on throws or Elastic transitions whose target lies inside `area`.
        self.physics.set_bounds(win, want_bounds);
        self.physics.current(win)
    }

    /// One frame of every glide that is due: move the frames, and finish the ones that came to rest
    /// exactly on their geometry (with the work a glide skips on every frame: restore rect, redirect
    /// check). Each window glides at the pace of the output it is shown on.
    pub fn motion_tick(&mut self, now: Instant) {
        let mut settled = std::mem::take(&mut self.settled_ids);
        let mut moving = std::mem::take(&mut self.motion_ids);
        settled.clear();
        moving.clear();
        self.physics.step(now, &mut settled);
        moving.extend(self.physics.stepped().iter().copied().filter(|w| self.clients.contains_key(w)));
        for &w in &moving {
            self.apply_geometry(w, false);
            if let Some(a) = self.physics.body(w).filter(|b| b.appear.is_some()).map(physics::Body::appearance) {
                self.show_appearance(w, a);
            }
            // A glide onto another monitor takes on that monitor's pace (a pure lookup).
            if let Some(at) = self.physics.current(w) {
                self.physics.set_body_period(w, self.sync.period_for_rect(at));
            }
        }
        for &w in &settled {
            self.motion_done(w);
        }
        self.settled_ids = settled;
        self.motion_ids = moving;
    }

    /// A glide ended (came to rest or was cut short): exact geometry and the deferred work.
    fn motion_done(&mut self, win: Window) {
        self.physics.cancel(win);
        self.show_appearance(win, Appearance::SHOWN);
        self.apply_geometry(win, false);
        // A thrown window gets the scale of where it came to rest, never one in mid-flight.
        self.rehome(win);
        if self.any_halo_or_modern_active() && !self.engine.is_fullscreen_suspended() {
            self.flush_dirty_halos_now();
            self.pending_corner_settle.remove(&win);
            self.settle_modern_corners_now(win);
            if let Some(outer) = self.clients.get(&win).map(|c| c.outer) {
                self.settle_overlapping_corners_now(outer, Some(win), None);
            }
        }
        let Some(c) = self.clients.get(&win) else { return };
        if c.listed || !c.counters.is_empty() {
            self.recheck.insert(win);
        }
        if c.is_snapped() {
            self.write_restore(win);
        }
    }

    /// Stop a glide because the user grabbed the window: a floating window stays where it is shown
    /// (its floating geometry becomes that frame), while a snapped or maximized window holds in
    /// place at `at` without teleporting to the final target until dragged or released. Returns the
    /// floating geometry from before.
    fn stop_motion_for_drag(&mut self, win: Window) -> Option<Rect> {
        let at = self.physics.cancel(win)?;
        self.show_appearance(win, Appearance::SHOWN);
        let c = self.clients.get_mut(&win)?;
        let before = c.float;
        if !c.is_snapped() && !c.state.maximized() {
            let (w, h) = c.extents.inner_size(at.w, at.h);
            c.float = Rect::new(at.x, at.y, w.max(1), h.max(1));
            self.apply_geometry(win, false);
        }
        Some(before)
    }

    /// The `window_physics` setting changed; switching off puts every gliding window in place now.
    pub fn set_physics(&mut self, mode: PhysicsMode) {
        if mode == self.physics.mode() {
            return;
        }
        let mut ended = std::mem::take(&mut self.settled_ids);
        ended.clear();
        self.physics.set_mode(mode, &mut ended);
        for &w in &ended {
            self.motion_done(w);
        }
        self.settled_ids = ended;
    }

    // -----------------------------------------------------------------------------------------
    // Per-monitor scale
    // -----------------------------------------------------------------------------------------

    /// Decoration sizes at `scale`: the session's own for the session scale, else built (a few
    /// multiplications, nothing cached that could go stale).
    pub fn metrics_for(&self, scale: f32) -> Metrics {
        if (scale - self.renderer.metrics.scale).abs() < 0.001 {
            self.renderer.metrics
        } else {
            self.metrics_at(scale)
        }
    }

    /// Decorations of `c`: those of its home monitor.
    pub fn metrics_of(&self, c: &Client) -> Metrics {
        self.metrics_for(c.dpi.scale)
    }

    /// Scale of the monitor at a point (nearest monitor outside all of them).
    pub fn scale_at(&self, x: i32, y: i32) -> f32 {
        self.scale_map.at_point(x, y)
    }

    /// Scale of the monitor a rectangle belongs to (centre rule).
    pub fn scale_of_rect(&self, r: Rect) -> f32 {
        self.scale_map.for_rect(mon_rect(r)).1
    }

    pub fn scale_at_pointer(&self) -> f32 {
        let p = self.x.conn.query_pointer(self.x.root).ok().and_then(|c| c.reply().ok());
        p.map_or(self.renderer.metrics.scale, |p| self.scale_at(p.root_x.into(), p.root_y.into()))
    }

    fn monitor_scale(&self, i: usize) -> f32 {
        self.scale_map.scale_of(i)
    }

    /// `display-scales.json` changed: read it and publish what follows from it.
    pub fn reload_scales_file(&mut self) {
        self.scales_file = ScalesFile::load();
        self.refresh_scales();
    }

    /// Publish the table again if anything in it changed, and give every window its scale.
    pub fn refresh_scales(&mut self) {
        if self.publish_scales() {
            self.rehome_all();
        }
    }

    /// Resolve the table from the live monitors, the scales file and the session scale, and write
    /// it to the root only when it differs from the published one. Returns whether it did. No timer
    /// and no polling: called on start, RandR changes and changes of the two scale files.
    pub fn publish_scales(&mut self) -> bool {
        let legacy = pct_of(f64::from(self.renderer.metrics.scale));
        let mut next = mscale::resolve(&self.scales_file, &self.live_monitors, legacy);
        if self.table_writes > 0 && next.same_as(&self.scale_map) {
            return false;
        }
        next.gen = self.scale_map.gen.wrapping_add(1);
        let text = next.encode();
        let a = &self.x.atoms;
        let _ = self.x.conn.change_property8(PropMode::REPLACE, self.x.root, a._NFUA_MONITOR_SCALES, a.UTF8_STRING, text.as_bytes());
        self.scale_map = next;
        self.table_writes += 1;
        true
    }

    /// Scale state a new client starts with: an aware one is at the scale its pixels are drawn at,
    /// any other at the session scale.
    ///
    /// For an aware window that scale is, in this order: the `_NFUA_WINDOW_SCALE` a previous WM
    /// pushed to it (a window adopted after `--replace` or a crash has long followed that push),
    /// else its `_NFUA_DPI_AWARE` pct (the creation scale, rewritten by the client on every change).
    /// Taking the creation scale for a window that moved since would resize it a second time: a
    /// 200 % window that went to a 100 % monitor would be halved again by the next WM.
    fn initial_dpi(&self, win: Window) -> Dpi {
        let conn = &self.x.conn;
        let mut dpi = Dpi::new(self.renderer.metrics.scale);
        let Some(created) =
            mscale::read_cardinals(conn, win, self.x.atoms._NFUA_DPI_AWARE, 2).and_then(|v| decode_dpi_aware(&v))
        else {
            return dpi;
        };
        let pushed = mscale::read_cardinals(conn, win, self.x.atoms._NFUA_WINDOW_SCALE, 3)
            .and_then(|v| WindowScaleValue::decode(&v));
        dpi.aware = true;
        dpi.scale = mscale::scale_of_pct(pushed.map_or(created, |p| p.pct));
        dpi
    }

    /// Whether the size of `c` follows its scale.
    fn rescales_client(c: &Client) -> bool {
        c.dpi.aware && c.kind.framed() && !c.kind.is_shell()
    }

    /// Client size of `c` at `scale`.
    fn client_size_at(c: &Client, scale: f32) -> (i32, i32) {
        if !Self::rescales_client(c) || (scale - c.dpi.scale).abs() < 0.001 {
            return (c.float.w, c.float.h);
        }
        crate::dpi::client_size(c.dpi.logical_for((c.float.w, c.float.h)), scale)
    }

    /// The outer rectangle `c` would have at `scale`, top-left kept. A window held by a zone
    /// (maximized, snapped, fullscreen) has the zone's rectangle at any scale.
    fn outer_at(&self, c: &Client, scale: f32) -> MonRect {
        if c.state.fullscreen || c.state.maximized() || c.is_snapped() {
            return mon_rect(c.outer);
        }
        let (cw, ch) = Self::client_size_at(c, scale);
        let (w, h) = self.metrics_for(scale).extents(c.decorated(), false).outer_size(cw, ch);
        MonRect::new(c.float.x, c.float.y, w, h)
    }

    /// Home monitor `c` should have now (hysteresis: see `monitor_scale::rehome`).
    fn home_for(&self, c: &Client) -> Option<usize> {
        let rects: Vec<MonRect> = self.monitors.iter().map(|&m| mon_rect(m)).collect();
        let now = if c.outer == Rect::default() { self.outer_at(c, c.dpi.scale) } else { mon_rect(c.outer) };
        mscale::rehome(&rects, c.dpi.home, now, |i| self.outer_at(c, self.monitor_scale(i)))
    }

    /// Monitor `home` and its scale for a window with scale state `dpi` and floating geometry
    /// `float`. The client size of a window that `follows` the scale is recomputed from its logical
    /// size. Returns whether the scale changed.
    fn set_home(&self, dpi: &mut Dpi, float: &mut Rect, follows: bool, home: usize) -> bool {
        dpi.home = Some(home);
        let scale = self.monitor_scale(home);
        if (scale - dpi.scale).abs() < 0.001 {
            return false;
        }
        if follows {
            let logical = dpi.logical_for((float.w, float.h));
            let (w, h) = crate::dpi::client_size(logical, scale);
            (float.w, float.h) = (w, h);
            dpi.logical = logical;
            dpi.logical_px = (w, h);
        }
        dpi.scale = scale;
        dpi.rescales += 1;
        true
    }

    /// The scale state and floating geometry of `win` after it got monitor `home`, unapplied.
    fn home_plan(&self, win: Window, home: usize) -> Option<(Dpi, Rect, bool)> {
        let c = self.clients.get(&win)?;
        let (mut dpi, mut float) = (c.dpi, c.float);
        let changed = self.set_home(&mut dpi, &mut float, Self::rescales_client(c), home);
        Some((dpi, float, changed))
    }

    fn take_plan(&mut self, win: Window, dpi: Dpi, float: Rect) {
        if let Some(c) = self.clients.get_mut(&win) {
            (c.dpi, c.float) = (dpi, float);
        }
    }

    /// A new client's home, before anything is sent for it.
    fn place_home(&self, c: &mut Client) {
        let follows = Self::rescales_client(c);
        if let Some(home) = self.home_for(c) {
            self.set_home(&mut c.dpi, &mut c.float, follows, home);
        }
        if follows {
            c.dpi.logical = c.dpi.logical_for((c.float.w, c.float.h));
            c.dpi.logical_px = (c.float.w, c.float.h);
        }
    }

    /// Tell an aware client its scale (`_NFUA_WINDOW_SCALE`), only when its scale, its monitor
    /// index or the monitor behind that index changed: one PropertyNotify for the one window that
    /// moved, nothing for anybody else. A new table that puts another monitor at the same index
    /// (same pct or not) reaches the windows on it, so their generation and index stay true.
    fn push_scale(&mut self, win: Window) {
        let gen = self.scale_map.gen;
        let Some(c) = self.clients.get(&win).filter(|c| c.dpi.aware) else { return };
        let home = c.dpi.home.unwrap_or(0);
        let ident = monitor_identity(self.scale_map.monitors.get(home));
        let v = WindowScaleValue { pct: pct_of(f64::from(c.dpi.scale)), gen, monitor: home as u32 };
        if c.dpi.pushed.is_some_and(|p| (p.pct, p.monitor) == (v.pct, v.monitor)) && c.dpi.pushed_monitor == ident {
            return;
        }
        if let Some(c) = self.clients.get_mut(&win) {
            c.dpi.pushed = Some(v);
            c.dpi.pushed_monitor = ident;
        }
        self.x.set_cardinals(win, self.x.atoms._NFUA_WINDOW_SCALE, &v.encode());
    }

    /// Look at where `win` is and move it to the scale of its home monitor if that changed.
    pub fn rehome(&mut self, win: Window) {
        if self.rescaling {
            return;
        }
        let Some(c) = self.clients.get(&win).filter(|c| c.kind.framed() || c.dpi.aware) else { return };
        let Some(home) = self.home_for(c) else { return };
        let floating = Self::rescales_client(c) && !c.state.fullscreen && !c.state.maximized() && !c.is_snapped();
        let decorated = c.decorated();
        // A window held by a zone stays on the output it is shown on now, whatever its floating
        // (restore) size becomes at the new scale.
        let held = c.state.fullscreen || c.state.maximized() || c.is_snapped();
        let shown_on = (held && c.outer != Rect::default()).then(|| self.monitor_of(c.outer));
        let (maximized, fs_decorated) = (c.state.maximized(), c.decorated());
        let Some((dpi, mut float, changed)) = self.home_plan(win, home) else { return };
        if changed && floating {
            // Grown past its new workarea: moved so that its top-left corner (the title bar) is
            // inside it. A window larger than the workarea keeps its size and overhangs right/below.
            let (w, h) = self.metrics_for(dpi.scale).extents(decorated, false).outer_size(float.w, float.h);
            let area = self.workarea_in(self.monitors[home]);
            let o = clamp_into(Rect::new(float.x, float.y, w, h), area);
            (float.x, float.y) = (o.x, o.y);
        }
        if let Some(m) = shown_on.filter(|_| changed) {
            let e = self.metrics_for(dpi.scale).extents(fs_decorated, maximized);
            let (w, h) = e.outer_size(float.w, float.h);
            let o = geom::pin_to_monitor(&self.monitors, Rect::new(float.x, float.y, w, h), m, self.workarea_in(self.monitors[m]));
            (float.x, float.y) = (o.x, o.y);
        }
        self.take_plan(win, dpi, float);
        // Property first, then the size, in one flush: the client paints once, at the new scale.
        self.push_scale(win);
        if changed {
            self.rescaled(win);
        }
    }

    /// Show a scale change of `win`: geometry, icon, title, corners.
    fn rescaled(&mut self, win: Window) {
        self.rescaling = true;
        self.refresh_icon(win);
        self.apply_geometry(win, false);
        self.update_title(win);
        self.update_shape(win);
        self.update_grip(win);
        self.rescaling = false;
    }

    /// Every window looks for its home again (monitors or scales changed).
    pub fn rehome_all(&mut self) {
        for w in self.list.clone() {
            self.rehome(w);
        }
    }

    /// A move to `monitor` is about to place the window there: rescale it first, so the move works
    /// with the size it is going to have.
    fn prescale_for(&mut self, win: Window, monitor: usize) {
        let Some(c) = self.clients.get(&win) else { return };
        if monitor >= self.monitors.len() || c.dpi.home == Some(monitor) {
            return;
        }
        let Some((dpi, float, changed)) = self.home_plan(win, monitor) else { return };
        self.take_plan(win, dpi, float);
        self.push_scale(win);
        if changed {
            self.refresh_icon(win);
        }
    }

    /// The dragged window's pointer entered another monitor: give it that monitor's scale, keep
    /// the grab point under the pointer and continue the drag from there.
    ///
    /// With hysteresis: the pointer has to be [`DRAG_SEAM_LPX`] logical px past the edge of the
    /// current home before the window changes scale, so a pointer wobbling on a seam never resizes
    /// the window back and forth.
    fn drag_rehome(&mut self, d: &mut Drag, x: i32, y: i32) {
        let Some(c) = self.clients.get(&d.win).filter(|c| c.kind.framed() && !c.kind.is_shell()) else { return };
        let rects: Vec<MonRect> = self.monitors.iter().map(|&m| mon_rect(m)).collect();
        let margin = (DRAG_SEAM_LPX * f64::from(c.dpi.scale)).round() as i64;
        let Some(home) = drag_home(&rects, c.dpi.home, (x, y), margin) else { return };
        if c.dpi.home == Some(home) {
            return;
        }
        let from = c.dpi.scale;
        let follows = Self::rescales_client(c);
        let frame = (d.origin.x + (x - d.start.0), d.origin.y + (y - d.start.1));
        let Some((dpi, mut float, changed)) = self.home_plan(d.win, home) else { return };
        if changed {
            let (ox, oy) = crate::dpi::drag_anchor((x, y), frame, from, dpi.scale, follows);
            let area = self.workarea_in(self.monitors[home]);
            (float.x, float.y) = (ox, oy.max(area.y));
        }
        // Same scale over there: only the home changes, the drag moves the window as always.
        self.take_plan(d.win, dpi, float);
        self.push_scale(d.win);
        if changed {
            // Where the drag began stays; its size is the window's at the new scale.
            (d.before.w, d.before.h) = (float.w, float.h);
            d.origin = float;
            d.start = (x, y);
            self.drag = Some(*d);
            self.rescaled(d.win);
            d.sync_wait = self.drag.and_then(|cur| cur.sync_wait);
        }
    }

    /// Set the cursor of a frame or resize ring at the scale of its client.
    pub fn set_frame_cursor(&mut self, on: Window, kind: CursorKind) {
        let client = self.frames.get(&on).or_else(|| self.grips.get(&on)).copied();
        let scale = client.and_then(|w| self.clients.get(&w)).map_or(self.renderer.metrics.scale, |c| c.dpi.scale);
        let conn = &self.x.conn;
        let session = self.renderer.metrics.scale;
        // Each set skips a repeat of its own last (window, kind). The window may have had another
        // set's cursor since (it moved A → B → A): the others forget it, so A sets it again.
        let own = (scale - session).abs() >= 0.001;
        let pct = pct_of(f64::from(scale));
        if own {
            self.cursors.forget(on);
        }
        for (p, m) in &mut self.cursors_by_pct {
            if !own || *p != pct {
                m.forget(on);
            }
        }
        cursors_at(&mut self.cursors, &mut self.cursors_by_pct, session, scale, conn, self.x.screen).set(conn, on, kind);
    }

    // -----------------------------------------------------------------------------------------
    // Configuration
    // -----------------------------------------------------------------------------------------

    /// Resolve effective logical corner radius from `look` (`frames/config.json`) and `conf`
    /// (`wm/config.json`), respecting explicit `0.0` (razor-sharp 90°) in Modern mode.
    pub(crate) fn resolve_corner_radius_lpx(ui_style: UiStyle, look: &FrameLook, conf: &WmConfig) -> f32 {
        if look.corner_radius_explicit || look.corner_radius_milli > 0 || look.corner_radius > 0 {
            look.effective_corner_radius_lpx(ui_style)
        } else if (conf.corner_radius_lpx - crate::config::DEFAULT_CORNER_RADIUS_LPX).abs() > f32::EPSILON {
            frame::effective_corner_radius_opt_f(ui_style, Some(conf.corner_radius_lpx))
        } else {
            look.effective_corner_radius_lpx(ui_style)
        }
    }

    pub fn reload_config(&mut self, conf: WmConfig) {
        self.set_config(conf);
    }

    pub fn set_config(&mut self, conf: WmConfig) {
        if conf == self.conf {
            return;
        }
        let old = std::mem::replace(&mut self.conf, conf);
        let radius_changed = (old.corner_radius_lpx - self.conf.corner_radius_lpx).abs() > f32::EPSILON;
        if old.titlebar_height != self.conf.titlebar_height {
            let scale = self.renderer.metrics.scale;
            self.renderer.set_metrics(self.metrics_at(scale));
            self.refit_all();
        } else if radius_changed {
            let scale = self.renderer.metrics.scale;
            self.renderer.set_metrics(self.metrics_at(scale));
        }
        if old.snap_gap_px != self.conf.snap_gap_px {
            self.refit_all();
        }
        self.apply_inputs(
            old.key_bindings != self.conf.key_bindings,
            old.raw_input_hooks != self.conf.raw_input_hooks,
        );
        if old.workspaces != self.conf.workspaces {
            self.set_desktop_count(self.conf.workspaces);
        }
        if old.alt_drag != self.conf.alt_drag {
            for w in self.list.clone() {
                self.update_alt_drag_grab(w);
            }
        }
        if old.composite_backend != self.conf.composite_backend {
            self.engine.set_choice(self.conf.composite_backend);
            // Redirected again with the new one when the list below is looked at.
            for w in self.list.clone() {
                self.drop_redirect(w);
            }
        }
        for c in self.clients.values_mut() {
            c.listed = self.conf.wants_composite(&c.instance, &c.class);
        }
        if radius_changed {
            for c in self.clients.values_mut() {
                c.rounding.aa_cache = None;
                c.shadows.applied = None;
            }
            for w in self.list.clone() {
                self.update_shape(w);
                self.halo.invalidate_underlay_shape(w);
            }
            self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
            self.halo.mark_all_dirty();
            self.repaint_all();
            let _ = self.x.conn.flush();
        }
        self.recheck.extend(&self.list);
    }

    /// Decoration sizes at `scale` with the title height and the frame look of the settings.
    pub(crate) fn metrics_at(&self, scale: f32) -> Metrics {
        let eff_radius = Self::resolve_corner_radius_lpx(self.ui_style, &self.look, &self.conf);
        Metrics::new(scale, self.conf.titlebar_height)
            .with_look_f(self.look.button_side, eff_radius)
            .with_style(self.look.button_style)
    }

    /// Read the frame look and the theme again and show them on every frame at once: corner shapes,
    /// button side, title placement, colours. Returns whether the frame look changed.
    pub fn reload_look(&mut self) -> bool {
        self.reload_requested = false;
        self.apply_look(FrameLook::current())
    }

    /// Show `look` on every frame (theme colours are read again in any case).
    pub fn apply_look(&mut self, look: FrameLook) -> bool {
        let changed = look != self.look;
        let radius_changed = look.corner_radius_milli != self.look.corner_radius_milli
            || look.corner_radius_explicit != self.look.corner_radius_explicit;
        self.look = look;
        let next_ui_style = theme::effective_ui_style(crate::APP);
        let style_changed = next_ui_style != self.ui_style;
        self.ui_style = next_ui_style;
        let old_filter = nfua_common_rs::a11y::active_color_filter();
        let effective = effective_physics_mode(look.window_physics, reduce_motion_enabled());
        let filter_changed = nfua_common_rs::a11y::active_color_filter() != old_filter;
        let physics_changed = effective != self.physics.mode();
        self.set_physics(effective);
        let metrics = self.metrics_at(self.renderer.metrics.scale);
        if metrics != self.renderer.metrics {
            self.renderer.set_metrics(metrics);
            // Hover and press point at buttons that may sit elsewhere now.
            self.hover = None;
            self.pressed = None;
        }
        let old_palette = self.renderer.palette;
        self.renderer.reload_theme(&look);
        self.accent_px = None; // read again on the next snap preview
        let palette_changed = self.renderer.palette != old_palette;
        let next_glass_cfg = nfua_common_rs::glass::current_config();
        let glass_changed = next_glass_cfg != self.glass_cfg;
        self.glass_cfg = next_glass_cfg;
        self.glass_enabled = next_glass_cfg.glass_enabled;
        if !self.glass_cfg.glass_enabled {
            self.pending_glass_refresh = false;
            self.renderer.unmap_glass();
        }
        if glass_changed && self.glass_cfg.glass_enabled {
            self.bump_glass_backdrop_gen();
        }
        let next_shadows = theme::window_shadows_enabled();
        let shadows_changed = next_shadows != self.window_shadows;
        self.window_shadows = next_shadows;
        if style_changed || palette_changed || radius_changed || shadows_changed {
            for c in self.clients.values_mut() {
                c.rounding.aa_cache = None;
                c.shadows.applied = None;
            }
        }
        for w in self.list.clone() {
            self.update_shape(w);
            self.halo.invalidate_underlay_shape(w);
            if shadows_changed {
                self.sync_shadows(w, false);
            }
        }
        self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
        self.halo.mark_all_dirty();
        self.repaint_all();
        let _ = self.x.conn.flush();
        changed || style_changed || physics_changed || palette_changed || filter_changed || glass_changed || shadows_changed
    }

    /// The display scale changed: new decoration sizes, icons and cursors.
    pub fn set_scale(&mut self, scale: f32) {
        let scale = scale.max(1.0);
        if scale == self.renderer.metrics.scale {
            return;
        }
        self.renderer.set_metrics(self.metrics_at(scale));
        self.cursors.release(&self.x.conn);
        for (_, c) in &mut self.cursors_by_pct {
            c.release(&self.x.conn);
        }
        self.cursors_by_pct.clear();
        self.cursors = CursorManager::new(&self.x.conn, self.x.screen, scale);
        self.cursors.set_root_arrow(&self.x.conn);
        // The session scale is the scale of every monitor without one of its own.
        self.publish_scales();
        for w in self.list.clone() {
            self.refresh_icon(w);
        }
        self.refit_all();
        self.rehome_all();
        for c in self.clients.values_mut() {
            c.rounding.aa_cache = None;
            c.shadows.applied = None;
        }
        for w in self.list.clone() {
            self.update_shape(w);
            self.halo.invalidate_underlay_shape(w);
        }
        self.halo.reconcile_only(&self.x.conn, &self.clients, &self.stacked, &self.monitors);
        self.halo.mark_all_dirty();
        self.repaint_all();
    }

    pub fn refresh_icon(&mut self, win: Window) {
        let Some(icon) = self.clients.get(&win).map(|c| self.metrics_of(c).icon) else { return };
        if let Some(c) = self.clients.get_mut(&win).filter(|c| c.kind.framed()) {
            c.icon = self.x.read_icon(win, icon as u32).map(Arc::new);
        }
    }

    /// Whether a non-shell, non-hidden fullscreen client is currently on the active desktop.
    pub fn fullscreen_active(&self) -> bool {
        self.fullscreen_active
            .unwrap_or_else(|| has_active_fullscreen(&self.clients, self.desktop, &self.monitors))
    }

    /// Last published `_NFUA_FULLSCREEN_PID` (`0` when no fullscreen client or PID unset).
    pub fn fullscreen_pid(&self) -> u32 {
        self.fullscreen_pid.unwrap_or(0)
    }

    /// Synchronously apply the `0.00 ms` esports fullscreen bypass BEFORE fullscreen geometry or
    /// map requests hit the X server: suspends `engine` + `halo`, tears down `corner_desktop` and
    /// pending corner settles, drops ALL active client `c.redirect`s, and hides/squares Modern
    /// shadows & corners on all clients.
    fn suspend_for_fullscreen_now(&mut self) -> bool {
        let engine_changed = self.engine.set_fullscreen_suspend(true);
        let halo_changed = self.halo.set_fullscreen_suspend(&self.x.conn, true, &mut self.clients);
        if !engine_changed && !halo_changed {
            return false;
        }
        self.sync_corner_desktop();
        self.pending_corner_settle.clear();
        self.corner_settle_due = None;
        self.pending_glass_refresh = false;
        let redirected: Vec<Window> = self
            .clients
            .iter()
            .filter_map(|(&w, c)| c.redirect.is_some().then_some(w))
            .collect();
        for w in redirected {
            self.drop_redirect(w);
        }
        if self.any_halo_or_modern_active() || self.look.corner_radius > 0 {
            for w in self.list.clone() {
                self.hide_shadows(w);
                self.update_shape(w);
            }
        }
        true
    }

    /// Resume selective compositing, GPU halos, and Modern corners after exiting fullscreen.
    fn resume_from_fullscreen_now(&mut self) -> bool {
        let engine_changed = self.engine.set_fullscreen_suspend(false);
        let halo_changed = self.halo.set_fullscreen_suspend(&self.x.conn, false, &mut self.clients);
        if !engine_changed && !halo_changed {
            return false;
        }
        for &w in self.clients.keys() {
            self.recheck.insert(w);
        }
        if self.any_halo_or_modern_active() || self.look.corner_radius > 0 {
            for w in self.list.clone() {
                self.hide_shadows(w);
                self.update_shape(w);
            }
        }
        if self.glass_cfg.glass_enabled {
            for w in self.list.clone() {
                if self.clients.get(&w).is_some_and(|c| c.shown && c.extents != Extents::NONE) {
                    self.update_title(w);
                }
            }
        }
        self.bump_glass_backdrop_gen();
        true
    }

    /// Publish root `_NFUA_FULLSCREEN_ACTIVE` (`1|0`), `_NFUA_FULLSCREEN_PID` (`u32`), atomically
    /// write `$XDG_RUNTIME_DIR/nfua/wm-fullscreen.json` ONLY on transition, suspend selective/glass
    /// XComposite redirection during fullscreen, and suspend duplicate XI2 raw key hooks.
    pub fn update_fullscreen_active(&mut self) {
        let fs_pid = active_fullscreen_pid(&self.clients, self.focus, self.desktop, &self.monitors);
        let active = fs_pid.is_some();
        let pid_val = fs_pid.unwrap_or(0);
        if self.fullscreen_active != Some(active) || self.fullscreen_pid != Some(pid_val) {
            self.fullscreen_active = Some(active);
            self.fullscreen_pid = Some(pid_val);
            self.x
                .set_cardinals(self.x.root, self.x.atoms._NFUA_FULLSCREEN_ACTIVE, &[u32::from(active)]);
            self.x
                .set_cardinals(self.x.root, self.x.atoms._NFUA_FULLSCREEN_PID, &[pid_val]);
            self.fullscreen_seq = self.fullscreen_seq.wrapping_add(1);
            if let Some(path) = fullscreen_hint_path() {
                let _ = write_fullscreen_hint(&path, active, pid_val, self.fullscreen_seq);
            }
            self.sync_raw_suspension();
            if active {
                self.suspend_for_fullscreen_now();
            } else {
                self.resume_from_fullscreen_now();
            }
        } else if !active && (self.engine.is_fullscreen_suspended() || self.halo.is_fullscreen_suspended()) {
            self.resume_from_fullscreen_now();
        }
    }

    /// True when frosted glass titlebars are enabled and not suspended by a fullscreen client.
    #[inline]
    pub fn is_title_glass_active(&self) -> bool {
        nfua_common_rs::glass::should_refresh_glass(
            self.glass_cfg.glass_enabled,
            self.engine.is_fullscreen_suspended(),
        )
    }

    /// React to root `_NFUA_WALLPAPER_BLUR_SEQ` `PropertyNotify`: coalesce a visible-titlebar glass
    /// repaint ONLY when glass is enabled, not fullscreen-suspended, and in `Live144Hz` mode.
    pub fn on_wallpaper_blur_seq(&mut self) {
        if !self.is_title_glass_active()
            || self.glass_cfg.glass_live_wallpaper != nfua_common_rs::glass::GlassLiveMode::Live144Hz
        {
            return;
        }
        self.pending_glass_refresh = true;
    }

    /// Notify persistent glass surfaces (`nfua-taskbar`, open glass popups) that window stacking,
    /// visibility, or settled geometry changed behind them.
    ///
    /// Strictly gated by `glass_enabled && !engine.is_fullscreen_suspended()`: when a fullscreen
    /// game is active, returns `false` immediately with zero X11 traffic (`0.00 ns` esports tax).
    #[inline]
    pub fn bump_glass_backdrop_gen(&mut self) -> bool {
        if !nfua_common_rs::glass::should_refresh_glass(
            self.glass_enabled,
            self.engine.is_fullscreen_suspended(),
        ) {
            return false;
        }
        self.glass_backdrop_gen = self.glass_backdrop_gen.wrapping_add(1).max(1);
        self.x.set_cardinals(
            self.x.root,
            self.x.atoms._NFUA_GLASS_BACKDROP_GEN,
            &[self.glass_backdrop_gen],
        );
        true
    }

    /// Current `_NFUA_GLASS_BACKDROP_GEN` value published by this WM.
    pub fn glass_backdrop_gen(&self) -> u32 {
        self.glass_backdrop_gen
    }

    /// True when `nfua-sessiond` owns `_NFUA_SESSION_RAW_HOOKS` on this display.
    fn session_handles_raw_hooks(&self) -> bool {
        self.x
            .conn
            .get_selection_owner(self.x.atoms._NFUA_SESSION_RAW_HOOKS)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.owner != x11rb::NONE)
    }

    fn sync_raw_suspension(&mut self) {
        let want_suspend = self.fullscreen_active()
            && self.drag.is_none()
            && self.raw.is_some()
            && self.session_handles_raw_hooks();
        if let Some(w) = self.raw.as_mut() {
            w.set_suspended(&self.x.conn, self.x.root, want_suspend);
        }
        let delegated = u32::from(want_suspend && self.conf.raw_input_hooks);
        self.x.set_cardinals(
            self.x.root,
            self.x.atoms._NFUA_WM_RAW_SUPER_DELEGATED,
            &[delegated],
        );
    }
}

/// True when an executable/comm basename belongs to a trusted NFUA shell component.
pub fn is_trusted_shell_binary_name(name: &str, in_test: bool) -> bool {
    let base = name.strip_suffix(" (deleted)").unwrap_or(name);
    if base.starts_with("nfua-") || base.starts_with("nfua_") {
        return true;
    }
    in_test && base.starts_with("integration_wm")
}

/// What the fullscreen focus guards decide on: the clients, the focused one, the current
/// desktop and the monitors.
pub struct FocusView<'a> {
    pub clients: &'a HashMap<Window, Client>,
    pub focus: Option<Window>,
    pub desktop: u32,
    pub monitors: &'a [Rect],
}

impl FocusView<'_> {
    fn game(&self, c: &Client) -> bool {
        c.state.fullscreen || is_borderless_fullscreen_on(c, self.monitors)
    }

    fn monitor_of(&self, c: &Client) -> usize {
        geom::monitor_for(self.monitors, c.outer)
    }

    /// `win` is in use, a fullscreen window itself, or a dialog of one of those.
    fn part_of_game(&self, win: Window) -> bool {
        let Some(c) = self.clients.get(&win) else { return false };
        if self.focus == Some(win) || self.game(c) {
            return true;
        }
        transient_ancestors(self.clients, win)
            .into_iter()
            .any(|a| self.focus == Some(a) || self.clients.get(&a).is_some_and(|p| self.game(p)))
    }

    /// The fullscreen game in use: the focused window itself, or the game a focused dialog of it
    /// belongs to.
    pub fn game_in_use(&self) -> Option<&Client> {
        let f = self.clients.get(&self.focus?)?;
        if self.game(f) {
            return Some(f);
        }
        transient_ancestors(self.clients, f.win).iter().filter_map(|a| self.clients.get(a)).find(|a| self.game(a))
    }

    /// The fullscreen game in use (it or its dialog has the keyboard) is on the monitor of `win`,
    /// and `win` is not part of it. Working on another monitor stays possible.
    /// A security surface is never held back.
    pub fn blocks_focus(&self, win: Window) -> bool {
        let Some(c) = self.clients.get(&win).filter(|c| !c.secure && !self.part_of_game(win)) else { return false };
        let here = self.monitor_of(c);
        self.game_in_use().is_some_and(|g| self.monitor_of(g) == here)
    }

    /// A fullscreen window shows on the monitor of `win` (or bringing `win` would switch the desktop
    /// away from one), and `win` is not part of it. Dialogs on another monitor come up as usual.
    pub fn blocks_activation(&self, win: Window) -> bool {
        let Some(c) = self.clients.get(&win).filter(|c| !c.secure && !self.part_of_game(win)) else { return false };
        let shown = |g: &Client| is_active_fullscreen(g, self.desktop, self.monitors);
        if !c.on_desktop(self.desktop) {
            return self.clients.values().any(shown);
        }
        let here = self.monitor_of(c);
        self.clients.values().any(|g| g.win != win && shown(g) && self.monitor_of(g) == here)
    }
}

/// The focused window is a shown security surface and `win`, another window, grabbed the keyboard
/// by itself: it goes straight back to the prompt. The user still moves it with a click or the
/// switcher (those go through the WM, which marks the new window active first).
pub fn secure_keeps_focus(clients: &HashMap<Window, Client>, focus: Option<Window>, win: Window) -> bool {
    focus != Some(win)
        && focus.and_then(|f| clients.get(&f)).is_some_and(|f| f.secure && f.shown)
        && clients.get(&win).is_some_and(|c| !c.secure)
}

/// Pure predicate backing root `_NFUA_FULLSCREEN_ACTIVE`: true when any non-shell, non-hidden
/// client on `desktop` has `state.fullscreen == true` or is a borderless normal window covering a
/// whole monitor.
pub fn has_active_fullscreen(clients: &HashMap<Window, Client>, desktop: u32, monitors: &[Rect]) -> bool {
    clients.values().any(|c| is_active_fullscreen(c, desktop, monitors))
}

/// Active fullscreen client PID (`Some(pid)` when any active fullscreen client exists, preferring
/// the focused client if it is fullscreen, else deterministically choosing an active fullscreen
/// client with a non-zero PID; `None` when no active fullscreen client exists).
pub fn active_fullscreen_pid(
    clients: &HashMap<Window, Client>,
    focus: Option<Window>,
    desktop: u32,
    monitors: &[Rect],
) -> Option<u32> {
    if let Some(f) = focus.and_then(|w| clients.get(&w)) {
        if is_active_fullscreen(f, desktop, monitors) {
            return Some(f.pid);
        }
    }
    clients
        .values()
        .filter(|c| is_active_fullscreen(c, desktop, monitors))
        .min_by_key(|c| (c.pid == 0, c.win))
        .map(|c| c.pid)
}

/// Runtime hint file consumed by `nfua-sched` (`$XDG_RUNTIME_DIR/nfua/wm-fullscreen.json`).
pub fn fullscreen_hint_path() -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    if dir.is_empty() {
        return None;
    }
    Some(std::path::PathBuf::from(dir).join("nfua/wm-fullscreen.json"))
}

/// Atomically write `{"active":true|false,"pid":<u32>,"seq":<u64>}\n` (`0644`, `<= 128 B`) using a
/// PID-scoped temporary file + rename so `nfua-sched` inotify sees a complete JSON payload on wake.
pub fn write_fullscreen_hint(
    path: &std::path::Path,
    active: bool,
    pid: u32,
    seq: u64,
) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let Some(parent) = path.parent() else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent dir"));
    };
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".wm-fullscreen.{}.{seq}.tmp", std::process::id()));
    let body = format!("{{\"active\":{active},\"pid\":{pid},\"seq\":{seq}}}\n");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    if let Err(e) = file.write_all(body.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let _ = file.set_permissions(std::fs::Permissions::from_mode(0o644));
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// `c` counts for [`has_active_fullscreen`].
pub fn is_active_fullscreen(c: &Client, desktop: u32, monitors: &[Rect]) -> bool {
    !c.kind.is_shell()
        && !c.state.hidden
        && c.on_desktop(desktop)
        && (c.state.fullscreen || is_borderless_fullscreen_on(c, monitors))
}

/// An X rectangle from ours.
fn x_rect(r: Rect) -> Rectangle {
    Rectangle { x: r.x as i16, y: r.y as i16, width: r.w.max(0) as u16, height: r.h.max(0) as u16 }
}

pub fn buttons_of(c: &Client) -> Buttons {
    Buttons { minimize: c.can_minimize(), maximize: c.can_maximize() }
}

/// Managed transient parents of `win`, nearest first. Stops at unknown parents and cycles.
pub fn transient_ancestors(clients: &HashMap<Window, Client>, win: Window) -> Vec<Window> {
    let mut out = Vec::new();
    let mut cur = win;
    while let Some(p) = clients.get(&cur).and_then(|c| c.transient_for) {
        if p == win || out.contains(&p) || !clients.contains_key(&p) {
            break;
        }
        out.push(p);
        cur = p;
    }
    out
}

/// Minimized managed ancestors that would keep the transient `win` from showing.
pub fn hidden_ancestors(clients: &HashMap<Window, Client>, win: Window) -> Vec<Window> {
    transient_ancestors(clients, win).into_iter().filter(|p| clients[p].state.hidden).collect()
}

/// An undecorated window exactly as large as one of `monitors`.
pub fn covers_monitor_on(c: &Client, monitors: &[Rect]) -> bool {
    !c.decorated() && monitors.contains(&c.outer)
}

/// Undecorated normal window that fills a whole monitor: a borderless fullscreen game without
/// `_NET_WM_STATE_FULLSCREEN`. A smaller undecorated window (windowed borderless) is never one.
/// A mapped client that never drew shows nothing but the stale screen it was mapped over (no
/// background of its own: games, GL / Vulkan surfaces). The server copies a window's contents along
/// with every move, so moving it on screen — e.g. one title bar up when it drops its decorations or
/// goes fullscreen right after the map — would show the whole desktop under it jumped by that much,
/// with a ghost band of the old picture where it grew. Drawn windows and pure resizes in place are fine.
fn stale_pixels_would_move(c: &Client, from: (i32, i32), to: (i32, i32)) -> bool {
    c.unpainted != x11rb::NONE && c.shown && c.client_mapped && c.redirect.is_none() && from != to
}

/// Paint the whole of `win` black, as its first frame would. Same as a black background pixel.
fn fill_black(conn: &impl x11rb::connection::Connection, win: Window) {
    let Ok(gc) = conn.generate_id() else { return };
    if conn.create_gc(gc, win, &CreateGCAux::new().foreground(0).graphics_exposures(0)).is_ok() {
        let all = Rectangle { x: 0, y: 0, width: u16::MAX, height: u16::MAX };
        let _ = conn.poly_fill_rectangle(win, gc, &[all]);
        let _ = conn.free_gc(gc);
    }
}

pub fn is_borderless_fullscreen_on(c: &Client, monitors: &[Rect]) -> bool {
    !c.kind.is_shell() && c.kind == WinType::Normal && !c.state.hidden && covers_monitor_on(c, monitors)
}

/// Whether the user may drag `c` around on `monitors`: anything but real fullscreen, borderless
/// fullscreen, and shell windows. Windowed borderless windows remain draggable.
pub fn may_move(c: &Client, monitors: &[Rect]) -> bool {
    !c.state.fullscreen && !c.kind.is_shell() && !is_borderless_fullscreen_on(c, monitors)
}

/// The user is moving `win` right now (past the click threshold).
/// Whether the user is resizing `win` right now (the dragged window or a glued partner).
pub fn user_resizing(drag: Option<&Drag>, glued: &[GluedPartner], win: Window) -> bool {
    drag.is_some_and(|d| {
        d.began && matches!(d.op, DragOp::Resize(_)) && (d.win == win || glued.iter().any(|p| p.win == win))
    })
}

/// Pure corner-phase decision for a frame given UI style, resolved physical radius `r`,
/// fullscreen suspend state, and whether the window is actively moving/resizing/gliding.
#[inline]
pub fn desired_corner_phase_for(
    ui_style: UiStyle,
    r: i32,
    fullscreen_suspended: bool,
    moving_or_resizing: bool,
) -> CornerPhase {
    if r <= 0 {
        return CornerPhase::None;
    }
    match ui_style {
        UiStyle::Classic => CornerPhase::ClassicShape,
        UiStyle::Modern => {
            if fullscreen_suspended {
                CornerPhase::None
            } else if moving_or_resizing {
                CornerPhase::ModernDragShape
            } else {
                CornerPhase::ModernSettledAa
            }
        }
    }
}

/// Whether `update_shape` has work to do: an unshaped frame keeps its rounding in line (cheap, sends
/// nothing when right); a mirrored client shape only changes with the size or the decorations.
pub fn shape_needed(shaped: bool, resized: bool, redecorated: bool, force: bool) -> bool {
    !shaped || resized || redecorated || force
}

pub fn user_moving(drag: Option<&Drag>, win: Window) -> bool {
    drag.is_some_and(|d| d.win == win && d.began && d.op == DragOp::Move)
}

/// Modifier combinations of the Alt + left drag grab: Alt alone, with Caps Lock and / or Num Lock.
pub fn alt_drag_modifiers() -> [ModMask; 4] {
    let (alt, lock, num) = (ModMask::M1, ModMask::LOCK, ModMask::M2);
    [alt, alt | lock, alt | num, alt | lock | num]
}

/// A press that starts an Alt + left drag move: button 1 with Alt and no Shift / Ctrl / Super.
pub fn is_alt_drag_press(state: u16, button: u8) -> bool {
    let (shift, ctrl, alt, sup) = (
        u16::from(ModMask::SHIFT),
        u16::from(ModMask::CONTROL),
        u16::from(ModMask::M1),
        u16::from(ModMask::M4),
    );
    button == 1 && state & alt != 0 && state & (shift | ctrl | sup) == 0
}

/// The window keyboard actions work on: the focused client unless it belongs to the shell
/// (desktop, docks). `None` makes Alt+F4 open the Shut Down box.
pub fn key_target(focus: Option<Window>, clients: &HashMap<Window, Client>) -> Option<Window> {
    focus.filter(|w| clients.get(w).is_some_and(|c| !c.kind.is_shell()))
}

/// Key repeat of a held Alt+F4 or Super+Pause starts the app only once.
const SHUTDOWN_DIALOG_DEBOUNCE: Duration = Duration::from_millis(700);
/// Key repeat of a held Super+Print does not spam screenshots.
const QUICK_SCREENSHOT_DEBOUNCE: Duration = Duration::from_millis(400);

/// Program that shows the Shut Down box.
const SHUTDOWN_DIALOG_APP: &str = "nfua-taskbar";
/// Program that shows Settings -> System -> About (`Super+Pause`).
const SETTINGS_APP: &str = "nfua-settings";
/// Program that saves instant full-screen screenshots (`Super+Print`).
const SNIP_APP: &str = "nfua-snip";

/// Resolve a shell companion command: optional test override (words split on blanks),
/// else `app` or `dev_app` next to this program, else `app` on `PATH`, with `extra_args`.
pub fn shell_app_argv(
    app: &str,
    dev_app: &str,
    extra_args: &[&str],
    override_cmd: Option<&str>,
    exe: Option<&std::path::Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<Vec<std::ffi::OsString>> {
    use std::ffi::OsString;
    if let Some(words) = override_cmd.map(str::split_whitespace) {
        let argv: Vec<OsString> = words.map(OsString::from).collect();
        return (!argv.is_empty()).then_some(argv);
    }
    let runnable = |p: &std::path::Path| {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let sibling = exe.and_then(std::path::Path::parent).and_then(|dir| {
        [app, dev_app].iter().map(|n| dir.join(n)).find(|p| runnable(p))
    });
    let found = sibling.or_else(|| {
        std::env::split_paths(path_var?).map(|d| d.join(app)).find(|p| runnable(p))
    })?;
    let mut argv = Vec::with_capacity(1 + extra_args.len());
    argv.push(found.into_os_string());
    argv.extend(extra_args.iter().map(OsString::from));
    Some(argv)
}

/// Rectangles of the live monitors, in their order.
fn rects_of(live: &[LiveMonitor]) -> Vec<Rect> {
    live.iter().map(|m| Rect::new(m.rect.x, m.rect.y, m.rect.w, m.rect.h)).collect()
}

fn mon_rect(r: Rect) -> MonRect {
    MonRect::new(r.x, r.y, r.w, r.h)
}

/// How far (logical px at the window's scale) the pointer has to be past the current home's edge
/// before a dragged window takes the scale of the monitor it is over.
const DRAG_SEAM_LPX: f64 = 12.0;

/// Home of a dragged window with the pointer at `p`: the monitor under the pointer, once the
/// pointer is at least `margin` px away from the current home (or there is no valid one).
fn drag_home(monitors: &[MonRect], current: Option<usize>, p: (i32, i32), margin: i64) -> Option<usize> {
    let under = mscale::index_at(monitors, p.0, p.1)?;
    match current.and_then(|c| monitors.get(c).map(|m| (c, m))) {
        Some((c, _)) if c == under => Some(c),
        Some((c, m)) if m.dist2(p.0, p.1) < margin.saturating_mul(margin) => Some(c),
        _ => Some(under),
    }
}

/// Cursor set for frames at `scale`: the session's for the session scale, else one per scale,
/// made on first use (about four at most).
fn cursors_at<'a>(
    session: &'a mut CursorManager,
    others: &'a mut Vec<(u16, CursorManager)>,
    session_scale: f32,
    scale: f32,
    conn: &x11rb::rust_connection::RustConnection,
    screen: usize,
) -> &'a mut CursorManager {
    if (scale - session_scale).abs() < 0.001 {
        return session;
    }
    let pct = pct_of(f64::from(scale));
    let i = match others.iter().position(|(p, _)| *p == pct) {
        Some(i) => i,
        None => {
            others.push((pct, CursorManager::new(conn, screen, scale)));
            others.len() - 1
        }
    };
    &mut others[i].1
}

/// Identity of a table entry (name and place) for [`Wm::push_scale`]; 0 when there is none.
fn monitor_identity(m: Option<&mscale::MonitorScale>) -> u64 {
    use std::hash::{Hash, Hasher};
    let Some(m) = m else { return 0 };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&m.name, m.rect).hash(&mut h);
    h.finish() | 1
}

/// Command line of the Shut Down box: `NFUA_WM_SHUTDOWN_CMD` (words split on blanks, for tests),
/// else `nfua-taskbar` next to this program (also its development name `nfua-taskbar-rs`), else the
/// first `nfua-taskbar` on `PATH`. `None` when there is none: this program is never started in its place.
pub fn shutdown_dialog_argv(
    override_cmd: Option<&str>,
    exe: Option<&std::path::Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<Vec<std::ffi::OsString>> {
    shell_app_argv(SHUTDOWN_DIALOG_APP, "nfua-taskbar-rs", &["--shutdown-dialog"], override_cmd, exe, path_var)
}

/// Command line for `Super+Pause`: opens `nfua-settings --page about`.
pub fn system_about_argv(
    override_cmd: Option<&str>,
    exe: Option<&std::path::Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<Vec<std::ffi::OsString>> {
    shell_app_argv(SETTINGS_APP, "nfua-settings-rs", &["--page", "about"], override_cmd, exe, path_var)
}

/// Command line for `Super+Print`: invokes `nfua-snip --quick-save`.
pub fn quick_screenshot_argv(
    override_cmd: Option<&str>,
    exe: Option<&std::path::Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<Vec<std::ffi::OsString>> {
    shell_app_argv(SNIP_APP, "nfua-snip-rs", &["--quick-save"], override_cmd, exe, path_var)
}

/// Spawn a detached, cleanly reaped child process without blocking the WM event loop.
/// `NFUA_WM_NO_SPAWN=1` logs what would run without spawning.
fn spawn_detached_shell_app(label: &str, argv: &[std::ffi::OsString]) -> Option<u32> {
    use std::os::unix::process::CommandExt as _;
    if std::env::var("NFUA_WM_NO_SPAWN").is_ok_and(|v| v == "1") {
        debug(&format!("{label} (not started): {argv:?}"));
        return None;
    }
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid, sigemptyset and sigprocmask are async-signal-safe and only touch the child.
    unsafe {
        cmd.pre_exec(|| {
            // The WM blocks its signals for signalfd; the child must not inherit that.
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            libc::setsid();
            Ok(())
        });
    }
    match nfua_common_rs::paths::spawn_reaped(&mut cmd) {
        Ok(pid) => Some(pid),
        Err(e) => {
            debug(&format!("{label}: {e}"));
            None
        }
    }
}

/// Start the Shut Down box in its own session. `NFUA_WM_NO_SPAWN=1` only reports what would run.
pub fn launch_shutdown_dialog() -> Option<u32> {
    let over = std::env::var("NFUA_WM_SHUTDOWN_CMD").ok().filter(|v| !v.trim().is_empty());
    let exe = std::env::current_exe().ok();
    let path = std::env::var_os("PATH");
    let Some(argv) = shutdown_dialog_argv(over.as_deref(), exe.as_deref(), path.as_deref()) else {
        debug("shutdown dialog: no nfua-taskbar found");
        return None;
    };
    spawn_detached_shell_app("shutdown dialog", &argv)
}

/// Start Settings on the System About page (`Super+Pause`), detached and reaped.
pub fn launch_system_about() -> Option<u32> {
    let over = std::env::var("NFUA_WM_ABOUT_CMD").ok().filter(|v| !v.trim().is_empty());
    let exe = std::env::current_exe().ok();
    let path = std::env::var_os("PATH");
    let Some(argv) = system_about_argv(over.as_deref(), exe.as_deref(), path.as_deref()) else {
        debug("system about: no nfua-settings found");
        return None;
    };
    spawn_detached_shell_app("system about", &argv)
}

/// Trigger an instant full-screen screenshot (`Super+Print`), detached and reaped.
pub fn launch_quick_screenshot() -> Option<u32> {
    let over = std::env::var("NFUA_WM_QUICKSHOT_CMD").ok().filter(|v| !v.trim().is_empty());
    let exe = std::env::current_exe().ok();
    let path = std::env::var_os("PATH");
    let Some(argv) = quick_screenshot_argv(over.as_deref(), exe.as_deref(), path.as_deref()) else {
        debug("quick screenshot: no nfua-snip found");
        return None;
    };
    spawn_detached_shell_app("quick screenshot", &argv)
}

/// Normal visible, minimizable windows on `desktop` in `order` (bottom-to-top) for `Super+M`.
pub fn minimize_all_targets(
    clients: &HashMap<Window, Client>,
    order: &[Window],
    desktop: u32,
) -> Vec<Window> {
    order
        .iter()
        .copied()
        .filter(|&w| {
            clients.get(&w).is_some_and(|c| {
                !c.kind.is_shell()
                    && c.can_minimize()
                    && c.on_desktop(desktop)
                    && !c.state.hidden
                    && c.shown
                    && hidden_ancestors(clients, w).is_empty()
            })
        })
        .collect()
}

/// Windows to restore for `Super+Shift+M`: the still-minimized subset of `stack` in stacking order,
/// or if `stack` is empty/stale, all currently iconified normal windows on `desktop` in `order`.
pub fn restore_minimized_all_targets(
    clients: &HashMap<Window, Client>,
    order: &[Window],
    desktop: u32,
    stack: &[Window],
) -> Vec<Window> {
    let restorable = |w: Window| {
        clients.get(&w).is_some_and(|c| {
            !c.kind.is_shell() && c.kind.framed() && c.on_desktop(desktop) && c.state.hidden
        })
    };
    let mut from_stack = Vec::new();
    for &w in stack {
        if restorable(w) && !from_stack.contains(&w) {
            from_stack.push(w);
        }
    }
    if !from_stack.is_empty() {
        return from_stack;
    }
    order.iter().copied().filter(|&w| restorable(w)).collect()
}

/// Decision computed for `Super+Home` ("Minimize other windows" toggle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MinimizeOthersDecision {
    /// Minimize these other normal visible windows (bottom-to-top) and remember `(active, ids)`.
    Minimize(Vec<Window>),
    /// Restore these previously minimized windows (bottom-to-top) behind `active`.
    Restore(Vec<Window>),
    /// Nothing to minimize or restore.
    None,
}

/// Pure state transition for `Super+Home`: minimizes all other visible normal windows on `desktop`
/// (excluding `active`, its ancestors, and its own transient dialogs), or restores the remembered
/// windows behind `active` when pressed again while `active` is still focused and alone.
pub fn plan_minimize_others_toggle(
    clients: &HashMap<Window, Client>,
    order: &[Window],
    desktop: u32,
    active: Window,
    remembered: Option<&(Window, Vec<Window>)>,
) -> MinimizeOthersDecision {
    let Some(ac) = clients.get(&active) else {
        return MinimizeOthersDecision::None;
    };
    if ac.kind.is_shell() || !ac.kind.framed() || !ac.on_desktop(desktop) || ac.state.hidden {
        return MinimizeOthersDecision::None;
    }
    let active_ancestors = transient_ancestors(clients, active);
    let others: Vec<Window> = order
        .iter()
        .copied()
        .filter(|&w| {
            w != active
                && !active_ancestors.contains(&w)
                && !transient_ancestors(clients, w).contains(&active)
                && clients.get(&w).is_some_and(|c| {
                    !c.kind.is_shell()
                        && c.can_minimize()
                        && c.on_desktop(desktop)
                        && !c.state.hidden
                        && c.shown
                        && hidden_ancestors(clients, w).is_empty()
                })
        })
        .collect();
    if !others.is_empty() {
        return MinimizeOthersDecision::Minimize(others);
    }
    if let Some((owner, ids)) = remembered {
        if *owner == active {
            let mut to_restore = Vec::new();
            for &w in ids {
                if w != active
                    && !to_restore.contains(&w)
                    && clients.get(&w).is_some_and(|c| {
                        !c.kind.is_shell()
                            && c.kind.framed()
                            && c.on_desktop(desktop)
                            && c.state.hidden
                    })
                {
                    to_restore.push(w);
                }
            }
            if !to_restore.is_empty() {
                return MinimizeOthersDecision::Restore(to_restore);
            }
        }
    }
    MinimizeOthersDecision::None
}

/// Move `windows` to the top of `raised`, preserving their relative bottom-to-top order.
pub fn raise_windows_in_order(raised: &mut Vec<Window>, windows: &[Window]) {
    for &w in windows {
        raised.retain(|&x| x != w);
        raised.push(w);
    }
}

/// Splice `windows` immediately below `anchor` in `raised`, preserving their bottom-to-top order
/// so `anchor` remains stacked on top.
pub fn splice_windows_below(raised: &mut Vec<Window>, anchor: Window, windows: &[Window]) {
    for &w in windows {
        raised.retain(|&x| x != w);
    }
    if let Some(pos) = raised.iter().position(|&x| x == anchor) {
        for (i, &w) in windows.iter().enumerate() {
            raised.insert(pos + i, w);
        }
    } else {
        raised.extend_from_slice(windows);
    }
}

/// Whether a client gets the invisible resize ring around its frame.
///
/// Frameless (client-side decorated, `_MOTIF_WM_HINTS` decorations = 0) windows get it too: they
/// draw no border of their own the WM could grab. Snapped windows stay resizable; only full
/// maximize, fullscreen, shell windows, popups / splash / notifications (types that never get a
/// frame) and shaped windows go without.
pub fn wants_grip(c: &Client) -> bool {
    c.shown
        && c.kind.framed()
        && !c.kind.is_shell()
        && !c.state.maximized()
        && !c.state.fullscreen
        && c.can_resize()
        && !c.shaped
}

/// Whether `c` gets the invisible resize ring around its frame, also excluding borderless-fullscreen
/// windows covering a monitor so the ring never bleeds onto an adjacent monitor.
pub fn wants_grip_on(c: &Client, monitors: &[Rect]) -> bool {
    wants_grip(c) && !is_borderless_fullscreen_on(c, monitors)
}

/// Effective [`PhysicsMode`] after honoring `a11y.json`'s `reduce_motion` toggle.
pub fn effective_physics_mode(configured: PhysicsMode, reduce_motion: bool) -> PhysicsMode {
    if reduce_motion { PhysicsMode::Off } else { configured }
}

/// Edge-bounce bounds for a gliding frame: only applied for pointer throws or `Elastic` mode,
/// and only when `goal` fits completely inside `area` (never trapping off-screen restores).
pub fn motion_bounds_for(mode: PhysicsMode, has_throw: bool, goal: Rect, area: Rect) -> Option<Rect> {
    let goal_in_area = goal.x >= area.x
        && goal.y >= area.y
        && goal.right() <= area.right()
        && goal.bottom() <= area.bottom();
    ((has_throw || mode == PhysicsMode::Elastic) && goal_in_area).then_some(area)
}

/// Whether a window that just mapped takes the keyboard.
///
/// - `eligible`: a focusable, visible normal / dialog / utility window on the current desktop.
/// - `user_time`: its `_NET_WM_USER_TIME`. An explicit `0` ("do not focus me on map":
///   `ShowInactive`, `gtk_window_set_focus_on_map(FALSE)`, `SWP_NOACTIVATE`) always vetoes, also
///   for a dialog of the active window. `None` (no user time) focuses as before.
/// - `focused_time`: the user time of the window in use (not one of `win`'s parents). A window
///   whose user time is older than that came from an action the user has moved on from.
/// - `fullscreen_blocks`: a fullscreen game is in use and `win` is not part of it.
pub fn may_take_focus_on_map(
    eligible: bool,
    user_time: Option<u32>,
    parent_active: bool,
    focused_time: Option<u32>,
    fullscreen_blocks: bool,
) -> bool {
    if !eligible || fullscreen_blocks {
        return false;
    }
    match user_time {
        Some(0) => false,
        // X server time wraps every 49.7 days: compare as a signed distance.
        // A focused window without a real user time (0) sets no baseline.
        Some(t) => parent_active || focused_time.filter(|&f| f != 0).is_none_or(|f| (t.wrapping_sub(f) as i32) >= 0),
        None => true,
    }
}

/// Pure rule deciding whether `_NET_ACTIVE_WINDOW` must be demoted to urgency attention instead of
/// stealing focus or switching virtual desktops.
pub fn should_block_activate(source: u32, drag_active: bool, fullscreen_blocks: bool) -> bool {
    drag_active || (source != 2 && fullscreen_blocks)
}

fn sync_a11y_config(cfg: &nfua_common_rs::a11y::A11yConfig) -> bool {
    nfua_common_rs::a11y::apply_config_to_gate(cfg);
    cfg.reduce_motion
}

fn reduce_motion_enabled() -> bool {
    if cfg!(test) {
        false
    } else {
        sync_a11y_config(&nfua_common_rs::a11y::load_from(
            &nfua_common_rs::a11y::a11y_file(),
        ))
    }
}

/// Diagnostics on stderr when `NFUA_WM_DEBUG` is set.
pub fn debug(msg: &str) {
    if std::env::var_os("NFUA_WM_DEBUG").is_some() {
        eprintln!("nfua-wm: {msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Motif, Protocols};
    use crate::geom::SizeHints;

    #[test]
    fn drag_home_needs_the_pointer_well_past_the_seam() {
        let mons = [MonRect::new(0, 0, 3840, 2160), MonRect::new(3840, 0, 1920, 1080)];
        let m = 24;
        // Wobbling one pixel either side of the seam never changes the home.
        for x in [3838, 3839, 3840, 3841, 3842, 3860] {
            assert_eq!(drag_home(&mons, Some(0), (x, 500), m), Some(0), "x={x}");
        }
        assert_eq!(drag_home(&mons, Some(0), (3864, 500), m), Some(1), "24 px in: taken");
        // Back the other way the same margin applies from the new home.
        assert_eq!(drag_home(&mons, Some(1), (3830, 500), m), Some(1));
        assert_eq!(drag_home(&mons, Some(1), (3815, 500), m), Some(0));
        // No home yet, or a stale one: the pointer decides at once.
        assert_eq!(drag_home(&mons, None, (3841, 500), m), Some(1));
        assert_eq!(drag_home(&mons, Some(9), (3841, 500), m), Some(1));
        // A whole flapping sequence: at most one change.
        let mut home = Some(0);
        let mut changes = 0;
        for i in 0..200 {
            let next = drag_home(&mons, home, (3839 + (i % 2) * 2, 500), m);
            changes += usize::from(next != home);
            home = next;
        }
        assert_eq!(changes, 0);
    }

    #[test]
    fn identical_monitors_keep_their_own_scale_keys() {
        let twin = |name: &str, out: Option<&str>| LiveMonitor {
            name: name.into(),
            output: out.map(Into::into),
            edid_key: Some("edid:ACR-0101-h0000000000000001".into()),
            ..LiveMonitor::default()
        };
        let mut mons = vec![twin("DP-1", Some("DP-1")), twin("DP-2", Some("DP-2")), twin("VIRT", None)];
        mons[2].edid_key = Some("edid:DEL-0001-00000005".into());
        crate::ewmh::qualify_twins(&mut mons);
        assert_eq!(mons[0].edid_key.as_deref(), Some("edid:ACR-0101-h0000000000000001@DP-1"));
        assert_eq!(mons[1].edid_key.as_deref(), Some("edid:ACR-0101-h0000000000000001@DP-2"));
        assert_eq!(mons[2].edid_key.as_deref(), Some("edid:DEL-0001-00000005"));
        let file = ScalesFile::from_map(
            serde_json::json!({"monitors": {
                "edid:ACR-0101-h0000000000000001@DP-1": 1.0,
                "edid:ACR-0101-h0000000000000001@DP-2": 1.5,
            }})
            .as_object()
            .unwrap(),
        );
        assert_eq!((file.pct_for(&mons[0]), file.pct_for(&mons[1])), (Some(100), Some(150)));
    }

    #[test]
    fn adoption_prefers_the_pushed_scale_and_reads_strictly() {
        // The scale a surviving window is drawn at: the WM's last push, else what the client says.
        let src = include_str!("wm.rs");
        let body = src.split("fn initial_dpi(&self, win: Window) -> Dpi {").nth(1).unwrap();
        let body = &body[..body.find("\n    }\n").unwrap()];
        assert!(body.contains("_NFUA_WINDOW_SCALE") && body.contains("pushed.map_or(created"), "{body}");
        assert!(body.contains("read_cardinals") && !body.contains("get32"), "strict wire shape: {body}");
    }

    fn mock_client(win: Window, kind: WinType, desktop: Option<u32>, state: State) -> Client {
        Client {
            win,
            frame: 0,
            pid: 0,
            title: 0,
            grip: 0,
            grip_at: None,
            kind,
            state,
            motif: Motif::default(),
            hints: SizeHints::default(),
            protocols: Protocols::default(),
            input: true,
            secure: false,
            name: String::new(),
            instance: String::new(),
            class: String::new(),
            role: String::new(),
            transient_for: None,
            desktop,
            strut: None,
            float: Rect::default(),
            snap: None,
            tile: None,
            outer: Rect::default(),
            extents: Extents::NONE,
            orig_border: 0,
            shown: true,
            client_mapped: true,
            ignore_unmaps: 0,
            grabbed: false,
            shaped: false,
            listed: false,
            counters: Vec::new(),
            bypass: false,
            window_shape: None,
            no_wm_shadow: false,
            client_csd_radius: None,
            echoed_csd_radius: None,
            last_written_csd_radius: None,
            redirect: None,
            icon: None,
            life: Life::Fine,
            painted: None,
            rounding: Rounding::default(),
            shadows: Shadows::default(),
            unpainted: x11rb::NONE,
            dpi: Dpi::default(),
        }
    }

    #[test]
    fn frameless_resizable_windows_get_the_resize_ring() {
        // A client-side decorated window: no WM borders at all.
        let mut c = mock_client(1, WinType::Normal, Some(0), State::default());
        assert_eq!(c.extents, Extents::NONE);
        assert!(wants_grip(&c), "floating frameless window");
        c.snap = Some(crate::snap::Zone::Left);
        assert!(wants_grip(&c), "snapped windows stay resizable");
        c.snap = None;
        c.state.max_h = true;
        assert!(wants_grip(&c), "half maximized still has free edges");
        c.state.max_v = true;
        assert!(!wants_grip(&c), "maximized");
        c.state = State { fullscreen: true, ..State::default() };
        assert!(!wants_grip(&c), "fullscreen");
        c.state = State::default();
        c.shaped = true;
        assert!(!wants_grip(&c), "shaped");
        c.shaped = false;
        c.shown = false;
        assert!(!wants_grip(&c), "hidden");
        for kind in [WinType::Desktop, WinType::Dock, WinType::Splash, WinType::Popup] {
            assert!(!wants_grip(&mock_client(2, kind, None, State::default())), "{kind:?}");
        }
        let mut fixed = mock_client(3, WinType::Normal, Some(0), State::default());
        fixed.motif.resize = false;
        assert!(!wants_grip(&fixed), "not resizable");
    }

    #[test]
    fn alt_f4_closes_a_window_but_asks_how_to_leave_on_the_desktop() {
        let mut clients = HashMap::new();
        clients.insert(1, mock_client(1, WinType::Desktop, None, State::default()));
        clients.insert(2, mock_client(2, WinType::Dock, None, State::default()));
        clients.insert(3, mock_client(3, WinType::Normal, Some(0), State::default()));
        clients.insert(4, mock_client(4, WinType::Dialog, Some(0), State::default()));
        // A normal window or a dialog (the Shut Down box itself too) is closed.
        assert_eq!(key_target(Some(3), &clients), Some(3));
        assert_eq!(key_target(Some(4), &clients), Some(4));
        // Desktop, taskbar, nothing or a window that is gone: the Shut Down box opens.
        for focus in [Some(1), Some(2), None, Some(99)] {
            assert_eq!(key_target(focus, &clients), None, "{focus:?}");
        }
    }

    #[test]
    fn shutdown_dialog_command_is_found_and_never_this_program() {
        use std::ffi::{OsStr, OsString};
        use std::os::unix::fs::PermissionsExt as _;
        let words = |v: Option<Vec<OsString>>| v.map(|a| a.iter().map(|w| w.to_string_lossy().into_owned()).collect::<Vec<_>>());
        // Test override, split on blanks.
        assert_eq!(
            words(shutdown_dialog_argv(Some("/bin/echo  --shutdown-dialog"), None, None)),
            Some(vec!["/bin/echo".to_string(), "--shutdown-dialog".to_string()])
        );
        assert_eq!(shutdown_dialog_argv(Some("   "), None, None), None);

        let dir = std::env::temp_dir().join(format!("nfua-wm-sdlg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (bin, other) = (dir.join("bin"), dir.join("path"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let exe = bin.join("nfua-wm");
        let put = |p: &std::path::Path| {
            std::fs::write(p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        put(&exe);
        // Nothing installed: no command at all, never the window manager itself.
        assert_eq!(shutdown_dialog_argv(None, Some(&exe), Some(OsStr::new(""))), None);
        // On PATH.
        put(&other.join("nfua-taskbar"));
        let got = words(shutdown_dialog_argv(None, Some(&exe), Some(other.as_os_str()))).unwrap();
        assert_eq!(got, [other.join("nfua-taskbar").to_string_lossy().into_owned(), "--shutdown-dialog".into()]);
        // A file that cannot run does not count; the one next to this program wins over PATH.
        std::fs::write(bin.join("nfua-taskbar"), "").unwrap();
        let got = words(shutdown_dialog_argv(None, Some(&exe), Some(other.as_os_str()))).unwrap();
        assert_eq!(got[0], other.join("nfua-taskbar").to_string_lossy());
        put(&bin.join("nfua-taskbar"));
        let got = words(shutdown_dialog_argv(None, Some(&exe), Some(other.as_os_str()))).unwrap();
        assert_eq!(got[0], bin.join("nfua-taskbar").to_string_lossy());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fullscreen_active_tracks_non_shell_visible_clients_on_current_desktop() {
        let monitors = [Rect::new(0, 0, 1920, 1200)];
        let mut clients = HashMap::new();
        assert!(!has_active_fullscreen(&clients, 0, &monitors));

        // Shell windows (desktop / dock) never set fullscreen active.
        clients.insert(
            1,
            mock_client(1, WinType::Desktop, None, State { fullscreen: true, ..State::default() }),
        );
        clients.insert(
            2,
            mock_client(2, WinType::Dock, None, State { fullscreen: true, ..State::default() }),
        );
        assert!(!has_active_fullscreen(&clients, 0, &monitors));

        // Hidden (minimized) fullscreen client does not count.
        clients.insert(
            3,
            mock_client(
                3,
                WinType::Normal,
                Some(0),
                State { fullscreen: true, hidden: true, ..State::default() },
            ),
        );
        assert!(!has_active_fullscreen(&clients, 0, &monitors));

        // Fullscreen client on another desktop does not count on desktop 0, but counts on desktop 1.
        clients.insert(
            4,
            mock_client(4, WinType::Normal, Some(1), State { fullscreen: true, ..State::default() }),
        );
        assert!(!has_active_fullscreen(&clients, 0, &monitors));
        assert!(has_active_fullscreen(&clients, 1, &monitors));

        // Sticky fullscreen client counts on every desktop.
        clients.insert(
            5,
            mock_client(
                5,
                WinType::Normal,
                Some(2),
                State { fullscreen: true, sticky: true, ..State::default() },
            ),
        );
        assert!(has_active_fullscreen(&clients, 0, &monitors));
        assert!(has_active_fullscreen(&clients, 3, &monitors));
    }

    #[test]
    fn borderless_monitor_sized_game_layers_above_dock_and_sets_fullscreen_active() {
        let monitors = [Rect::new(0, 0, 1920, 1200)];
        let mut game = mock_client(10, WinType::Normal, Some(0), State::default());
        game.motif.decorated = false;
        game.outer = monitors[0];

        assert!(!game.decorated());
        assert_eq!(game.layer(true, true), crate::stack::Layer::Fullscreen);
        assert_eq!(game.layer(true, false), crate::stack::Layer::Normal);

        let mut clients = HashMap::new();
        clients.insert(10, game);
        assert!(has_active_fullscreen(&clients, 0, &monitors));
        // Decorated window of same outer size is NOT treated as borderless fullscreen.
        clients.get_mut(&10).unwrap().motif.decorated = true;
        assert!(!has_active_fullscreen(&clients, 0, &monitors));
    }

    #[test]
    fn active_fullscreen_pid_prefers_focused_client_and_writes_atomic_hint() {
        let monitors = [Rect::new(0, 0, 3840, 2160)];
        let mut clients = HashMap::new();
        assert_eq!(active_fullscreen_pid(&clients, None, 0, &monitors), None);

        let mut g1 = mock_client(10, WinType::Normal, Some(0), State { fullscreen: true, ..State::default() });
        g1.pid = 4242;
        let mut g2 = mock_client(20, WinType::Normal, Some(0), State { fullscreen: true, ..State::default() });
        g2.pid = 7777;
        clients.insert(10, g1);
        clients.insert(20, g2);

        // Prefers focused fullscreen client.
        assert_eq!(active_fullscreen_pid(&clients, Some(20), 0, &monitors), Some(7777));
        assert_eq!(active_fullscreen_pid(&clients, Some(10), 0, &monitors), Some(4242));
        // Without focus, falls back deterministically to active fullscreen client with non-zero PID.
        assert_eq!(active_fullscreen_pid(&clients, None, 0, &monitors), Some(4242));

        // Atomic hint file write & overwrite.
        let dir = std::env::temp_dir().join(format!("nfua-wm-fs-hint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hint = dir.join("nfua/wm-fullscreen.json");
        write_fullscreen_hint(&hint, true, 4242, 1).unwrap();
        let text = std::fs::read_to_string(&hint).unwrap();
        assert_eq!(text, "{\"active\":true,\"pid\":4242,\"seq\":1}\n");
        assert!(text.len() <= 128);
        write_fullscreen_hint(&hint, false, 0, 2).unwrap();
        assert_eq!(
            std::fs::read_to_string(&hint).unwrap(),
            "{\"active\":false,\"pid\":0,\"seq\":2}\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windowed borderless game: no title bar (motif decorations = 0), placed by
    /// itself (PPosition / USPosition), smaller than the monitor.
    fn windowed_borderless_game(win: Window, outer: Rect) -> Client {
        let mut game = mock_client(win, WinType::Normal, Some(0), State::default());
        game.motif.decorated = false;
        game.hints.positioned = true;
        game.hints.user_position = true;
        game.outer = outer;
        game.float = outer;
        game
    }

    #[test]
    fn windowed_borderless_game_is_never_locked_in_the_fullscreen_layer() {
        let monitors = [Rect::new(0, 0, 3840, 2160), Rect::new(3840, 0, 1920, 1080)];
        for outer in [
            Rect::new(200, 150, 1920, 1080),
            Rect::new(0, 0, 3840, 2100), // one dimension short of the monitor
            Rect::new(10, 0, 3840, 2160), // monitor-sized but shifted
            Rect::new(3840, 0, 1600, 900),
        ] {
            let game = windowed_borderless_game(10, outer);
            assert!(!game.decorated());
            assert!(!covers_monitor_on(&game, &monitors), "{outer:?}");
            assert!(!is_borderless_fullscreen_on(&game, &monitors), "{outer:?}");
            for on_top in [true, false] {
                assert_eq!(
                    game.layer(is_borderless_fullscreen_on(&game, &monitors), on_top),
                    crate::stack::Layer::Normal,
                    "{outer:?}"
                );
            }
            assert!(may_move(&game, &monitors), "{outer:?} must stay draggable");
            let clients = HashMap::from([(10, game)]);
            assert!(!has_active_fullscreen(&clients, 0, &monitors), "{outer:?}");
        }
        // Exactly as large as the second monitor: borderless fullscreen there (not Alt-draggable).
        let full = windowed_borderless_game(11, monitors[1]);
        assert!(is_borderless_fullscreen_on(&full, &monitors));
        assert!(!may_move(&full, &monitors), "borderless fullscreen must not be hijacked by Alt+LMB");
        // A minimized borderless-fullscreen game is no longer one.
        let mut hidden = windowed_borderless_game(11, monitors[1]);
        hidden.state.hidden = true;
        assert!(!is_borderless_fullscreen_on(&hidden, &monitors));
        // Real fullscreen windows, borderless fullscreen, and shell windows are not dragged; everything else is.
        let mut fs = windowed_borderless_game(12, monitors[0]);
        fs.state.fullscreen = true;
        assert!(!may_move(&fs, &monitors));
        assert!(!may_move(&mock_client(13, WinType::Dock, None, State::default()), &monitors));
        assert!(!may_move(&mock_client(14, WinType::Desktop, None, State::default()), &monitors));
        assert!(may_move(&mock_client(15, WinType::Dialog, Some(0), State::default()), &monitors));
        assert!(may_move(&mock_client(16, WinType::Utility, Some(0), State::default()), &monitors));
        let mut maxed = mock_client(17, WinType::Normal, Some(0), State::default());
        (maxed.state.max_h, maxed.state.max_v) = (true, true);
        assert!(may_move(&maxed, &monitors), "a maximized window is dragged out of maximize");
    }

    #[test]
    fn alt_left_drag_press_is_recognised_with_lock_keys_only() {
        let m = |mm: ModMask| u16::from(mm);
        let (alt, lock, num) = (m(ModMask::M1), m(ModMask::LOCK), m(ModMask::M2));
        assert!(is_alt_drag_press(alt, 1));
        assert!(is_alt_drag_press(alt | lock, 1));
        assert!(is_alt_drag_press(alt | num | lock, 1));
        // Button 1 already down in the state mask does not matter.
        assert!(is_alt_drag_press(alt | 0x100, 1));
        assert!(!is_alt_drag_press(0, 1));
        assert!(!is_alt_drag_press(alt, 3));
        assert!(!is_alt_drag_press(alt | m(ModMask::CONTROL), 1), "Ctrl+Alt is left to others");
        assert!(!is_alt_drag_press(alt | m(ModMask::SHIFT), 1));
        assert!(!is_alt_drag_press(alt | m(ModMask::M4), 1));
        // Every passively grabbed combination is accepted by the press filter.
        for mm in alt_drag_modifiers() {
            assert!(is_alt_drag_press(m(mm), 1), "{mm:?}");
        }
        assert!(crate::config::WmConfig::default().alt_drag, "on by default");
    }

    #[test]
    fn a_focused_window_without_a_user_time_sets_no_baseline() {
        // The focused window's 0 is "no time": later maps may take the focus, also once the
        // server clock is past 2^31 ms (24.8 days of uptime).
        for t in [5, 0x7fff_ffff, 0x8000_0000, 0xdead_beef, u32::MAX] {
            assert!(may_take_focus_on_map(true, Some(t), false, Some(0), false), "{t:#x}");
        }
        // The incoming window's own explicit 0 still vetoes.
        assert!(!may_take_focus_on_map(true, Some(0), false, Some(0), false));
        assert!(!may_take_focus_on_map(true, Some(0), true, Some(0), false));
        // A real baseline keeps the wrapping comparison.
        assert!(!may_take_focus_on_map(true, Some(0x8000_0001), false, Some(1), false));
        assert!(may_take_focus_on_map(true, Some(0x8000_0001), false, Some(0x8000_0000), false));
    }

    #[test]
    fn fullscreen_guards_follow_the_monitor_of_the_game() {
        let monitors = [Rect::new(0, 0, 1920, 1080), Rect::new(1920, 0, 1920, 1080)];
        let at = |c: &mut Client, x: i32, w: i32, h: i32| c.outer = Rect::new(x, 0, w, h);
        let mut clients = HashMap::new();
        let mut game = mock_client(1, WinType::Normal, Some(0), State { fullscreen: true, ..State::default() });
        at(&mut game, 0, 1920, 1080);
        let mut game_dialog = mock_client(2, WinType::Dialog, Some(0), State::default());
        game_dialog.transient_for = Some(1);
        // The game's dialog sits mostly on the second monitor: the game's monitor still counts.
        game_dialog.outer = Rect::new(1700, 100, 600, 400);
        let mut here = mock_client(3, WinType::Dialog, Some(0), State::default());
        at(&mut here, 600, 600, 400);
        let mut there = mock_client(4, WinType::Dialog, Some(0), State::default());
        at(&mut there, 2400, 600, 400);
        let mut elsewhere = mock_client(5, WinType::Normal, Some(1), State::default());
        at(&mut elsewhere, 2400, 600, 400);
        for c in [game, game_dialog, here, there, elsewhere] {
            clients.insert(c.win, c);
        }
        let view = |focus| FocusView { clients: &clients, focus: Some(focus), desktop: 0, monitors: &monitors };
        for focus in [1, 2] {
            let v = view(focus);
            assert_eq!(v.game_in_use().map(|g| g.win), Some(1), "focus {focus}");
            assert!(v.blocks_focus(3), "same monitor as the game");
            assert!(!v.blocks_focus(4), "another monitor");
            assert!(!v.blocks_focus(1) && !v.blocks_focus(2), "part of the game");
            assert!(v.blocks_activation(3));
            assert!(!v.blocks_activation(4), "a dialog on another monitor comes up");
            assert!(v.blocks_activation(5), "no desktop switch away from a game");
        }
        // Somebody else in use: no game in use, but activation over the shown game still waits.
        let v = view(4);
        assert!(v.game_in_use().is_none() && !v.blocks_focus(3));
        assert!(v.blocks_activation(3) && !v.blocks_activation(4));
    }

    #[test]
    fn a_password_prompt_is_never_held_back_by_a_fullscreen_window_and_keeps_the_keyboard() {
        use crate::stack::Layer;
        let monitors = [Rect::new(0, 0, 1920, 1080)];
        let mut viewer = mock_client(1, WinType::Normal, Some(0), State { fullscreen: true, ..State::default() });
        viewer.outer = monitors[0];
        let mut prompt = mock_client(2, WinType::Dialog, Some(0), State { above: true, ..State::default() });
        prompt.outer = Rect::new(660, 390, 600, 300);
        let mut lookalike = mock_client(3, WinType::Dialog, Some(0), State { above: true, ..State::default() });
        lookalike.outer = prompt.outer;
        let dock = mock_client(4, WinType::Dock, None, State::default());
        // Without the flag (unverified owner) the prompt is an ordinary "above" dialog.
        assert_eq!(prompt.layer(false, true), Layer::Above);
        prompt.secure = true;
        for on_top in [true, false] {
            assert_eq!(prompt.layer(false, on_top), Layer::Secure);
            assert!(prompt.layer(false, on_top) > viewer.layer(false, true));
            assert!(prompt.layer(false, on_top) > dock.layer(false, true));
        }
        // Minimized, below or fullscreen requests change nothing about where it is stacked.
        let mut odd = mock_client(5, WinType::Dialog, Some(0), State { below: true, fullscreen: true, ..State::default() });
        odd.secure = true;
        assert_eq!(odd.layer(true, true), Layer::Secure);

        let clients: HashMap<Window, Client> = [viewer, prompt, lookalike, dock].into_iter().map(|c| (c.win, c)).collect();
        let view = |focus| FocusView { clients: &clients, focus: Some(focus), desktop: 0, monitors: &monitors };
        let v = view(1);
        assert_eq!(v.game_in_use().map(|g| g.win), Some(1));
        assert!(!v.blocks_focus(2) && !v.blocks_activation(2), "the prompt comes up over the fullscreen window");
        assert!(v.blocks_focus(3) && v.blocks_activation(3), "a lookalike without the verified flag waits");

        // With the prompt focused, a window that focuses itself gives the keyboard straight back.
        assert!(secure_keeps_focus(&clients, Some(2), 1));
        assert!(secure_keeps_focus(&clients, Some(2), 3));
        assert!(!secure_keeps_focus(&clients, Some(2), 2), "the prompt itself");
        assert!(!secure_keeps_focus(&clients, Some(1), 3), "no prompt in use");
        assert!(!secure_keeps_focus(&clients, None, 1));
        let mut hidden = clients;
        hidden.get_mut(&2).unwrap().shown = false;
        assert!(!secure_keeps_focus(&hidden, Some(2), 1), "a prompt that is not shown holds nothing");
    }

    #[test]
    fn new_windows_never_take_the_keyboard_from_a_fullscreen_game_or_against_their_user_time() {
        // F1: a fullscreen game in use blocks every window that is not part of it.
        assert!(!may_take_focus_on_map(true, None, false, None, true));
        assert!(!may_take_focus_on_map(true, Some(500), true, Some(10), true));
        // F2: an explicit 0 always vetoes, also for a dialog of the active window.
        assert!(!may_take_focus_on_map(true, Some(0), true, None, false));
        assert!(!may_take_focus_on_map(true, Some(0), false, None, false));
        // No user time (file choosers): focus as before.
        assert!(may_take_focus_on_map(true, None, false, Some(900), false));
        assert!(may_take_focus_on_map(true, None, true, None, false));
        // EWMH focus stealing prevention: older than what the user did in the focused window.
        assert!(!may_take_focus_on_map(true, Some(100), false, Some(200), false));
        assert!(may_take_focus_on_map(true, Some(200), false, Some(200), false), "same action");
        assert!(may_take_focus_on_map(true, Some(300), false, Some(200), false));
        assert!(may_take_focus_on_map(true, Some(100), true, Some(200), false), "the parent is in use");
        // Server time wraps: 5 ms after the wrap is newer than 10 ms before it.
        assert!(may_take_focus_on_map(true, Some(5), false, Some(u32::MAX - 10), false));
        assert!(!may_take_focus_on_map(false, Some(300), false, None, false), "not eligible");
        let src = include_str!("wm.rs");
        let manage = src.split("// The dialog of the window in use takes the focus even without a user time").nth(1).unwrap();
        assert!(manage[..1600].contains("may_take_focus_on_map(eligible, user_time, parent_active, focused_time, fullscreen_blocks)"));
    }

    #[test]
    fn foreign_popups_give_way_to_a_fullscreen_game() {
        use crate::stack::{popup_layer, Layer};
        assert_eq!(popup_layer(Layer::Popup, true), Layer::Above);
        assert!(Layer::Above < Layer::Fullscreen);
        assert_eq!(popup_layer(Layer::Popup, false), Layer::Popup, "the game's own or no game: on top");
        assert_eq!(popup_layer(Layer::Normal, true), Layer::Normal, "only popups move");
    }

    #[test]
    fn window_memory_skips_helpers_toasts_and_fixed_size_bare_windows() {
        let normal = |state: State| mock_client(1, WinType::Normal, Some(0), state);
        let mut main = normal(State::default());
        assert!(main.memorable(), "a decorated main window");
        main.motif.decorated = false;
        assert!(main.memorable(), "a resizable CSD main window");
        main.hints.min = (480, 176);
        main.hints.max = (480, 176);
        assert!(!main.memorable(), "an undecorated window of fixed size (updater box, Wine popup)");
        assert!(!normal(State { skip_taskbar: true, ..State::default() }).memorable(), "tool window / toast");
        assert!(!normal(State { skip_pager: true, ..State::default() }).memorable(), "splash");
        let mut dlg = normal(State::default());
        dlg.transient_for = Some(9);
        assert!(!dlg.memorable());
        // Size floor: 200 logical px each way.
        assert!(memory::big_enough(Rect::new(0, 0, 400, 400), 400));
        assert!(!memory::big_enough(Rect::new(0, 0, 1, 1), 200));
        assert!(!memory::big_enough(Rect::new(0, 0, 480, 176), 200), "too short");
    }

    #[test]
    fn client_placed_bare_windows_are_never_cascaded() {
        let src = include_str!("wm.rs");
        assert!(src.contains("if !adopt && !covering && c.memorable() && c.decorated() {"));
    }

    #[test]
    fn gtk_gets_one_workarea_per_monitor() {
        let areas = [Rect::new(0, 0, 1920, 1140), Rect::new(1920, 0, 3840, 2100)];
        assert_eq!(crate::ewmh::gtk_workareas(&areas), vec![0, 0, 1920, 1140, 1920, 0, 3840, 2100]);
        assert!(crate::ewmh::gtk_workareas(&[]).is_empty());
    }

    #[test]
    fn a_menu_that_focuses_itself_does_not_become_the_active_window() {
        use crate::events::focus_owner;
        let managed = |w: Window| w == 10;
        assert_eq!(focus_owner(WinType::Normal, None, managed, 5), Some(5));
        assert_eq!(focus_owner(WinType::Dialog, Some(10), managed, 5), Some(5));
        assert_eq!(focus_owner(WinType::Popup, Some(10), managed, 5), Some(10), "its parent is in use");
        assert_eq!(focus_owner(WinType::Splash, None, managed, 5), None, "the active window stays");
        assert_eq!(focus_owner(WinType::Popup, Some(11), managed, 5), None, "unknown parent");
    }

    #[test]
    fn a_shaped_client_moved_without_resize_sends_no_shape_requests() {
        assert!(!shape_needed(true, false, false, false), "move of a shaped (CSD) window: nothing");
        assert!(shape_needed(true, true, false, false), "resize");
        assert!(shape_needed(true, false, true, false), "decorations changed");
        assert!(shape_needed(true, false, false, true), "forced");
        assert!(shape_needed(false, false, false, false), "rounding check (sends nothing when right)");
        let src = include_str!("wm.rs");
        let body = src.split("pub fn apply_geometry(&mut self, win: Window, force: bool) {").nth(1).unwrap();
        let body = &body[..body.find("\n    }\n").unwrap()];
        assert!(body.contains("if shape_needed(shaped, resized, redecorated, force) {"));
    }

    #[test]
    fn children_of_a_window_being_resized_are_looked_at_once_the_drag_ends() {
        let edges = ResizeEdges::new(false, true, false, true);
        let resize = Drag { began: true, ..Drag::new(7, DragOp::Resize(edges), (0, 0), Rect::default()) };
        let glued = [GluedPartner {
            win: 9,
            origin_outer: Rect::default(),
            min_outer: (1, 1),
            edges: ResizeEdges::new(true, false, false, false),
            was_snapped: true,
        }];
        assert!(user_resizing(Some(&resize), &[], 7));
        assert!(user_resizing(Some(&resize), &glued, 9), "a glued partner resizes too");
        assert!(!user_resizing(Some(&resize), &glued, 8));
        let unstarted = Drag::new(7, DragOp::Resize(edges), (0, 0), Rect::default());
        assert!(!user_resizing(Some(&unstarted), &[], 7), "not past the threshold yet");
        let moving = Drag { began: true, ..Drag::new(7, DragOp::Move, (0, 0), Rect::default()) };
        assert!(!user_resizing(Some(&moving), &[], 7));
        assert!(!user_resizing(None, &[], 7));
        // end_drag looks at the resized window (and its partners) once.
        let src = include_str!("wm.rs");
        let end = src.split("pub fn end_drag(&mut self) {").nth(1).unwrap();
        assert!(end[..end.find("\n    }\n").unwrap()].contains("self.recheck.insert(d.win);"));
    }

    #[test]
    fn close_and_focus_clicks_never_wait_on_the_server() {
        let src = include_str!("wm.rs");
        let close = src.split("pub fn close(&mut self, win: Window) {").nth(1).unwrap();
        let close = &close[..close.find("\n    }\n").unwrap()];
        assert!(close.contains("self.cached_server_time()") && !close.contains("self.server_time()"));
        let mark = src.split("pub fn mark_active(&mut self, win: Option<Window>) {").nth(1).unwrap();
        let mark = &mark[..mark.find("\n    }\n").unwrap()];
        assert!(!mark.contains("update_title") && mark.contains("pending_paints"), "titles repaint after the replay");
        let events = include_str!("events.rs");
        assert!(
            events.contains("self.paint_pending();\n        self.flush_alpha_shapes(Instant::now());\n        self.sync_shm_idle"),
            "drained before the flush"
        );
    }

    #[test]
    fn client_position_requests_do_not_fight_the_users_drag() {
        let drag = |win, op, began| Drag { began, ..Drag::new(win, op, (0, 0), Rect::default()) };
        assert!(user_moving(Some(&drag(7, DragOp::Move, true)), 7));
        assert!(!user_moving(Some(&drag(7, DragOp::Move, false)), 7), "not yet past the threshold");
        assert!(!user_moving(Some(&drag(7, DragOp::Move, true)), 8));
        assert!(!user_moving(Some(&drag(7, DragOp::Resize(ResizeEdges::new(false, true, false, true)), true)), 7));
        assert!(!user_moving(None, 7));
    }

    #[test]
    fn resize_pacing_coalesces_bursts() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let edges = ResizeEdges::new(false, true, false, true);
        let mut d = Drag::new(1, DragOp::Resize(edges), (0, 0), Rect::default());
        // The first resize goes out at once.
        assert!(d.may_apply(t0));
        d.note_geometry(t0, true);
        assert_eq!(d.wait(t0), None);
        // A burst within 12 ms is held back as one pending resize.
        for step in [1, 4, 8, 11] {
            let now = t0 + ms(step);
            assert!(!d.may_apply(now), "{step} ms");
            d.note_geometry(now, false);
            assert!(d.pending);
        }
        assert_eq!(d.last_apply_at, Some(t0), "nothing sent during the burst");
        assert_eq!(d.wait(t0 + ms(11)), Some(ms(1)));
        assert_eq!(d.wait(t0 + ms(4)), Some(ms(8)));
        // After 12 ms the held-back size is due (what flush_pending_drag sends).
        let t12 = t0 + ms(RESIZE_PACE_MS);
        assert_eq!(d.wait(t12), Some(Duration::ZERO));
        assert!(d.pending && d.may_apply(t12));
        d.note_geometry(t12, true);
        assert!(!d.pending);
        assert_eq!((d.last_apply_at, d.wait(t12)), (Some(t12), None));
    }

    #[test]
    fn move_pace_is_one_per_scanout_4_ms_at_144_hz_and_resize_pace_stays_12_ms() {
        assert_eq!(MOVE_PACE_MAX, Duration::from_millis(4));
        assert_eq!(move_pace_for(Duration::from_micros(6_944)), Duration::from_millis(4), "144 Hz: 4 ms");
        assert_eq!(move_pace_for(Duration::from_nanos(6_944_444)), Duration::from_millis(4));
        assert_eq!(move_pace_for(Duration::from_nanos(6_250_000)), Duration::from_millis(4), "160 Hz: 4 ms");
        assert_eq!(move_pace_for(Duration::from_nanos(16_666_667)), Duration::from_millis(4), "60 Hz: 4 ms");
        assert_eq!(move_pace_for(Duration::from_nanos(976_563)), Duration::from_nanos(976_563), "1024 Hz");
        assert_eq!(move_pace_for(Duration::from_nanos(250_000)), Duration::from_nanos(250_000), "4000 Hz");
        assert_eq!(move_pace_for(Duration::from_nanos(50_000)), MOVE_PACE_MIN);
        assert_eq!(MOVE_PACE_MIN, Duration::from_micros(125));
        assert_eq!(RESIZE_PACE, Duration::from_millis(12));
        let edges = ResizeEdges::new(false, true, false, true);
        assert_eq!(Drag::new(1, DragOp::Move, (0, 0), Rect::default()).pace(), MOVE_PACE_MAX);
        assert_eq!(Drag::new(1, DragOp::Resize(edges), (0, 0), Rect::default()).pace(), RESIZE_PACE);
    }

    #[test]
    fn first_move_past_the_threshold_goes_out_at_once() {
        let t0 = Instant::now();
        let m = Drag::new(1, DragOp::Move, (0, 0), Rect::default());
        assert_eq!(m.last_apply_at, None);
        assert!(m.may_apply(t0), "0 ms: no wait on the first pixel");
        assert_eq!(m.wait(t0), None, "nothing held back, the loop does not wake early");
    }

    #[test]
    fn an_8000_hz_burst_of_moves_is_paced_at_4_ms() {
        let t0 = Instant::now();
        let mut m = Drag::new(1, DragOp::Move, (0, 0), Rect::default());
        // One second of an 8000 Hz mouse: a motion every 125 µs.
        let mut sent = 0;
        for i in 0..8000u64 {
            let now = t0 + Duration::from_micros(i * 125);
            let apply = m.may_apply(now);
            sent += usize::from(apply);
            m.note_geometry(now, apply);
        }
        // 250 Hz instead of 8000: 32x fewer configures (4000 Hz: 16x).
        assert_eq!(sent, 250);
        // The last motion (at 999.875 ms) is held back and wakes the loop within the pace.
        assert!(m.pending);
        let last = t0 + Duration::from_micros(7999 * 125);
        let wait = m.wait(last).expect("held back");
        assert!(wait <= MOVE_PACE_MAX, "{wait:?}");
        // At the due time the held-back position goes out (flush_pending_drag).
        let due = m.last_apply_at.unwrap() + MOVE_PACE_MAX;
        assert_eq!(m.wait(due), Some(Duration::ZERO));
        assert!(m.may_apply(due));
        m.note_geometry(due, true);
        assert_eq!((m.pending, m.wait(due)), (false, None));
    }

    #[test]
    fn an_8000_hz_burst_of_moves_is_paced_per_scanout_at_1024_hz() {
        let t0 = Instant::now();
        let mut m = Drag::new(1, DragOp::Move, (0, 0), Rect::default());
        m.move_pace = move_pace_for(Duration::from_nanos(976_563));
        let mut sent = 0;
        for i in 0..8000u64 {
            let now = t0 + Duration::from_micros(i * 125);
            let apply = m.may_apply(now);
            sent += usize::from(apply);
            m.note_geometry(now, apply);
        }
        // One move per scanout although the samples (125 us) never line up with it (976.6 us).
        assert!((1023..=1025).contains(&sent), "{sent}");
        // After a pause the grid restarts: the next move goes out at once, the one after a pace later.
        let later = t0 + Duration::from_secs(3);
        assert!(m.may_apply(later));
        m.note_geometry(later, true);
        assert_eq!(m.last_apply_at, Some(later));
        assert!(!m.may_apply(later + Duration::from_micros(500)), "never two moves back to back");
    }

    #[test]
    fn a_4000_hz_burst_inside_the_pace_holds_back_only_the_newest_move() {
        let t0 = Instant::now();
        let mut m = Drag::new(1, DragOp::Move, (0, 0), Rect::default());
        m.note_geometry(t0, true);
        for us in [250, 500, 750, 1000, 2000, 3750] {
            let now = t0 + Duration::from_micros(us);
            assert!(!m.may_apply(now), "{us} µs");
            m.note_geometry(now, false);
        }
        assert_eq!(m.last_apply_at, Some(t0));
        assert_eq!(m.wait(t0 + Duration::from_micros(250)), Some(Duration::from_micros(3750)));
        assert_eq!(m.wait(t0 + Duration::from_micros(3750)), Some(Duration::from_micros(250)), "exact, never early");
        assert!(m.may_apply(t0 + MOVE_PACE_MAX));
    }

    #[test]
    fn main_loop_sleeps_no_longer_than_the_held_back_drag() {
        let src = include_str!("lib.rs");
        assert!(src.contains("wm.next_drag_wait()"), "poll timeout follows the drag pace");
        assert!(src.contains("wm.flush_pending_drag()"), "held-back geometry goes out after the events");
        let body = include_str!("wm.rs");
        let body = body.split("pub fn flush_pending_drag(&mut self) {").nth(1).unwrap();
        let body = &body[..body.find("\n    }\n").unwrap()];
        assert!(body.contains("d.pending && d.may_apply(now)") && body.contains("self.apply_geometry(d.win, false)"));
    }

    #[test]
    fn flush_pending_drag_flushes_the_held_back_geometry_at_once() {
        // The paced move fires from the poll timeout after drain_events has already flushed, so
        // without its own flush the ConfigureWindow waits in the write buffer for the next event.
        let src = include_str!("wm.rs");
        for f in ["pub fn flush_pending_drag(&mut self) {", "pub fn commit_pending_drag(&mut self) {"] {
            let body = src.split(f).nth(1).unwrap();
            let body = &body[..body.find("\n    }\n").unwrap()];
            let apply = body.find("self.apply_geometry(d.win, false)").expect(f);
            let flush = body.find("self.x.conn.flush()").unwrap_or_else(|| panic!("{f} never flushes"));
            assert!(apply < flush, "{f} flushes after applying the geometry");
        }
    }

    #[test]
    fn end_drag_always_commits_a_held_back_move_or_resize() {
        // end_drag sends `float` whenever a geometry is pending, whatever the pace says.
        let src = include_str!("wm.rs");
        let body = src.split("pub fn end_drag(&mut self) {").nth(1).unwrap();
        let body = &body[..body.find("\n    }\n").unwrap()];
        let flush = body.find("d.pending").expect("end_drag checks the pending geometry");
        let apply = body.find("self.apply_geometry(d.win, false)").expect("end_drag applies it");
        let take = body.find("self.drag.take()").unwrap();
        assert!(flush < apply && apply < take, "the geometry goes out before the drag ends");
        // The release itself goes through drag_motion (paced) and then end_drag (unpaced).
        let events = include_str!("events.rs");
        let release = events.split("fn on_release(").nth(1).unwrap();
        let release = &release[..release.find("return;").unwrap()];
        assert!(release.find("self.drag_motion(").unwrap() < release.find("self.finish_drag(").unwrap());
        let t0 = Instant::now();
        for op in [DragOp::Move, DragOp::Resize(ResizeEdges::new(true, false, true, false))] {
            let mut d = Drag::new(1, op, (0, 0), Rect::default());
            d.note_geometry(t0, true);
            d.note_geometry(t0 + Duration::from_millis(2), false);
            assert!(d.pending && !d.may_apply(t0 + Duration::from_millis(2)), "{op:?} held back by the pace");
        }
    }

    #[test]
    fn a_dragged_move_skips_the_per_tick_round_trips() {
        let src = include_str!("wm.rs");
        let body = src.split("pub fn apply_geometry(&mut self, win: Window, force: bool) {").nth(1).unwrap();
        let body = &body[..body.find("\n    }\n").unwrap()];
        // No redirect re-check (query_tree + 2 replies per child) on each move tick.
        assert!(body.contains("(resized || !user_moving(self.drag.as_ref(), win))"));
        assert!(body.contains("c.redirect.as_mut().filter(|_| resized)"));
        for sync in [".reply()", "query_pointer", "get_geometry", "get_property", "current_theme"] {
            assert!(!body.contains(sync), "{sync} in apply_geometry");
        }
        let motion = src.split("pub fn drag_motion(&mut self, x: i32, y: i32, mods: u16) {").nth(1).unwrap();
        let motion = &motion[..motion.find("\n    }\n").unwrap()];
        for slow in ["collect()", ".reply()", "current_theme", "Vec::new"] {
            assert!(!motion.contains(slow), "{slow} in drag_motion");
        }
    }

    fn dialog_for(win: Window, parent: Window) -> Client {
        let mut d = mock_client(win, WinType::Dialog, Some(0), State::default());
        d.transient_for = Some(parent);
        d
    }

    fn stack_of(clients: &HashMap<Window, Client>, raised: &[Window], monitors: &[Rect]) -> Vec<Window> {
        let items: Vec<crate::stack::Item> = raised
            .iter()
            .map(|w| &clients[w])
            .map(|c| crate::stack::Item {
                win: c.win,
                layer: c.layer(is_borderless_fullscreen_on(c, monitors), true),
                parent: c.transient_for,
            })
            .collect();
        crate::stack::order(&items)
    }

    #[test]
    fn file_dialog_stacks_directly_above_its_maximized_active_browser() {
        let monitors = [Rect::new(0, 0, 3840, 2160)];
        let mut browser = mock_client(1, WinType::Normal, Some(0), State::default());
        (browser.state.max_h, browser.state.max_v) = (true, true);
        let other = mock_client(2, WinType::Normal, Some(0), State::default());
        let clients = HashMap::from([(1, browser), (2, other), (3, dialog_for(3, 1))]);
        // Dialog mapped first, then the browser raised by a click: the dialog still rides on top.
        assert_eq!(stack_of(&clients, &[3, 2, 1], &monitors), [2, 1, 3]);
        assert_eq!(stack_of(&clients, &[1, 3, 2], &monitors), [1, 3, 2]);
        assert_eq!(transient_ancestors(&clients, 3), [1]);
        assert!(hidden_ancestors(&clients, 3).is_empty());
    }

    #[test]
    fn dialog_over_fullscreen_parent_is_lifted_with_it() {
        let monitors = [Rect::new(0, 0, 3840, 2160)];
        let mut game = mock_client(1, WinType::Normal, Some(0), State::default());
        game.state.fullscreen = true;
        let dock = mock_client(2, WinType::Dock, None, State::default());
        let clients = HashMap::from([(1, game), (2, dock), (3, dialog_for(3, 1))]);
        assert_eq!(stack_of(&clients, &[3, 1, 2], &monitors), [2, 1, 3]);
    }

    #[test]
    fn dialog_with_missing_or_unmanaged_parent_maps_on_top_of_the_current_desktop() {
        let monitors = [Rect::new(0, 0, 3840, 2160)];
        let browser = mock_client(1, WinType::Normal, Some(0), State::default());
        // WM_TRANSIENT_FOR names a window the WM does not know (gone, unmapped leader, other screen).
        let orphan = dialog_for(9, 0x0bad_f00d);
        let clients = HashMap::from([(1, browser), (9, orphan)]);
        assert!(transient_ancestors(&clients, 9).is_empty());
        assert!(hidden_ancestors(&clients, 9).is_empty());
        // Raised last by manage(): top of the normal layer, not lost below the browser.
        assert_eq!(stack_of(&clients, &[1, 9], &monitors), [1, 9]);
        assert!(clients[&9].on_desktop(0));
        // Cycles are cut, never followed forever.
        let mut a = dialog_for(20, 21);
        a.state.hidden = true;
        let cyc = HashMap::from([(20, a), (21, dialog_for(21, 20))]);
        assert_eq!(transient_ancestors(&cyc, 21), [20]);
        assert_eq!(hidden_ancestors(&cyc, 21), [20]);
    }

    #[test]
    fn dialog_of_a_minimized_window_brings_its_parent_chain_back() {
        let mut browser = mock_client(1, WinType::Normal, Some(0), State::default());
        browser.state.hidden = true;
        let mut settings = dialog_for(2, 1);
        settings.state.hidden = true;
        let clients = HashMap::from([(1, browser), (2, settings), (3, dialog_for(3, 2))]);
        assert_eq!(transient_ancestors(&clients, 3), [2, 1]);
        assert_eq!(hidden_ancestors(&clients, 3), [2, 1]);
    }

    #[test]
    fn only_a_shown_never_drawn_window_moving_on_screen_is_blanked() {
        let mut c = mock_client(1, WinType::Normal, Some(0), State::default());
        (c.shown, c.client_mapped, c.unpainted) = (true, true, 7);
        let (titled, bare) = ((2, 62), (0, 0));
        assert!(stale_pixels_would_move(&c, titled, bare), "losing the title bar moves it up 62 px");
        assert!(!stale_pixels_would_move(&c, bare, bare), "a resize in place copies nothing wrong");
        let drawn = Client { unpainted: x11rb::NONE, ..mock_client(1, WinType::Normal, Some(0), State::default()) };
        assert!(!stale_pixels_would_move(&Client { shown: true, client_mapped: true, ..drawn }, titled, bare));
        c.shown = false;
        assert!(!stale_pixels_would_move(&c, titled, bare), "nothing on screen while the frame is unmapped");
    }

    #[test]
    fn resize_sync_wait_gates_bursts_until_ack_or_40ms_timeout_fallback() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let edges = ResizeEdges::new(false, true, false, true);
        let mut d = Drag::new(7, DragOp::Resize(edges), (0, 0), Rect::default());

        // Step 1 applies immediately and arms an extended SyncWait.
        assert!(d.may_apply(t0));
        d.sync_wait = Some(SyncWait { win: 7, target: 240, extended: true, sent_at: t0 });
        d.note_geometry(t0, true);

        // At 16 ms (> RESIZE_PACE_MS = 12 ms), configure must STILL wait while SyncWait is unacked!
        let t16 = t0 + ms(16);
        assert!(!d.may_apply(t16), "held back for pending _NET_WM_SYNC_REQUEST ack");
        d.note_geometry(t16, false);
        assert!(d.pending);
        assert_eq!(d.wait(t16), Some(ms(24)), "main loop sleeps until the 40 ms sync timeout, not 12 ms");

        // Odd/in-flight or wrong-window counter notifications never prematurely release the gate.
        let sw = d.sync_wait.unwrap();
        assert!(!sw.satisfied_by(99, 240));
        assert!(!sw.satisfied_by(7, 239));
        assert!(!sw.satisfied_by(7, 241), "odd extended counter means still painting");
        assert!(sw.satisfied_by(7, 240), "even target completes extended frame");

        // Case A: client ack arrives at 18 ms -> immediately unblocked since >= 12 ms pace.
        let t18 = t0 + ms(18);
        d.sync_wait = None;
        assert!(d.may_apply(t18));
        d.note_geometry(t18, true);
        assert!(!d.pending);

        // Case B: fast client ack at 4 ms -> sync clears, pace still holds until 12 ms.
        let t20 = t0 + ms(20);
        d.sync_wait = Some(SyncWait { win: 7, target: 480, extended: true, sent_at: t20 });
        d.note_geometry(t20, true);
        d.sync_wait = None;
        assert!(!d.may_apply(t20 + ms(4)), "pace still caps fast client above 83 Hz");
        d.note_geometry(t20 + ms(4), false);
        assert_eq!(d.wait(t20 + ms(4)), Some(ms(8)));
        assert!(d.may_apply(t20 + ms(RESIZE_PACE_MS)));
        d.note_geometry(t20 + ms(RESIZE_PACE_MS), true);

        // Case C: stalled client never acks -> 40 ms timeout fallback guarantees resize never hangs.
        let t40_start = t0 + ms(40);
        d.sync_wait = Some(SyncWait { win: 7, target: 720, extended: true, sent_at: t40_start });
        d.note_geometry(t40_start, true);
        assert!(!d.may_apply(t40_start + ms(39)));
        d.note_geometry(t40_start + ms(39), false);
        assert_eq!(d.wait(t40_start + ms(39)), Some(ms(1)));
        assert_eq!(RESIZE_SYNC_TIMEOUT_MS, 40);
        assert!(d.may_apply(t40_start + ms(RESIZE_SYNC_TIMEOUT_MS)), "timeout releases stalled resize");
    }

    #[test]
    fn frame_creation_uses_north_west_gravity_and_none_background() {
        let src = include_str!("wm.rs");
        let body = src.split("fn frame_client(").nth(1).unwrap();
        let body = &body[..body.find("\n    }\n").unwrap()];
        assert!(body.contains(".background_pixmap(BackPixmap::NONE)"), "frame never clears to black");
        assert!(body.contains(".bit_gravity(Gravity::NORTH_WEST)"), "frame keeps pixels pinned on resize");

        let apply_body = src.split("pub fn apply_geometry(&mut self, win: Window, force: bool) {").nth(1).unwrap();
        let apply_body = &apply_body[..apply_body.find("\n    }\n").unwrap()];
        assert!(apply_body.contains("!user_resizing"), "no per-tick child query_tree round trips during resize");
    }

    #[test]
    fn resize_pace_tracks_160_hz_refresh_and_borderless_fullscreen_has_no_grip() {
        let edges = ResizeEdges::new(false, true, false, true);
        let t0 = Instant::now();
        let mut d = Drag::new(1, DragOp::Resize(edges), (0, 0), Rect::default());
        d.resize_pace = resize_pace_for(Duration::from_micros(6_250));
        assert_eq!(d.pace(), Duration::from_micros(6_250));
        assert_eq!(resize_pace_for(Duration::from_micros(10)), MOVE_PACE_MIN, "floored");
        assert_eq!(resize_pace_for(Duration::ZERO), MOVE_PACE_MIN);
        assert_eq!(resize_pace_for(Duration::from_millis(16)), Duration::from_millis(16), "no ceiling");
        d.note_geometry(t0, true);
        assert!(!d.may_apply(t0 + Duration::from_micros(6_000)));
        d.note_geometry(t0 + Duration::from_micros(6_000), false);
        assert_eq!(d.wait(t0 + Duration::from_micros(6_000)), Some(Duration::from_micros(250)));
        assert!(d.may_apply(t0 + Duration::from_micros(6_250)));

        let monitors = [Rect::new(0, 0, 3840, 2160), Rect::new(3840, 0, 1920, 1080)];
        let borderless = windowed_borderless_game(10, monitors[0]);
        assert!(wants_grip(&borderless));
        assert!(!wants_grip_on(&borderless, &monitors), "borderless-fullscreen must never bleed grip onto neighbor monitor");
        let smaller = windowed_borderless_game(11, Rect::new(100, 100, 1600, 900));
        assert!(wants_grip_on(&smaller, &monitors));

        assert_eq!(effective_physics_mode(PhysicsMode::Elastic, true), PhysicsMode::Off);
        assert_eq!(effective_physics_mode(PhysicsMode::Springs, true), PhysicsMode::Off);
        assert_eq!(effective_physics_mode(PhysicsMode::Elastic, false), PhysicsMode::Elastic);

        let area = Rect::new(0, 0, 1920, 1080);
        assert_eq!(motion_bounds_for(PhysicsMode::Springs, false, Rect::new(100, 100, 800, 600), area), None);
        assert_eq!(motion_bounds_for(PhysicsMode::Springs, true, Rect::new(100, 100, 800, 600), area), Some(area));
        assert_eq!(motion_bounds_for(PhysicsMode::Elastic, false, Rect::new(100, 100, 800, 600), area), Some(area));
        assert_eq!(motion_bounds_for(PhysicsMode::Elastic, false, Rect::new(2200, 100, 800, 600), area), None);
        assert_eq!(motion_bounds_for(PhysicsMode::Elastic, true, Rect::new(2200, 100, 800, 600), area), None);

        assert!(should_block_activate(2, true, false), "never switch focus mid-drag");
        assert!(should_block_activate(1, false, true), "background app blocked over fullscreen");
        assert!(!should_block_activate(2, false, true), "pager/switcher allowed over fullscreen");
        assert!(!should_block_activate(1, false, false), "descendant / fullscreen self / idle allowed");
    }

    #[test]
    fn shell_popup_binary_allowlist_requires_nfua_prefix_in_production() {
        assert!(is_trusted_shell_binary_name("nfua-startmenu", false));
        assert!(is_trusted_shell_binary_name("nfua-shell-bin", false));
        assert!(is_trusted_shell_binary_name("nfua-taskbar (deleted)", false));
        assert!(!is_trusted_shell_binary_name("chromium", false));
        assert!(!is_trusted_shell_binary_name("integration_wm-abc123", false));
        assert!(is_trusted_shell_binary_name("integration_wm-abc123", true));
    }

    #[test]
    fn sync_a11y_config_updates_color_vision_filter_live() {
        use nfua_common_rs::a11y::{
            active_color_filter, set_color_filter, A11yConfig, ColorVisionMode,
        };
        let prev = active_color_filter();
        let mut cfg = A11yConfig {
            reduce_motion: true,
            color_vision_mode: ColorVisionMode::Deuteranopia,
            color_vision_strength: 80,
            ..A11yConfig::default()
        };
        assert!(sync_a11y_config(&cfg));
        assert_eq!(active_color_filter(), Some((ColorVisionMode::Deuteranopia, 80)));

        cfg.reduce_motion = false;
        cfg.color_vision_mode = ColorVisionMode::Off;
        assert!(!sync_a11y_config(&cfg));
        assert_eq!(active_color_filter(), None);

        match prev {
            Some((mode, strength)) => set_color_filter(mode, strength),
            None => set_color_filter(ColorVisionMode::Off, 0),
        }
    }

    #[test]
    fn minimize_all_filters_shell_popups_other_desktops_and_non_minimizable_and_restores_stack() {
        let mut non_min = mock_client(5, WinType::Normal, Some(0), State::default());
        non_min.motif.minimize = false;
        let mut already_min = mock_client(6, WinType::Normal, Some(0), State::default());
        already_min.state.hidden = true;
        already_min.shown = false;

        let mut clients = HashMap::from([
            (1, mock_client(1, WinType::Desktop, None, State::default())),
            (2, mock_client(2, WinType::Dock, None, State::default())),
            (3, mock_client(3, WinType::Normal, Some(0), State::default())),
            (4, mock_client(4, WinType::Normal, Some(0), State::default())),
            (5, non_min),
            (6, already_min),
            (7, mock_client(7, WinType::Popup, Some(0), State::default())),
            (8, mock_client(8, WinType::Normal, Some(1), State::default())),
        ]);
        let order = vec![1, 2, 3, 4, 5, 6, 7, 8];

        // Super+M picks only visible, minimizable normal windows on desktop 0, bottom-to-top.
        let targets = minimize_all_targets(&clients, &order, 0);
        assert_eq!(targets, vec![3, 4]);

        // Simulate minimizing those targets.
        for &w in &targets {
            let c = clients.get_mut(&w).unwrap();
            c.state.hidden = true;
            c.shown = false;
        }
        // Pressing Super+M again when nothing is visible returns empty (caller keeps recorded stack).
        assert!(minimize_all_targets(&clients, &order, 0).is_empty());

        // Super+Shift+M restores the exact recorded stack in bottom-to-top order (not window 6
        // which was already minimized before Super+M!).
        let to_restore = restore_minimized_all_targets(&clients, &order, 0, &targets);
        assert_eq!(to_restore, vec![3, 4]);

        let mut raised = vec![1, 2, 6, 3, 5, 4];
        raise_windows_in_order(&mut raised, &to_restore);
        assert_eq!(raised, vec![1, 2, 6, 5, 3, 4], "stacking order [3, 4] preserved on top");

        // When stack is empty or stale (e.g. windows 3 and 4 already closed/restored), fallback
        // restores remaining iconified normal windows on desktop 0 (window 6).
        for &w in &to_restore {
            let c = clients.get_mut(&w).unwrap();
            c.state.hidden = false;
            c.shown = true;
        }
        assert_eq!(restore_minimized_all_targets(&clients, &order, 0, &targets), vec![6]);
        assert_eq!(restore_minimized_all_targets(&clients, &order, 0, &[]), vec![6]);
    }

    #[test]
    fn minimize_others_toggle_minimizes_and_restores_behind_active_preserving_dialogs() {
        let mut clients = HashMap::from([
            (1, mock_client(1, WinType::Dock, None, State::default())),
            (10, mock_client(10, WinType::Normal, Some(0), State::default())),
            (20, mock_client(20, WinType::Normal, Some(0), State::default())),
            (30, mock_client(30, WinType::Normal, Some(0), State::default())),
            (31, dialog_for(31, 30)),
            (40, mock_client(40, WinType::Normal, Some(1), State::default())),
        ]);
        let order = vec![1, 10, 20, 30, 31, 40];

        // Active = 30: minimizes 10 and 20, keeping dock (1), active (30), its dialog (31), and desktop 1 (40).
        let first = plan_minimize_others_toggle(&clients, &order, 0, 30, None);
        assert_eq!(first, MinimizeOthersDecision::Minimize(vec![10, 20]));
        let remembered = (30, vec![10, 20]);
        for &w in &[10, 20] {
            let c = clients.get_mut(&w).unwrap();
            c.state.hidden = true;
            c.shown = false;
        }

        // Pressing Super+Home again with active = 30 restores [10, 20] behind 30.
        let second = plan_minimize_others_toggle(&clients, &order, 0, 30, Some(&remembered));
        assert_eq!(second, MinimizeOthersDecision::Restore(vec![10, 20]));

        // Splicing [10, 20] below 30 keeps 30 (and its dialog 31) on top.
        let mut raised = vec![1, 10, 20, 30, 31];
        splice_windows_below(&mut raised, 30, &[10, 20]);
        assert_eq!(raised, vec![1, 10, 20, 30, 31]);

        let mut reordered = vec![1, 30, 31, 20, 10];
        splice_windows_below(&mut reordered, 30, &[10, 20]);
        assert_eq!(reordered, vec![1, 10, 20, 30, 31], "restored windows sit behind active in original order");

        // If a different window is active, remembered list for 30 is not restored.
        let mut alt = mock_client(50, WinType::Normal, Some(0), State::default());
        alt.shown = true;
        clients.insert(50, alt);
        // Now 30 is still visible, so Super+Home on 50 minimizes 30 (and 31) instead of restoring 30's list.
        let order2 = vec![1, 10, 20, 30, 31, 50];
        assert_eq!(
            plan_minimize_others_toggle(&clients, &order2, 0, 50, Some(&remembered)),
            MinimizeOthersDecision::Minimize(vec![30, 31])
        );
    }

    #[test]
    fn super_pause_and_super_print_resolve_companion_commands() {
        use std::ffi::OsString;
        let about = system_about_argv(Some("nfua-settings --page about"), None, None).unwrap();
        assert_eq!(
            about,
            vec![OsString::from("nfua-settings"), OsString::from("--page"), OsString::from("about")]
        );
        let shot = quick_screenshot_argv(Some("nfua-snip --quick-save"), None, None).unwrap();
        assert_eq!(shot, vec![OsString::from("nfua-snip"), OsString::from("--quick-save")]);
    }

    #[test]
    fn modern_corner_phase_gates_classic_drag_settled_and_fullscreen_suspend() {
        // Classic 0 px -> None (strict 90° square, zero overhead).
        assert_eq!(desired_corner_phase_for(UiStyle::Classic, 0, false, false), CornerPhase::None);
        // Classic explicit corner_radius -> ClassicShape.
        assert_eq!(desired_corner_phase_for(UiStyle::Classic, 16, false, false), CornerPhase::ClassicShape);
        // Modern floating settled -> silky 8-bit AA.
        assert_eq!(desired_corner_phase_for(UiStyle::Modern, 20, false, false), CornerPhase::ModernSettledAa);
        // Modern active drag / resize / glide -> fast 144 Hz zero-trail XShape.
        assert_eq!(desired_corner_phase_for(UiStyle::Modern, 20, false, true), CornerPhase::ModernDragShape);
        // Drag ends -> settles back to ModernSettledAa.
        assert_eq!(desired_corner_phase_for(UiStyle::Modern, 20, false, false), CornerPhase::ModernSettledAa);
        // Maximized / fullscreen / undecorated (r == 0) -> None.
        assert_eq!(desired_corner_phase_for(UiStyle::Modern, 0, false, false), CornerPhase::None);
        // Fullscreen game active (fullscreen_suspend == true) -> cleared immediately (0.00 ns tax).
        assert_eq!(desired_corner_phase_for(UiStyle::Modern, 20, true, false), CornerPhase::None);
        assert_eq!(desired_corner_phase_for(UiStyle::Modern, 20, true, true), CornerPhase::None);
    }

    #[test]
    fn corner_radius_scales_cleanly_across_hidpi_and_clamps_on_small_windows() {
        let conf_default = WmConfig::default();
        let look_unset = FrameLook::default();

        // Unset look + default conf: Modern = 10.0 lpx, Classic = 0.0 lpx.
        assert_eq!(Wm::resolve_corner_radius_lpx(UiStyle::Modern, &look_unset, &conf_default), 10.0);
        assert_eq!(Wm::resolve_corner_radius_lpx(UiStyle::Classic, &look_unset, &conf_default), 0.0);

        // Explicit 0.0 in wm/config.json gives razor-sharp 0.0 even in Modern mode.
        let conf_sharp = WmConfig {
            corner_radius_lpx: 0.0,
            ..Default::default()
        };
        assert_eq!(Wm::resolve_corner_radius_lpx(UiStyle::Modern, &look_unset, &conf_sharp), 0.0);

        // Explicit 12.0 & 24.0 scale proportionally across 100%, 150%, 200% HiDPI.
        for &(lpx, scale) in &[(0.0f32, 2.0f32), (12.0, 1.0), (12.0, 1.5), (12.0, 2.0), (24.0, 2.0)] {
            let conf = WmConfig {
                corner_radius_lpx: lpx,
                ..Default::default()
            };
            let eff = Wm::resolve_corner_radius_lpx(UiStyle::Modern, &look_unset, &conf);
            let m = Metrics::new(scale, 31).with_look_f(crate::frame::ButtonSide::Right, eff);
            let e = m.extents(true, false);
            let r_csd = m.corner_radius_for_f((1600, 1200), Extents::NONE, true);
            assert!((r_csd - lpx * scale).abs() < 0.01, "lpx={lpx} scale={scale}: got {r_csd}");
            // Floating SSD clamps safely to titlebar height for G² patch safety.
            let mut r_ssd = m.corner_radius_for_f((1600, 1200), e, true);
            if r_ssd > 0.0 {
                let max_patch = (1200 / 2).min(e.top);
                r_ssd = frame::clamp_g2_radius_for_patch_f(r_ssd, max_patch);
                assert!(frame::g2_corner_patch_side_f(r_ssd) <= max_patch);
            } else {
                assert_eq!(lpx, 0.0);
            }
            // Maximized / snapped windows always stay square (0.0).
            assert_eq!(m.corner_radius_for_f((1600, 1200), e, false), 0.0);
            assert_eq!(m.corner_radius_for_f((1600, 1200), m.extents(true, true), true), 0.0);
        }
    }
}
