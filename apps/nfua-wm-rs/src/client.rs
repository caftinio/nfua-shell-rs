//! Managed client model: window types, states, hints and how they are read from properties.

use crate::composite::Redirect;
use crate::ewmh::{Atoms, Ewmh, ALL_DESKTOPS};
use crate::geom::{Extents, Rect, SizeHints, Strut, MAX_DIM};
use crate::icon::Icon;
use crate::organize::TilePlacement;
use crate::snap::{Place, Zone};
use crate::stack::Layer;
use std::sync::Arc;
use std::time::Instant;
use x11rb::properties::{WmHints, WmHintsState, WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, Window};

/// Effective `_NET_WM_WINDOW_TYPE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinType {
    Desktop,
    Dock,
    /// Toolbars, torn-off menus.
    Toolbar,
    Utility,
    Splash,
    Dialog,
    /// Menus, tooltips, notifications, combo lists, drag icons: never framed or focused by the WM.
    Popup,
    Normal,
}

impl WinType {
    /// First known atom wins; without one a transient window is a dialog (EWMH).
    pub fn from_atoms(a: &Atoms, types: &[u32], transient: bool) -> Self {
        for &t in types {
            let known = match t {
                t if t == a._NET_WM_WINDOW_TYPE_DESKTOP => Self::Desktop,
                t if t == a._NET_WM_WINDOW_TYPE_DOCK => Self::Dock,
                t if t == a._NET_WM_WINDOW_TYPE_TOOLBAR || t == a._NET_WM_WINDOW_TYPE_MENU => Self::Toolbar,
                t if t == a._NET_WM_WINDOW_TYPE_UTILITY => Self::Utility,
                t if t == a._NET_WM_WINDOW_TYPE_SPLASH => Self::Splash,
                t if t == a._NET_WM_WINDOW_TYPE_DIALOG => Self::Dialog,
                t if [
                    a._NET_WM_WINDOW_TYPE_DROPDOWN_MENU, a._NET_WM_WINDOW_TYPE_POPUP_MENU,
                    a._NET_WM_WINDOW_TYPE_TOOLTIP, a._NET_WM_WINDOW_TYPE_NOTIFICATION,
                    a._NET_WM_WINDOW_TYPE_COMBO, a._NET_WM_WINDOW_TYPE_DND,
                ]
                .contains(&t) => Self::Popup,
                t if t == a._NET_WM_WINDOW_TYPE_NORMAL => Self::Normal,
                _ => continue,
            };
            return known;
        }
        if transient { Self::Dialog } else { Self::Normal }
    }

    /// Types that get a title bar unless the client opts out.
    pub fn framed(self) -> bool {
        matches!(self, Self::Normal | Self::Dialog | Self::Utility | Self::Toolbar)
    }

    /// Desktop and docks: on every desktop, never minimized, moved or resized by the user.
    pub fn is_shell(self) -> bool {
        matches!(self, Self::Desktop | Self::Dock)
    }

    /// Types a click may focus (docks and splash screens never take the keyboard from a window).
    pub fn takes_focus_on_click(self) -> bool {
        self.takes_focus_on_map() || matches!(self, Self::Toolbar | Self::Desktop)
    }

    /// Whether mapping or closing windows may hand the keyboard to this type.
    pub fn takes_focus_on_map(self) -> bool {
        matches!(self, Self::Normal | Self::Dialog | Self::Utility)
    }
}

/// `WM_CLASS` names of the authentication and security surfaces: the polkit password prompt, the
/// Ctrl+Alt+Del security screen and the lock screen. A window counts only when its instance or
/// class is exactly one of them *and* the X server says it belongs to an NFUA program of the
/// same user (a name alone is easy to copy).
pub const SECURE_CLASSES: &[&str] = &["nfua-polkit-agent", "nfua-cad", "nfua-lockscreen"];

/// Whether `WM_CLASS` names a security surface (see [`SECURE_CLASSES`]).
pub fn is_secure_class(instance: &str, class: &str) -> bool {
    SECURE_CLASSES.iter().any(|&n| n == instance || n == class)
}

/// `_MOTIF_WM_HINTS` reduced to what matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Motif {
    pub decorated: bool,
    pub resize: bool,
    pub minimize: bool,
    pub maximize: bool,
}

impl Default for Motif {
    fn default() -> Self {
        Self { decorated: true, resize: true, minimize: true, maximize: true }
    }
}

impl Motif {
    pub fn parse(v: &[u32]) -> Self {
        let mut m = Self::default();
        let &[flags, functions, decorations, ..] = v else {
            return m;
        };
        if flags & 1 != 0 {
            // Bit 0 (ALL) inverts: the remaining bits name what is *removed*.
            let has = |bit: u32| (functions & 1 != 0) != (functions & bit != 0);
            m.resize = has(1 << 1);
            m.minimize = has(1 << 3);
            m.maximize = has(1 << 4);
        }
        if flags & 2 != 0 {
            // ALL, border or title: anything else means the client draws its own frame.
            m.decorated = decorations & (1 | (1 << 1) | (1 << 3)) != 0;
        }
        m
    }
}

/// `_NET_WM_STATE` as booleans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct State {
    pub modal: bool,
    pub sticky: bool,
    pub max_v: bool,
    pub max_h: bool,
    pub skip_taskbar: bool,
    pub skip_pager: bool,
    /// Minimized (`_NET_WM_STATE_HIDDEN`, ICCCM IconicState).
    pub hidden: bool,
    pub fullscreen: bool,
    pub above: bool,
    pub below: bool,
    pub attention: bool,
    pub focused: bool,
}

impl State {
    pub fn maximized(&self) -> bool {
        self.max_h && self.max_v
    }

    /// The field behind a state atom.
    pub fn field(&mut self, a: &Atoms, atom: u32) -> Option<&mut bool> {
        Some(match atom {
            x if x == a._NET_WM_STATE_MODAL => &mut self.modal,
            x if x == a._NET_WM_STATE_STICKY => &mut self.sticky,
            x if x == a._NET_WM_STATE_MAXIMIZED_VERT => &mut self.max_v,
            x if x == a._NET_WM_STATE_MAXIMIZED_HORZ => &mut self.max_h,
            x if x == a._NET_WM_STATE_SKIP_TASKBAR => &mut self.skip_taskbar,
            x if x == a._NET_WM_STATE_SKIP_PAGER => &mut self.skip_pager,
            x if x == a._NET_WM_STATE_HIDDEN => &mut self.hidden,
            x if x == a._NET_WM_STATE_FULLSCREEN => &mut self.fullscreen,
            x if x == a._NET_WM_STATE_ABOVE => &mut self.above,
            x if x == a._NET_WM_STATE_BELOW => &mut self.below,
            x if x == a._NET_WM_STATE_DEMANDS_ATTENTION => &mut self.attention,
            x if x == a._NET_WM_STATE_FOCUSED => &mut self.focused,
            _ => return None,
        })
    }

    /// State of a window found already mapped at startup (after a crash or `--replace`), from what
    /// the previous window manager left on it: `net` is its `_NET_WM_STATE` (`None` = never
    /// written), `wm_iconic` whether `WM_STATE` says IconicState.
    ///
    /// Everything `_NET_WM_STATE` records (fullscreen, maximized, above, ...) is kept as it is, and
    /// it also decides "minimized" whenever it exists: a WM writes it before `WM_STATE`, so one
    /// killed between the two writes left the newer intent there. `WM_STATE` only speaks for a
    /// window whose WM never wrote `_NET_WM_STATE`.
    pub fn adopted(net: Option<Self>, wm_iconic: bool) -> Self {
        net.unwrap_or(Self { hidden: wm_iconic, ..Self::default() })
    }

    pub fn from_atoms(a: &Atoms, atoms: &[u32]) -> Self {
        let mut s = Self::default();
        for &at in atoms {
            if let Some(f) = s.field(a, at) {
                *f = true;
            }
        }
        s.focused = false; // ours to decide
        s
    }

    pub fn to_atoms(mut self, a: &Atoms) -> Vec<u32> {
        [
            a._NET_WM_STATE_MODAL, a._NET_WM_STATE_STICKY, a._NET_WM_STATE_MAXIMIZED_VERT,
            a._NET_WM_STATE_MAXIMIZED_HORZ, a._NET_WM_STATE_SKIP_TASKBAR, a._NET_WM_STATE_SKIP_PAGER,
            a._NET_WM_STATE_HIDDEN, a._NET_WM_STATE_FULLSCREEN, a._NET_WM_STATE_ABOVE,
            a._NET_WM_STATE_BELOW, a._NET_WM_STATE_DEMANDS_ATTENTION, a._NET_WM_STATE_FOCUSED,
        ]
        .into_iter()
        .filter(|&at| self.field(a, at).is_some_and(|f| *f))
        .collect()
    }
}

/// `WM_PROTOCOLS` entries the WM uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Protocols {
    pub delete: bool,
    pub take_focus: bool,
    pub ping: bool,
    /// Answers `_NET_WM_SYNC_REQUEST` during resizes.
    pub sync: bool,
}

/// Whether the client still answers `_NET_WM_PING`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Life {
    #[default]
    Fine,
    /// Asked, no answer yet.
    Asked(Instant),
    Hung,
}

/// One managed window. It always lives inside a frame window of ours; an undecorated client simply
/// has zero [`Extents`], so switching decorations or fullscreen never reparents it.
#[derive(Debug)]
pub struct Client {
    pub win: Window,
    pub frame: Window,
    /// Client PID from `_NET_WM_PID` (`0` when unset).
    pub pid: u32,
    /// Title bar strip inside the frame (exists always, mapped only when decorated).
    pub title: Window,
    /// Invisible resize ring right below the frame, a child of the root.
    pub grip: Window,
    /// Where the ring is mapped; `None` while it is not.
    pub grip_at: Option<Rect>,
    pub kind: WinType,
    pub state: State,
    pub motif: Motif,
    pub hints: SizeHints,
    pub protocols: Protocols,
    /// `WM_HINTS.input`
    pub input: bool,
    /// A trusted authentication or security surface (see [`is_secure_class`]), verified to come
    /// from an NFUA program of this user: stacked over everything and always given the keyboard.
    pub secure: bool,
    pub name: String,
    pub instance: String,
    pub class: String,
    /// `WM_WINDOW_ROLE` (GTK and Chromium name each kind of window: `browser`, `pop-up`, ...).
    pub role: String,
    pub transient_for: Option<Window>,
    /// `None` = every desktop.
    pub desktop: Option<u32>,
    pub strut: Option<Strut>,
    /// Geometry without maximize / fullscreen: frame origin with the *client* size.
    pub float: Rect,
    /// Fills this half or quarter instead of the floating geometry.
    pub snap: Option<Zone>,
    /// Arbitrary layout tile / custom split ratio (superset of `snap`).
    pub tile: Option<TilePlacement>,
    /// Current outer frame geometry.
    pub outer: Rect,
    pub extents: Extents,
    /// Border width the client came with, given back when it is released.
    pub orig_border: u16,
    /// The frame is currently mapped.
    pub shown: bool,
    /// The client window itself is mapped inside the frame (not while minimized).
    pub client_mapped: bool,
    /// UnmapNotify events still to come that the WM caused itself.
    pub ignore_unmaps: u32,
    /// Passive click-to-focus grab is installed.
    pub grabbed: bool,
    /// Client has a non-rectangular bounding or input shape mirrored onto the frame.
    pub shaped: bool,
    /// Matches `selective_composite_classes`.
    pub listed: bool,
    /// `_NET_WM_SYNC_REQUEST_COUNTER`: the basic and, when given, the extended counter.
    pub counters: Vec<u32>,
    /// `_NET_WM_BYPASS_COMPOSITOR` asks for direct drawing.
    pub bypass: bool,
    /// Client->WM `_NFUA_WINDOW_SHAPE` opt-in (`[radius_milli_px, shadow_enable, g2_enable]`).
    pub window_shape: Option<WindowShapeHint>,
    /// Client->WM `_NFUA_NO_WM_SHADOW` (`!= 0` disables WM shadow strips).
    pub no_wm_shadow: bool,
    /// Client-provided `_NFUA_CSD_RADIUS` (preserved across WM echoes).
    pub client_csd_radius: Option<u32>,
    /// Last `_NFUA_CSD_RADIUS` value echoed by the WM (`None` if never written).
    pub echoed_csd_radius: Option<u32>,
    /// Most recent `_NFUA_CSD_RADIUS` value written by the WM (to ignore our own echo).
    pub last_written_csd_radius: Option<u32>,
    /// Set while the client is drawn off-screen.
    pub redirect: Option<Redirect>,
    /// `_NET_WM_ICON` at title bar size.
    pub icon: Option<Arc<Icon>>,
    pub life: Life,
    /// What the title pixmap currently shows; `None` forces a repaint.
    pub painted: Option<crate::frame::TitleLook>,
    /// Rounded corners of the frame.
    pub rounding: Rounding,
    /// External 4-side click-through drop shadow strips `[T, B, L, R]`.
    pub shadows: Shadows,
    /// Damage watch (`ReportLevel::NON_EMPTY`) on a client that has not drawn anything since it was
    /// mapped; `NONE` once it has. Until then a window without a background shows only the stale
    /// screen it was mapped over, which the server would carry along with every move.
    pub unpainted: u32,
    /// Per-monitor scale of this window.
    pub dpi: Dpi,
}

/// Per-monitor scale state of a client.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Dpi {
    /// Scale of the home monitor: the frame is drawn at it, and so is the client when `aware`.
    pub scale: f32,
    /// Index into `Wm.monitors` (= entry of the root scale table); `None` until placed.
    pub home: Option<usize>,
    /// The client set `_NFUA_DPI_AWARE`: its size follows the scale. Others keep their size and
    /// only the frame changes.
    pub aware: bool,
    /// Client size in logical px, the source of truth across scale changes (never re-derived from
    /// rounded pixels while the size is the one it produced).
    pub logical: (f64, f64),
    /// Client size `logical` gave at `scale`; any other size means the window was resized since.
    pub logical_px: (i32, i32),
    /// Last `_NFUA_WINDOW_SCALE` written to the client.
    pub pushed: Option<nfua_common_rs::monitor_scale::WindowScaleValue>,
    /// Identity (name and place) of the table entry `pushed.monitor` pointed at then.
    pub pushed_monitor: u64,
    /// Scale changes so far (`--status`, tests).
    pub rescales: u32,
}

impl Default for Dpi {
    fn default() -> Self {
        Self::new(1.0)
    }
}

impl Dpi {
    pub fn new(scale: f32) -> Self {
        Self { scale, home: None, aware: false, logical: (0.0, 0.0), logical_px: (-1, -1), pushed: None, pushed_monitor: 0, rescales: 0 }
    }

    /// Logical size of a client that is `size` px now.
    pub fn logical_for(&self, size: (i32, i32)) -> (f64, f64) {
        if size == self.logical_px {
            return self.logical;
        }
        let s = f64::from(self.scale);
        (f64::from(size.0) / s, f64::from(size.1) / s)
    }
}

/// Corner rendering phase of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CornerPhase {
    /// Square frame (Classic 0 px, maximized, fullscreen, snapped/tiled, or client-shaped).
    #[default]
    None,
    /// Classic explicit `corner_radius > 0`: 1-bit `n = 4` squircle XShape + solid border pieces.
    ClassicShape,
    /// Modern (Soft) active drag / resize / glide: fast `n = 3.10` superellipse XShape + solid
    /// border pieces (zero backdrop capture, zero stale trails at 144 Hz).
    ModernDragShape,
    /// Modern (Soft) settled state: silky 8-bit anti-aliased `n = 3.10` superellipse corners blended
    /// against captured behind-frame backdrops + crisp 1-lpx inner border contour.
    ModernSettledAa,
}

impl CornerPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ClassicShape => "classic_shape",
            Self::ModernDragShape => "modern_drag_shape",
            Self::ModernSettledAa => "modern_settled_aa",
        }
    }
}

/// Cached `patch × patch` backdrop RGB squares for fast focus/border repaints without X11 `GetImage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaCornerCache {
    pub r: i32,
    pub r_milli: i32,
    pub patch: i32,
    pub outer: (i32, i32, i32, i32),
    pub backdrops: [Vec<crate::frame::Rgb>; 4],
    pub interiors: [crate::frame::Rgb; 4],
    /// True once bottom/client interior colours have been sampled from a mapped, painted client.
    pub interiors_sampled: bool,
}

/// Client->WM `_NFUA_WINDOW_SHAPE` (`CARDINAL[3]`) opt-in parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowShapeHint {
    pub radius_milli_px: u32,
    pub shadow_enable: bool,
    pub g2_enable: bool,
}

impl WindowShapeHint {
    pub fn from_cardinals(v: &[u32]) -> Option<Self> {
        let &r = v.first()?;
        Some(Self {
            radius_milli_px: r,
            shadow_enable: v.get(1).copied().unwrap_or(0) != 0,
            g2_enable: v.get(2).copied().unwrap_or(0) != 0,
        })
    }
}

/// Rounded-corner state of a frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Rounding {
    /// Corner pieces (children of the frame, above the title bar and the client),
    /// in [`crate::frame::Corner::ALL`] order; `NONE` until first needed.
    pub pieces: [Window; 4],
    /// Frame size and radius the bounding shape was last set for; `None` = the plain rectangle.
    pub applied: Option<(i32, i32, i32)>,
    /// Exact radius in milli-px (`(r_f * 1000.0).round()`) when `applied` is `Some`.
    pub r_milli: i32,
    /// Whether Bezier+arc `G²` (`1.528665 * R`) corner geometry is active.
    pub g2: bool,
    /// Physical border width last applied to the corner pieces.
    pub border: i32,
    /// Active corner rendering phase.
    pub phase: CornerPhase,
    /// Cached behind-frame corner backdrops for settled Modern (Soft) 8-bit AA corners.
    pub aa_cache: Option<AaCornerCache>,
}

/// Cache key describing the currently rendered & placed external shadow strips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowKey {
    pub outer: Rect,
    pub pads: (i32, i32, i32, i32),
    pub inset_t: i32,
    pub inset_b: i32,
    pub r_milli: i32,
    pub g2: bool,
    pub active: bool,
    pub scale_pct: u16,
}

/// External 4-side click-through root-child shadow strips `[Top, Bottom, Left, Right]`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Shadows {
    /// Root-child `override_redirect` `INPUT=EMPTY` strip windows (`NONE` until created).
    pub strips: [Window; 4],
    /// Whether the 4 strips are currently mapped (`4/4` vs `0/4`).
    pub shown: bool,
    /// Last rendered and configured geometry/look key.
    pub applied: Option<ShadowKey>,
}

impl Client {
    pub fn decorated(&self) -> bool {
        self.wants_frame() && !self.state.fullscreen
    }

    /// Type and hints ask for a title bar, whatever the state is right now.
    pub fn wants_frame(&self) -> bool {
        self.kind.framed() && self.motif.decorated
    }

    pub fn on_desktop(&self, d: u32) -> bool {
        self.state.sticky || self.desktop.is_none_or(|own| own == d)
    }

    /// ICCCM 4.1.7: the window wants focus either directly or through `WM_TAKE_FOCUS`.
    pub fn focusable(&self) -> bool {
        self.input || self.protocols.take_focus
    }

    pub fn can_resize(&self) -> bool {
        self.motif.resize && self.hints.resizable() && !self.kind.is_shell()
    }

    pub fn can_maximize(&self) -> bool {
        self.motif.maximize && self.can_resize() && self.kind.framed()
    }

    pub fn can_minimize(&self) -> bool {
        self.motif.minimize && self.kind.framed()
    }

    /// Neither maximized nor fullscreen nor snapped: `float` is what the user sees.
    pub fn is_normal(&self) -> bool {
        let s = &self.state;
        !s.fullscreen && !s.max_h && !s.max_v && self.snap.is_none() && self.tile.is_none()
    }

    /// True if currently snapped to a classic zone or arbitrary layout tile.
    pub fn is_snapped(&self) -> bool {
        self.snap.is_some() || self.tile.is_some()
    }

    pub fn can_snap(&self) -> bool {
        self.can_resize() && self.kind.framed() && !self.state.fullscreen
    }

    pub fn place(&self) -> Place {
        match self.snap {
            _ if self.state.maximized() => Place::Maximized,
            Some(z) => Place::Zone(z),
            None => Place::Floating,
        }
    }

    /// Windows whose geometry is worth remembering: main windows, not dialogs or helpers. Tool
    /// windows, toasts and splash screens hide from the taskbar or pager; an undecorated window
    /// that cannot be resized (a Wine popup, an updater box) is a fixed-size helper too.
    pub fn memorable(&self) -> bool {
        self.kind == WinType::Normal
            && self.transient_for.is_none()
            && !self.state.modal
            && !self.state.skip_taskbar
            && !self.state.skip_pager
            && (self.decorated() || self.can_resize())
    }

    /// Client area relative to the frame.
    pub fn inner_in_frame(&self) -> Rect {
        let (w, h) = self.extents.inner_size(self.outer.w, self.outer.h);
        Rect::new(self.extents.left, self.extents.top, w, h)
    }

    /// Client-area rectangle in root coordinates.
    pub fn inner(&self) -> Rect {
        let (w, h) = self.extents.inner_size(self.outer.w, self.outer.h);
        Rect::new(self.outer.x + self.extents.left, self.outer.y + self.extents.top, w, h)
    }

    /// Stacking layer. `borderless_fullscreen` covers undecorated normal windows sized to a whole
    /// monitor without `_NET_WM_STATE_FULLSCREEN`; `fullscreen_on_top` says whether a fullscreen
    /// window currently covers docks.
    pub fn layer(&self, borderless_fullscreen: bool, fullscreen_on_top: bool) -> Layer {
        let fs = self.state.fullscreen || borderless_fullscreen;
        match self.kind {
            _ if self.secure => Layer::Secure,
            WinType::Desktop => Layer::Desktop,
            WinType::Popup => Layer::Popup,
            _ if fs && fullscreen_on_top => Layer::Fullscreen,
            _ if self.state.below => Layer::Below,
            // Games like to ask for "above" as well; out of use they give way all the same.
            _ if fs => Layer::Normal,
            WinType::Dock => Layer::Dock,
            _ if self.state.above => Layer::Above,
            _ => Layer::Normal,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Property readers
// ---------------------------------------------------------------------------------------------

impl Ewmh {
    pub fn read_title(&self, win: Window) -> String {
        let text = |prop: u32, kind: u32| {
            self.conn
                .get_property(false, win, prop, kind, 0, 1024)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.value)
                .filter(|v| !v.is_empty())
        };
        if let Some(v) = text(self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING) {
            return clean_title(&String::from_utf8_lossy(&v));
        }
        match text(AtomEnum::WM_NAME.into(), AtomEnum::ANY.into()) {
            // Legacy STRING is Latin-1; many clients put UTF-8 there anyway.
            Some(v) => clean_title(&String::from_utf8(v).unwrap_or_else(|e| {
                e.into_bytes().iter().map(|&b| char::from(b)).collect()
            })),
            None => String::new(),
        }
    }

    /// `WM_WINDOW_ROLE`, trimmed (empty when unset).
    pub fn read_role(&self, win: Window) -> String {
        let reply = self
            .conn
            .get_property(false, win, self.atoms.WM_WINDOW_ROLE, AtomEnum::STRING, 0, 32)
            .ok()
            .and_then(|c| c.reply().ok());
        reply.map_or_else(String::new, |r| {
            String::from_utf8_lossy(&r.value).trim_matches(|c: char| c.is_control() || c.is_whitespace()).to_string()
        })
    }

    pub fn read_class(&self, win: Window) -> (String, String) {
        let cls = x11rb::properties::WmClass::get(&self.conn, win)
            .ok()
            .and_then(|c| c.reply().ok().flatten());
        cls.map_or_else(Default::default, |c| {
            let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
            (s(c.instance()), s(c.class()))
        })
    }

    pub fn read_transient(&self, win: Window) -> Option<Window> {
        self.get32(win, AtomEnum::WM_TRANSIENT_FOR.into(), AtomEnum::WINDOW, 1)
            .first()
            .copied()
            .filter(|&w| w != x11rb::NONE && w != win && w != self.root)
    }

    pub fn read_kind(&self, win: Window, transient: bool) -> WinType {
        let types = self.get32(win, self.atoms._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, 32);
        WinType::from_atoms(&self.atoms, &types, transient)
    }

    pub fn read_motif(&self, win: Window) -> Motif {
        let a = self.atoms._MOTIF_WM_HINTS;
        Motif::parse(&self.get32(win, a, a, 5))
    }

    pub fn read_protocols(&self, win: Window) -> Protocols {
        let v = self.get32(win, self.atoms.WM_PROTOCOLS, AtomEnum::ATOM, 64);
        Protocols {
            delete: v.contains(&self.atoms.WM_DELETE_WINDOW),
            take_focus: v.contains(&self.atoms.WM_TAKE_FOCUS),
            ping: v.contains(&self.atoms._NET_WM_PING),
            sync: v.contains(&self.atoms._NET_WM_SYNC_REQUEST),
        }
    }

    pub fn read_counters(&self, win: Window) -> Vec<u32> {
        self.get32(win, self.atoms._NET_WM_SYNC_REQUEST_COUNTER, AtomEnum::CARDINAL, 2)
    }

    pub fn read_bypass(&self, win: Window) -> bool {
        self.get32(win, self.atoms._NET_WM_BYPASS_COMPOSITOR, AtomEnum::CARDINAL, 1) == [1]
    }

    pub fn read_window_shape(&self, win: Window) -> Option<WindowShapeHint> {
        let v = self.get32(win, self.atoms._NFUA_WINDOW_SHAPE, AtomEnum::CARDINAL, 3);
        WindowShapeHint::from_cardinals(&v)
    }

    pub fn read_no_wm_shadow(&self, win: Window) -> bool {
        self.get32(win, self.atoms._NFUA_NO_WM_SHADOW, AtomEnum::CARDINAL, 1)
            .first()
            .is_some_and(|&v| v != 0)
    }

    pub fn read_csd_radius(&self, win: Window) -> Option<u32> {
        self.get32(win, self.atoms._NFUA_CSD_RADIUS, AtomEnum::CARDINAL, 1)
            .first()
            .copied()
    }

    pub fn read_pid(&self, win: Window) -> u32 {
        self.get32(win, self.atoms._NET_WM_PID, AtomEnum::CARDINAL, 1)
            .first()
            .copied()
            .unwrap_or(0)
    }

    /// `(accepts input, urgent, starts iconic)`
    pub fn read_wm_hints(&self, win: Window) -> (bool, bool, bool) {
        let h = WmHints::get(&self.conn, win).ok().and_then(|c| c.reply().ok().flatten());
        h.map_or((true, false, false), |h| {
            (h.input.unwrap_or(true), h.urgent, matches!(h.initial_state, Some(WmHintsState::Iconic)))
        })
    }

    pub fn read_size_hints(&self, win: Window) -> SizeHints {
        WmSizeHints::get_normal_hints(&self.conn, win)
            .ok()
            .and_then(|c| c.reply().ok().flatten())
            .map(|h| size_hints(&h))
            .unwrap_or_default()
    }

    pub fn read_strut(&self, win: Window, screen: Rect) -> Option<Strut> {
        let a = &self.atoms;
        [(a._NET_WM_STRUT_PARTIAL, 12), (a._NET_WM_STRUT, 4)].into_iter().find_map(|(prop, n)| {
            Strut::from_cardinals(&self.get32(win, prop, AtomEnum::CARDINAL, n), screen.w, screen.h)
        })
    }

    /// `_NET_WM_DESKTOP`: outer `None` = not set, inner `None` = all desktops.
    pub fn read_desktop(&self, win: Window) -> Option<Option<u32>> {
        let v = self.get32(win, self.atoms._NET_WM_DESKTOP, AtomEnum::CARDINAL, 1);
        v.first().map(|&d| (d != ALL_DESKTOPS).then_some(d))
    }

    /// `_NET_WM_USER_TIME`, following the helper window when one is set.
    pub fn read_user_time(&self, win: Window) -> Option<u32> {
        let a = &self.atoms;
        let at = |w| self.get32(w, a._NET_WM_USER_TIME, AtomEnum::CARDINAL, 1).first().copied();
        at(win).or_else(|| {
            let helper = self.get32(win, a._NET_WM_USER_TIME_WINDOW, AtomEnum::WINDOW, 1);
            helper.first().and_then(|&w| at(w))
        })
    }

    /// `_NET_WM_STATE`, `None` when the window has no such property at all (an empty list is a
    /// state too: nothing set).
    pub fn read_net_state(&self, win: Window) -> Option<Vec<u32>> {
        let r = self
            .conn
            .get_property(false, win, self.atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 64)
            .ok()
            .and_then(|c| c.reply().ok())?;
        (r.type_ != x11rb::NONE).then(|| r.value32().map(Iterator::collect).unwrap_or_default())
    }

    /// `WM_STATE` value: 0 withdrawn, 1 normal, 3 iconic.
    pub fn read_wm_state(&self, win: Window) -> Option<u32> {
        let a = self.atoms.WM_STATE;
        self.get32(win, a, a, 2).first().copied()
    }

    /// Read every initial read-only property needed by `manage()` in ONE pipelined X11 batch
    /// (collapsing ~16 sequential round trips into a single server round trip).
    pub fn read_manage_props(&self, win: Window, adopt: bool, screen: Rect) -> ManageProps {
        let c = &self.conn;
        let a = &self.atoms;
        let transient_c = c.get_property(false, win, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1).ok();
        let kind_c = c.get_property(false, win, a._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, 0, 32).ok();
        let wm_hints_c = WmHints::get(c, win).ok();
        let class_c = x11rb::properties::WmClass::get(c, win).ok();
        let role_c = c.get_property(false, win, a.WM_WINDOW_ROLE, AtomEnum::STRING, 0, 32).ok();
        let net_state_c = c.get_property(false, win, a._NET_WM_STATE, AtomEnum::ATOM, 0, 64).ok();
        let wm_state_c = adopt.then(|| c.get_property(false, win, a.WM_STATE, a.WM_STATE, 0, 2).ok()).flatten();
        let desktop_c = c.get_property(false, win, a._NET_WM_DESKTOP, AtomEnum::CARDINAL, 0, 1).ok();
        let motif_c = c.get_property(false, win, a._MOTIF_WM_HINTS, a._MOTIF_WM_HINTS, 0, 5).ok();
        let size_hints_c = WmSizeHints::get_normal_hints(c, win).ok();
        let protocols_c = c.get_property(false, win, a.WM_PROTOCOLS, AtomEnum::ATOM, 0, 64).ok();
        let net_name_c = c.get_property(false, win, a._NET_WM_NAME, a.UTF8_STRING, 0, 1024).ok();
        let wm_name_c = c.get_property(false, win, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 1024).ok();
        let counters_c = c.get_property(false, win, a._NET_WM_SYNC_REQUEST_COUNTER, AtomEnum::CARDINAL, 0, 2).ok();
        let bypass_c = c.get_property(false, win, a._NET_WM_BYPASS_COMPOSITOR, AtomEnum::CARDINAL, 0, 1).ok();
        let window_shape_c = c.get_property(false, win, a._NFUA_WINDOW_SHAPE, AtomEnum::CARDINAL, 0, 3).ok();
        let no_wm_shadow_c = c.get_property(false, win, a._NFUA_NO_WM_SHADOW, AtomEnum::CARDINAL, 0, 1).ok();
        let csd_radius_c = c.get_property(false, win, a._NFUA_CSD_RADIUS, AtomEnum::CARDINAL, 0, 1).ok();
        let pid_c = c.get_property(false, win, a._NET_WM_PID, AtomEnum::CARDINAL, 0, 1).ok();
        let strut_p_c = c.get_property(false, win, a._NET_WM_STRUT_PARTIAL, AtomEnum::CARDINAL, 0, 12).ok();
        let strut_c = c.get_property(false, win, a._NET_WM_STRUT, AtomEnum::CARDINAL, 0, 4).ok();

        let prop32 = |cookie: Option<x11rb::cookie::Cookie<'_, x11rb::rust_connection::RustConnection, x11rb::protocol::xproto::GetPropertyReply>>| -> Vec<u32> {
            cookie
                .and_then(|ck| ck.reply().ok())
                .and_then(|r| r.value32().map(Iterator::collect))
                .unwrap_or_default()
        };

        let transient_for = prop32(transient_c)
            .first()
            .copied()
            .filter(|&w| w != x11rb::NONE && w != win && w != self.root);
        let kind = WinType::from_atoms(a, &prop32(kind_c), transient_for.is_some());
        let (input, urgent, iconic) = wm_hints_c
            .and_then(|ck| ck.reply().ok().flatten())
            .map_or((true, false, false), |h| {
                (h.input.unwrap_or(true), h.urgent, matches!(h.initial_state, Some(WmHintsState::Iconic)))
            });
        let (instance, class) = class_c
            .and_then(|ck| ck.reply().ok().flatten())
            .map_or_else(Default::default, |cls| {
                let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
                (s(cls.instance()), s(cls.class()))
            });
        let role = role_c
            .and_then(|ck| ck.reply().ok())
            .map_or_else(String::new, |r| {
                String::from_utf8_lossy(&r.value)
                    .trim_matches(|ch: char| ch.is_control() || ch.is_whitespace())
                    .to_string()
            });
        let net_state = net_state_c
            .and_then(|ck| ck.reply().ok())
            .and_then(|r| (r.type_ != x11rb::NONE).then(|| r.value32().map(Iterator::collect).unwrap_or_default()));
        let wm_state = wm_state_c
            .and_then(|ck| ck.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()));
        let desktop = prop32(desktop_c)
            .first()
            .map(|&d| (d != ALL_DESKTOPS).then_some(d));
        let motif = Motif::parse(&prop32(motif_c));
        let hints = size_hints_c
            .and_then(|ck| ck.reply().ok().flatten())
            .map(|h| size_hints(&h))
            .unwrap_or_default();
        let pv = prop32(protocols_c);
        let protocols = Protocols {
            delete: pv.contains(&a.WM_DELETE_WINDOW),
            take_focus: pv.contains(&a.WM_TAKE_FOCUS),
            ping: pv.contains(&a._NET_WM_PING),
            sync: pv.contains(&a._NET_WM_SYNC_REQUEST),
        };
        let net_name = net_name_c
            .and_then(|ck| ck.reply().ok())
            .map(|r| r.value)
            .filter(|v| !v.is_empty());
        let wm_name = wm_name_c
            .and_then(|ck| ck.reply().ok())
            .map(|r| r.value)
            .filter(|v| !v.is_empty());
        let name = if let Some(v) = net_name {
            clean_title(&String::from_utf8_lossy(&v))
        } else if let Some(v) = wm_name {
            clean_title(&String::from_utf8(v).unwrap_or_else(|e| {
                e.into_bytes().iter().map(|&b| char::from(b)).collect()
            }))
        } else {
            String::new()
        };
        let counters = prop32(counters_c);
        let bypass = prop32(bypass_c) == [1];
        let window_shape = WindowShapeHint::from_cardinals(&prop32(window_shape_c));
        let no_wm_shadow = prop32(no_wm_shadow_c).first().is_some_and(|&v| v != 0);
        let csd_radius = prop32(csd_radius_c).first().copied();
        let pid = prop32(pid_c).first().copied().unwrap_or(0);
        let sp = prop32(strut_p_c);
        let s4 = prop32(strut_c);
        let strut = Strut::from_cardinals(&sp, screen.w, screen.h)
            .or_else(|| Strut::from_cardinals(&s4, screen.w, screen.h));

        ManageProps {
            transient_for,
            kind,
            input,
            urgent,
            iconic,
            instance,
            class,
            role,
            net_state,
            wm_state,
            desktop,
            motif,
            hints,
            protocols,
            name,
            counters,
            bypass,
            window_shape,
            no_wm_shadow,
            csd_radius,
            pid,
            strut,
        }
    }
}

/// Pipelined initial properties of a client window fetched in one round trip by [`Ewmh::read_manage_props`].
pub struct ManageProps {
    pub transient_for: Option<Window>,
    pub kind: WinType,
    pub input: bool,
    pub urgent: bool,
    pub iconic: bool,
    pub instance: String,
    pub class: String,
    pub role: String,
    pub net_state: Option<Vec<u32>>,
    pub wm_state: Option<u32>,
    pub desktop: Option<Option<u32>>,
    pub motif: Motif,
    pub hints: SizeHints,
    pub protocols: Protocols,
    pub name: String,
    pub counters: Vec<u32>,
    pub bypass: bool,
    pub window_shape: Option<WindowShapeHint>,
    pub no_wm_shadow: bool,
    pub csd_radius: Option<u32>,
    pub pid: u32,
    pub strut: Option<Strut>,
}

/// Single-line title without control characters.
fn clean_title(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

fn size_hints(h: &WmSizeHints) -> SizeHints {
    let d = SizeHints::default();
    // ICCCM: base and min stand in for each other when only one is given.
    let min = h.min_size.or(h.base_size).unwrap_or(d.min);
    let ratio = |n: i32, dn: i32| (n > 0 && dn > 0).then(|| f64::from(n) / f64::from(dn));
    SizeHints {
        min: (min.0.clamp(1, MAX_DIM), min.1.clamp(1, MAX_DIM)),
        max: h.max_size.map_or(d.max, |(w, h)| {
            let lim = |v: i32, lo: i32| if v <= 0 { MAX_DIM } else { v.clamp(lo.clamp(1, MAX_DIM), MAX_DIM) };
            (lim(w, min.0), lim(h, min.1))
        }),
        base: h.base_size.or(h.min_size).map_or(d.base, |(w, h)| (w.max(0), h.max(0))),
        inc: h.size_increment.map_or(d.inc, |(w, h)| (w.max(1), h.max(1))),
        aspect: h.aspect.and_then(|(lo, hi)| {
            let (lo, hi) = (ratio(lo.numerator, lo.denominator)?, ratio(hi.numerator, hi.denominator)?);
            (lo <= hi).then_some((lo, hi))
        }),
        gravity: h.win_gravity.unwrap_or(d.gravity),
        positioned: h.position.is_some(),
        user_position: matches!(h.position, Some((WmSizeHintsSpecification::UserSpecified, ..))),
        user_size: matches!(h.size, Some((WmSizeHintsSpecification::UserSpecified, ..))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::properties::AspectRatio;

    #[test]
    fn motif_hints_decide_decorations_and_functions() {
        assert_eq!(Motif::parse(&[]), Motif::default());
        assert!(!Motif::parse(&[2, 0, 0, 0, 0]).decorated, "borderless request");
        assert!(Motif::parse(&[2, 0, 1, 0, 0]).decorated);
        assert!(Motif::parse(&[0, 0, 0, 0, 0]).decorated, "decorations field not flagged");
        // Explicit function list: only resize and move.
        let m = Motif::parse(&[1, (1 << 1) | (1 << 2), 0, 0, 0]);
        assert!(m.resize && !m.minimize && !m.maximize && m.decorated);
        // ALL minus maximize.
        let m = Motif::parse(&[1, 1 | (1 << 4), 0, 0, 0]);
        assert!(m.resize && m.minimize && !m.maximize);
    }

    #[test]
    fn size_hints_survive_hostile_values() {
        let mut h = WmSizeHints::new();
        h.min_size = Some((-5, 0));
        h.max_size = Some((0, -1));
        h.size_increment = Some((0, 0));
        h.aspect = Some((AspectRatio::new(0, 0), AspectRatio::new(1, 0)));
        let s = size_hints(&h);
        assert_eq!((s.min, s.max, s.inc, s.aspect), ((1, 1), (MAX_DIM, MAX_DIM), (1, 1), None));
        assert_eq!(s.constrain(100, 100, true), (100, 100));
        h.min_size = Some((500, 400));
        h.max_size = Some((100, 100));
        assert_eq!(size_hints(&h).max, (500, 400), "max below min is raised to min");
        h.position = Some((WmSizeHintsSpecification::UserSpecified, 1, 1));
        let s = size_hints(&h);
        assert!(s.positioned && s.user_position && !s.user_size);
        h.position = Some((WmSizeHintsSpecification::ProgramSpecified, 1, 1));
        assert!(size_hints(&h).positioned && !size_hints(&h).user_position);
    }

    #[test]
    fn adoption_keeps_every_recorded_state_and_trusts_the_newer_write() {
        let fs = State { fullscreen: true, above: true, ..State::default() };
        let max = State { max_h: true, max_v: true, sticky: true, ..State::default() };
        let min = State { hidden: true, max_h: true, max_v: true, ..State::default() };
        for s in [fs, max, min, State::default()] {
            for iconic in [false, true] {
                let got = State::adopted(Some(s), iconic);
                assert_eq!(got, s, "{s:?} iconic {iconic}: nothing recorded is lost or added");
            }
        }
        // Killed after `_NET_WM_STATE` (restored) but before `WM_STATE`: shown, as asked last.
        assert!(!State::adopted(Some(State::default()), true).hidden);
        // Killed after `_NET_WM_STATE` (minimized) but before `WM_STATE`: minimized.
        assert!(State::adopted(Some(State { hidden: true, ..State::default() }), false).hidden);
        // No `_NET_WM_STATE` ever written: `WM_STATE` decides, nothing else is invented.
        assert_eq!(State::adopted(None, true), State { hidden: true, ..State::default() });
        assert_eq!(State::adopted(None, false), State::default());
    }

    #[test]
    fn only_the_exact_security_class_names_count() {
        assert!(is_secure_class("nfua-polkit-agent", "nfua-polkit-agent"));
        assert!(is_secure_class("nfua-cad", ""));
        assert!(is_secure_class("", "nfua-lockscreen"));
        for (i, c) in [("nfua-polkit-agent-x", "x"), ("NFUA-POLKIT-AGENT", "Nfua-polkit-agent"), ("polkit", "Polkit"), ("", "")] {
            assert!(!is_secure_class(i, c), "{i} {c}");
        }
    }

    #[test]
    fn titles_are_single_line() {
        assert_eq!(clean_title(" a\nb\tc\u{0} "), "a b c");
        assert_eq!(clean_title("Привіт їжак"), "Привіт їжак");
    }
}
