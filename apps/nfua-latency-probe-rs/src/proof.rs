//! What both frame-skip backends share: options, the result, the fullscreen proof window, the
//! wait-for-X helper and the red warnings (§4.6).

use std::fs;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::Duration;

use nfua_common_rs::display_hz::{self, ppoll_ns, CrtcRate};
use nfua_probe_core::frames::{ProofContext, ScanoutPath};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::input_thread::mono_ns;
use crate::scene::{StatsLine, Sweep};
use crate::vblank::{Mode, VblankStats};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendChoice {
    Auto,
    Present,
    Glx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Present,
    Glx,
}

impl BackendKind {
    pub fn label(self) -> &'static str {
        match self {
            BackendKind::Present => "XPresent",
            BackendKind::Glx => "GLX",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProofConfig {
    /// Stop after this long; `None` = until Esc.
    pub seconds: Option<f64>,
    pub sweep: Sweep,
    pub step: Option<i32>,
    pub latch: bool,
    pub hide_cursor: bool,
    /// Index into the active CRTCs.
    pub monitor: usize,
    pub backend: BackendChoice,
    /// Write the 2 Hz heartbeat for `nfua-hud`.
    pub hud: bool,
    pub scale: f64,
}

impl Default for ProofConfig {
    fn default() -> Self {
        Self {
            seconds: None,
            sweep: Sweep::Tile,
            step: None,
            latch: true,
            hide_cursor: false,
            monitor: 0,
            backend: BackendChoice::Auto,
            hud: false,
            scale: 1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    Done,
    Escape,
    Closed,
    /// The server has no VBlank counter (`msc == 0`) or no Present: never a fake proof.
    NoVblank,
    /// The display changed under the proof, or the server stopped answering: incomplete.
    Aborted(Abort),
}

/// What cut a proof short (always incomplete, whatever it measured before).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Abort {
    /// A frame's completion never came.
    Timeout,
    /// The proof window changed size (a mode change, a window manager).
    Resized,
    /// The proof window was unmapped (minimized, another workspace).
    Minimized,
    /// The proof window was fully obscured.
    Occluded,
}

impl Abort {
    /// The English reason (the UI translates it).
    pub fn reason(self) -> &'static str {
        match self {
            Abort::Timeout => "the X server stopped answering",
            Abort::Resized => "the display changed size",
            Abort::Minimized => "the proof window was minimized",
            Abort::Occluded => "the proof window was hidden (occluded)",
        }
    }
}

/// A display change on the proof window `win` of `w × h` that ends the proof as incomplete.
pub fn display_change(ev: &Event, win: Window, w: u32, h: u32) -> Option<EndReason> {
    use x11rb::protocol::xproto::Visibility;
    match ev {
        Event::ConfigureNotify(c) if c.window == win && (u32::from(c.width), u32::from(c.height)) != (w, h) => Some(EndReason::Aborted(Abort::Resized)),
        Event::UnmapNotify(u) if u.window == win => Some(EndReason::Aborted(Abort::Minimized)),
        Event::VisibilityNotify(v) if v.window == win && v.state == Visibility::FULLY_OBSCURED => Some(EndReason::Aborted(Abort::Occluded)),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct ProofOutcome {
    pub backend: BackendKind,
    pub stats: VblankStats,
    pub randr_period_ns: Option<u64>,
    pub measured_period_ns: Option<u64>,
    pub crtc: CrtcRate,
    pub ended: EndReason,
    pub warnings: Vec<Warning>,
    pub wall_ns: u64,
    pub display_stack: Option<crate::display_stack::DisplayStack>,
}

impl ProofOutcome {
    /// How the proof's frames reached the screen: through a compositor (its warning, or a
    /// composited display stack), flipped straight to scan-out (including uncomposited GLX with
    /// real hardware VBlanks and no ForcePipeline/TearFree), or copied.
    pub fn scanout_path(&self, stack: Option<crate::display_stack::DisplayStack>) -> ScanoutPath {
        use crate::display_stack::DisplayStack;
        let stack = stack.or(self.display_stack);
        if self.warnings.contains(&Warning::Compositor) || matches!(stack, Some(DisplayStack::X11Composited | DisplayStack::XWayland)) {
            ScanoutPath::Composited
        } else if (self.stats.flips > 0 && self.stats.copies == 0)
            || (self.backend == BackendKind::Glx
                && self.stats.frames > self.stats.estimated
                && !self.warnings.contains(&Warning::ForcePipeline)
                && !self.warnings.contains(&Warning::TearFree))
        {
            ScanoutPath::Direct
        } else {
            ScanoutPath::Copy
        }
    }

    /// The proof ran its course: not aborted, real VBlank stamps, and at least
    /// [`crate::vblank::PROOF_MIN_NS`] of them (Esc or a close after that still counts).
    pub fn complete(&self) -> bool {
        use crate::vblank::{Verdict, PROOF_MIN_NS};
        matches!(self.ended, EndReason::Done | EndReason::Escape | EndReason::Closed)
            && self.stats.covered_ns() >= PROOF_MIN_NS
            && matches!(self.stats.verdict(PROOF_MIN_NS), Verdict::ZeroSkip | Verdict::Skips(_))
    }

    /// What the frame-skip detector's badge and JSON must know about the whole proof: whether it
    /// completed, and the lost refreshes the backend counted itself (discards, late frames).
    pub fn context(&self) -> ProofContext {
        ProofContext { running: false, complete: self.complete(), backend_skips: self.stats.skips(), gaps: 0 }
    }

    pub fn to_json(&self) -> serde_json::Value {
        let s = &self.stats;
        serde_json::json!({
            "frame_skip": s.skip.to_json(self.scanout_path(self.display_stack), self.context()),
            "backend": self.backend.label(),
            "ended": format!("{:?}", self.ended),
            "complete": self.complete(),
            "verdict": format!("{:?}", s.verdict(crate::vblank::PROOF_MIN_NS)),
            "frames": s.frames,
            "vblanks": s.first.zip(s.last_msc).map(|((m0, _), m)| m.saturating_sub(m0)),
            "missed": s.missed,
            "late": s.late,
            "discarded": s.discarded,
            "flips": s.flips,
            "copies": s.copies,
            "mode": s.last_mode.map(Mode::label),
            "drift_max_us": s.drift_max_ns as f64 / 1000.0,
            "drift_sigma_us": s.drift_sigma_ns() / 1000.0,
            "slack_p50_us": s.slack.percentile(0.5),
            "slack_p99_us": s.slack.percentile(0.99),
            "randr_hz": self.randr_period_ns.map(|p| 1e9 / p as f64),
            "measured_hz": self.measured_period_ns.map(|p| 1e9 / p as f64),
            "monitor": [self.crtc.x, self.crtc.y, self.crtc.w, self.crtc.h],
            "warnings": self.warnings.iter().map(|w| w.key()).collect::<Vec<_>>(),
            "seconds": self.wall_ns as f64 / 1e9,
            "zero_msc": s.zero_msc,
        })
    }
}

/// 7-segment code of a completion mode.
pub fn mode_code(mode: Option<Mode>) -> [u8; 4] {
    match mode {
        Some(Mode::Flip) => *b"FLIP",
        Some(Mode::Copy) => *b"COPY",
        Some(Mode::SuboptimalCopy) => *b"SUbC",
        Some(Mode::Skip) => *b"drOP",
        Some(Mode::Swap) => *b"SYnC",
        None => *b"----",
    }
}

pub fn stats_line(frame: u64, s: &VblankStats) -> StatsLine {
    StatsLine {
        frame,
        vblanks: s.first.zip(s.last_msc).map_or(0, |((m0, _), m)| m.saturating_sub(m0)),
        hz_milli: if s.period_ns > 0 { (1e12 / s.period_ns as f64).round() as u64 } else { 0 },
        mode: mode_code(s.last_mode),
        missed: s.missed,
        late: s.late,
        discarded: s.discarded,
    }
}

/// The CRTC to prove on.
pub fn pick_crtc(crtcs: &[CrtcRate], monitor: usize) -> Option<CrtcRate> {
    crtcs.get(monitor).or_else(|| crtcs.first()).copied()
}

fn atom(conn: &RustConnection, name: &str) -> u32 {
    conn.intern_atom(false, name.as_bytes()).ok().and_then(|c| c.reply().ok()).map_or(0, |r| r.atom)
}

/// The fullscreen proof window and what was changed for it. Dropping it shows the cursor again
/// (XFixes hides it for the whole client), destroys the window and frees its colormap, so every
/// early return of a backend leaves the X server as it was.
pub struct ProofWindow<'c> {
    conn: &'c RustConnection,
    pub win: Window,
    pub wm_delete_window: u32,
    cmap: Option<u32>,
    cursor_hidden: bool,
}

impl ProofWindow<'_> {
    /// Hide the pointer over the proof window (shown again on drop).
    pub fn hide_cursor(&mut self) {
        use x11rb::protocol::xfixes::ConnectionExt as _;
        let _ = self.conn.xfixes_query_version(5, 0).map(|c| c.reply());
        self.cursor_hidden = self.conn.xfixes_hide_cursor(self.win).is_ok();
    }
}

impl Drop for ProofWindow<'_> {
    fn drop(&mut self) {
        if self.cursor_hidden {
            use x11rb::protocol::xfixes::ConnectionExt as _;
            let _ = self.conn.xfixes_show_cursor(self.win);
        }
        let _ = self.conn.destroy_window(self.win);
        if let Some(c) = self.cmap {
            let _ = self.conn.free_colormap(c);
        }
        let _ = self.conn.flush();
    }
}

/// 1 ns timer slack on this thread for the proof loop; the default comes back on drop.
pub struct TightTimerSlack(());

impl TightTimerSlack {
    pub fn on() -> Self {
        display_hz::set_frame_timerslack(Some(Duration::from_nanos(1)));
        Self(())
    }
}

impl Drop for TightTimerSlack {
    fn drop(&mut self) {
        display_hz::set_frame_timerslack(None);
    }
}

/// Create the fullscreen proof window on `crtc`: no children, `_NET_WM_BYPASS_COMPOSITOR=1`,
/// `_NET_WM_STATE_FULLSCREEN`, key presses for Esc. Not mapped yet.
pub fn create_proof_window<'c>(
    conn: &'c RustConnection,
    screen: usize,
    crtc: &CrtcRate,
    visual: Option<(u32, u8)>,
) -> Result<ProofWindow<'c>, String> {
    let s = &conn.setup().roots[screen];
    let (visual_id, depth) = visual.unwrap_or((s.root_visual, s.root_depth));
    let win = conn.generate_id().map_err(|e| e.to_string())?;
    let mut aux = CreateWindowAux::new()
        .background_pixel(s.black_pixel)
        .border_pixel(0)
        .event_mask(EventMask::KEY_PRESS | EventMask::STRUCTURE_NOTIFY | EventMask::EXPOSURE | EventMask::VISIBILITY_CHANGE);
    let mut cmap = None;
    if visual_id != s.root_visual {
        let c = conn.generate_id().map_err(|e| e.to_string())?;
        conn.create_colormap(x11rb::protocol::xproto::ColormapAlloc::NONE, c, s.root, visual_id)
            .map_err(|e| e.to_string())?;
        cmap = Some(c);
        aux = aux.colormap(c);
    }
    if let Err(e) = conn.create_window(
        depth,
        win,
        s.root,
        crtc.x as i16,
        crtc.y as i16,
        crtc.w as u16,
        crtc.h as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        visual_id,
        &aux,
    ) {
        if let Some(c) = cmap {
            let _ = conn.free_colormap(c);
        }
        return Err(e.to_string());
    }
    let delete = atom(conn, "WM_DELETE_WINDOW");
    let pw = ProofWindow { conn, win, wm_delete_window: delete, cmap, cursor_hidden: false };
    let card = AtomEnum::CARDINAL;
    let _ = conn.change_property32(PropMode::REPLACE, win, atom(conn, "_NET_WM_BYPASS_COMPOSITOR"), card, &[1]);
    let state = atom(conn, "_NET_WM_STATE");
    let full = atom(conn, "_NET_WM_STATE_FULLSCREEN");
    let _ = conn.change_property32(PropMode::REPLACE, win, state, AtomEnum::ATOM, &[full]);
    // B15: Pin position & target monitor via WM_NORMAL_HINTS (USPosition | PPosition) and
    // _NET_WM_FULLSCREEN_MONITORS so dual-monitor EWMH WMs never fullscreen on the wrong screen.
    nfua_common_rs::window_geom::apply_normal_hints(conn, win, crtc.x, crtc.y, crtc.w, crtc.h, crtc.w, crtc.h, Some((crtc.w, crtc.h)));
    if let Some(mon_idx) = fullscreen_monitor_index(conn, screen, crtc) {
        let fs_mon = atom(conn, "_NET_WM_FULLSCREEN_MONITORS");
        if fs_mon != 0 {
            let _ = conn.change_property32(PropMode::REPLACE, win, fs_mon, card, &[mon_idx, mon_idx, mon_idx, mon_idx]);
        }
    }
    let _ = conn.change_property8(PropMode::REPLACE, win, AtomEnum::WM_CLASS, AtomEnum::STRING, b"nfua-latency-probe\0nfua-latency-probe\0");
    let title = format!("{} — {}", crate::strings::tr("NFUA Latency Probe"), crate::strings::tr("Frame proof"));
    nfua_common_rs::window_geom::set_window_title(conn, win, &title);
    let protocols = atom(conn, "WM_PROTOCOLS");
    let _ = conn.change_property32(PropMode::REPLACE, win, protocols, AtomEnum::ATOM, &[delete]);
    conn.flush().map_err(|e| e.to_string())?;
    Ok(pw)
}

/// Xinerama/EWMH monitor index matching `crtc` for `_NET_WM_FULLSCREEN_MONITORS`.
fn fullscreen_monitor_index(conn: &RustConnection, screen: usize, crtc: &CrtcRate) -> Option<u32> {
    use x11rb::protocol::xinerama::ConnectionExt as _;
    if let Ok(Ok(active)) = conn.xinerama_is_active().map(|c| c.reply()) {
        if active.state != 0 {
            if let Ok(Ok(screens)) = conn.xinerama_query_screens().map(|c| c.reply()) {
                if let Some(idx) = screens.screen_info.iter().position(|s| {
                    i32::from(s.x_org) == crtc.x
                        && i32::from(s.y_org) == crtc.y
                        && u32::from(s.width) == crtc.w
                        && u32::from(s.height) == crtc.h
                }) {
                    return Some(idx as u32);
                }
            }
        }
    }
    let crtcs = crtc_list(conn, screen);
    if crtcs.len() > 1 {
        crtcs.iter().position(|c| c.x == crtc.x && c.y == crtc.y && c.w == crtc.w && c.h == crtc.h).map(|i| i as u32)
    } else {
        None
    }
}

/// Whether `ev` is a `WM_DELETE_WINDOW` message targeting `win` (ignoring `_NET_WM_PING` and other
/// windows).
pub fn is_wm_delete(ev: &Event, win: Window, wm_delete_window: u32) -> bool {
    matches!(ev, Event::ClientMessage(c) if c.window == win && wm_delete_window != 0 && c.data.as_data32()[0] == wm_delete_window)
}

/// Next X event, waiting until `deadline` (monotonic ns; `None` = forever).
pub fn wait_event(conn: &RustConnection, deadline: Option<u64>) -> Result<Option<Event>, String> {
    loop {
        if let Some(ev) = conn.poll_for_event().map_err(|e| e.to_string())? {
            return Ok(Some(ev));
        }
        let now = mono_ns();
        let timeout = match deadline {
            Some(d) if d <= now => return Ok(None),
            Some(d) => Some(Duration::from_nanos(d - now)),
            None => None,
        };
        let mut fds = [libc::pollfd { fd: conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        ppoll_ns(&mut fds, timeout).map_err(|e| e.to_string())?;
        if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            return Err("X11 connection lost".into());
        }
    }
}

/// Esc (keysym 0xff1b) on the proof window.
pub fn is_escape(conn: &RustConnection, ev: &Event) -> bool {
    let Event::KeyPress(k) = ev else { return false };
    let Ok(Ok(map)) = conn.get_keyboard_mapping(k.detail, 1).map(|c| c.reply()) else {
        return false;
    };
    map.keysyms.first().is_some_and(|&s| s == 0xff1b)
}

// ---------------------------------------------------------------------------
// Warnings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Warning {
    /// A compositor owns `_NET_WM_CM_Sn`.
    Compositor,
    /// Present never flipped (copy path).
    NeverFlipped,
    /// Variable refresh is on.
    Vrr,
    /// RandR `TearFree` is not off.
    TearFree,
    /// `ForceCompositionPipeline` in the X config or log.
    ForcePipeline,
    /// The X server gives no VBlank counter.
    NoVblank,
}

impl Warning {
    pub fn key(&self) -> &'static str {
        match self {
            Warning::Compositor => "compositor",
            Warning::NeverFlipped => "copy-path",
            Warning::Vrr => "vrr",
            Warning::TearFree => "tearfree",
            Warning::ForcePipeline => "force-composition-pipeline",
            Warning::NoVblank => "no-vblank",
        }
    }
}

/// Uncommented `ForceCompositionPipeline` / `ForceFullCompositionPipeline` set to On.
pub fn text_forces_pipeline(text: &str) -> bool {
    text.lines().any(|l| {
        let code = l.split('#').next().unwrap_or("").to_ascii_lowercase();
        (code.contains("forcecompositionpipeline") || code.contains("forcefullcompositionpipeline"))
            && (code.contains("=on") || code.contains("= on"))
    })
}

/// Look through `etc/X11/xorg.conf{,.d/*.conf}` under `root`.
pub fn config_forces_pipeline(root: &Path) -> bool {
    config_files(root).iter().any(|f| fs::read_to_string(f).is_ok_and(|t| text_forces_pipeline(&t)))
}

/// Uncommented `Option "VariableRefresh" "true"` (Mesa DDX VRR switch).
pub fn text_enables_vrr(text: &str) -> bool {
    text.lines().any(|l| {
        let code = l.split('#').next().unwrap_or("").to_ascii_lowercase();
        code.contains("\"variablerefresh\"") && (code.contains("\"true\"") || code.contains("\"on\"") || code.contains("\"1\""))
    })
}

fn config_files(root: &Path) -> Vec<std::path::PathBuf> {
    let mut files = vec![root.join("etc/X11/xorg.conf")];
    if let Ok(rd) = fs::read_dir(root.join("etc/X11/xorg.conf.d")) {
        files.extend(rd.flatten().map(|e| e.path()));
    }
    files
}

/// VRR enabled in the X config under `root`.
pub fn config_enables_vrr(root: &Path) -> bool {
    config_files(root).iter().any(|f| fs::read_to_string(f).is_ok_and(|t| text_enables_vrr(&t)))
}

/// `gsync status` first line → G-SYNC on.
pub fn gsync_text_on(stdout: &str) -> Option<bool> {
    let first = stdout.lines().next()?.to_ascii_lowercase();
    let rest = &first[first.find("g-sync:")? + 7..];
    let rest = rest.trim_start();
    Some(rest.starts_with("on") || rest.starts_with("enabled"))
}

fn output_prop(conn: &RustConnection, output: u32, name: &str) -> Option<Vec<u8>> {
    let a = conn.intern_atom(true, name.as_bytes()).ok()?.reply().ok()?.atom;
    if a == 0 {
        return None;
    }
    let r = conn.randr_get_output_property(output, a, AtomEnum::ANY, 0, 64, false, false).ok()?.reply().ok()?;
    (!r.data.is_empty()).then_some(r.data)
}

/// Collect the warnings that can be read before a proof runs.
pub fn preflight_warnings(conn: &RustConnection, screen: usize, nvidia: bool) -> Vec<Warning> {
    let mut w = Vec::new();
    if nfua_common_rs::x11::compositor_running(conn, screen) {
        w.push(Warning::Compositor);
    }
    let root = conn.setup().roots[screen].root;
    let mut vrr = false;
    let mut tearfree = false;
    if let Some(res) = conn.randr_get_screen_resources_current(root).ok().and_then(|c| c.reply().ok()) {
        for &o in &res.outputs {
            if output_prop(conn, o, "vrr_capable").is_some_and(|d| d.first() == Some(&1)) {
                vrr |= config_enables_vrr(Path::new("/"));
            }
            if let Some(d) = output_prop(conn, o, "TearFree") {
                // Either an atom (`off`/`on`/`auto`) or a number.
                let v = u32::from_ne_bytes([d[0], *d.get(1).unwrap_or(&0), *d.get(2).unwrap_or(&0), *d.get(3).unwrap_or(&0)]);
                let name = conn.get_atom_name(v).ok().and_then(|c| c.reply().ok()).map(|r| String::from_utf8_lossy(&r.name).to_ascii_lowercase());
                let off = match name.as_deref() {
                    Some(n) => n == "off",
                    None => v == 0,
                };
                tearfree |= !off;
            }
        }
    }
    if nvidia {
        if let Ok(out) = std::process::Command::new("gsync").arg("status").stderr(std::process::Stdio::null()).output() {
            vrr |= gsync_text_on(&String::from_utf8_lossy(&out.stdout)).unwrap_or(false);
        }
    }
    if vrr {
        w.push(Warning::Vrr);
    }
    if tearfree {
        w.push(Warning::TearFree);
    }
    if config_forces_pipeline(Path::new("/")) {
        w.push(Warning::ForcePipeline);
    }
    w
}

/// Active CRTCs; a server without RandR CRTCs (e.g. a virtual one) gives the whole screen with
/// an unknown period (`0`), measured from real completions if there are any.
pub fn crtc_list(conn: &RustConnection, screen: usize) -> Vec<CrtcRate> {
    let s = &conn.setup().roots[screen];
    let list = display_hz::active_crtcs(conn, s.root);
    if list.is_empty() {
        return vec![CrtcRate { x: 0, y: 0, w: u32::from(s.width_in_pixels), h: u32::from(s.height_in_pixels), period_ns: 0 }];
    }
    list
}

/// The GLX server vendor names NVIDIA.
pub fn server_is_nvidia() -> bool {
    crate::glx_be::server_vendor().is_some_and(|v| v.starts_with("NVIDIA"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_and_gsync_text() {
        assert!(text_forces_pipeline("Option \"metamodes\" \"nvidia-auto-select +0+0 {ForceCompositionPipeline=On}\""));
        assert!(text_forces_pipeline("{ForceFullCompositionPipeline = On}"));
        assert!(!text_forces_pipeline("# {ForceCompositionPipeline=On}"));
        assert!(!text_forces_pipeline("{ForceCompositionPipeline=Off}"));
        assert_eq!(gsync_text_on("G-SYNC: off (AllowGSYNCCompatible=Off)\n"), Some(false));
        assert_eq!(gsync_text_on("G-SYNC: on\n"), Some(true));
        assert_eq!(gsync_text_on("nothing"), None);
        assert!(text_enables_vrr("    Option \"VariableRefresh\" \"true\""));
        assert!(!text_enables_vrr("#   Option \"VariableRefresh\" \"true\""));
        assert!(!text_enables_vrr("Option \"VariableRefresh\" \"false\""));
    }

    #[test]
    fn stats_line_and_mode_codes() {
        let mut s = VblankStats::new(6_944_444);
        s.on_complete(crate::vblank::Completion { target_msc: 10, msc: 10, ust_ns: 1, submit_ns: 0, mode: Mode::Flip });
        s.on_complete(crate::vblank::Completion { target_msc: 11, msc: 12, ust_ns: 2, submit_ns: 0, mode: Mode::Flip });
        let l = stats_line(2, &s);
        assert_eq!((l.vblanks, l.missed, l.late, l.mode), (2, 1, 1, *b"FLIP"));
        assert_eq!(l.hz_milli, 144_000);
        assert_eq!(mode_code(None), *b"----");
        assert_eq!(mode_code(Some(Mode::Skip)), *b"drOP");
        let c = CrtcRate { x: 0, y: 0, w: 10, h: 10, period_ns: 1 };
        assert_eq!(pick_crtc(&[c], 5), Some(c));
        assert_eq!(pick_crtc(&[], 0), None);
        assert_eq!(Warning::Vrr.key(), "vrr");
    }

    #[test]
    fn glx_direct_scanout_and_early_abort_completeness() {
        use crate::display_stack::DisplayStack;
        use crate::vblank::{Completion, PROOF_MIN_NS};
        let t = 6_944_444u64;
        // B02: clean uncomposited GLX run with real VBlanks classifies as Direct scanout.
        let mut s = VblankStats::new(t);
        for m in 1..=1450u64 {
            s.on_complete(Completion { target_msc: m, msc: m, ust_ns: m * t, submit_ns: m * t - 1_000_000, mode: Mode::Swap });
        }
        let mut out = ProofOutcome {
            backend: BackendKind::Glx,
            stats: s,
            randr_period_ns: Some(t),
            measured_period_ns: Some(t),
            crtc: CrtcRate { x: 0, y: 0, w: 3840, h: 2160, period_ns: t },
            ended: EndReason::Done,
            warnings: vec![],
            wall_ns: 10_100_000_000,
            display_stack: Some(DisplayStack::X11Direct),
        };
        assert_eq!(out.scanout_path(None), ScanoutPath::Direct);
        assert_eq!(out.to_json()["frame_skip"]["verdict"], "0 SKIPS · DIRECT SCANOUT");
        // ForcePipeline / TearFree / XWayland still downgrade GLX out of Direct.
        out.warnings.push(Warning::ForcePipeline);
        assert_eq!(out.scanout_path(None), ScanoutPath::Copy);
        out.warnings.clear();
        out.display_stack = Some(DisplayStack::XWayland);
        assert_eq!(out.scanout_path(None), ScanoutPath::Composited);
        assert_eq!(out.to_json()["frame_skip"]["verdict"], "0 SKIPS · COMPOSITED");

        // BUG-03: early Esc (< 10 s) with skips must have complete == false.
        let mut short = VblankStats::new(t);
        short.on_complete(Completion { target_msc: 1, msc: 1, ust_ns: t, submit_ns: t - 500_000, mode: Mode::Copy });
        short.on_complete(Completion { target_msc: 2, msc: 4, ust_ns: 4 * t, submit_ns: 2 * t, mode: Mode::Copy });
        assert!(short.covered_ns() < PROOF_MIN_NS);
        assert!(short.skips() > 0);
        let early = ProofOutcome {
            backend: BackendKind::Present,
            stats: short,
            randr_period_ns: Some(t),
            measured_period_ns: Some(t),
            crtc: CrtcRate { x: 0, y: 0, w: 1920, h: 1080, period_ns: t },
            ended: EndReason::Escape,
            warnings: vec![],
            wall_ns: 942_000_000,
            display_stack: Some(DisplayStack::X11Direct),
        };
        assert!(!early.complete(), "early Esc under 10 s with skips is NOT complete");
        assert_eq!(early.to_json()["complete"], false);
    }

    #[test]
    fn wm_delete_filter_ignores_net_wm_ping_and_other_windows() {
        use x11rb::protocol::xproto::{ClientMessageData, ClientMessageEvent};
        let mk = |window: u32, atom0: u32| {
            Event::ClientMessage(ClientMessageEvent {
                response_type: 33,
                format: 32,
                sequence: 1,
                window,
                type_: 10,
                data: ClientMessageData::from([atom0, 0, 0, 0, 0]),
            })
        };
        assert!(is_wm_delete(&mk(42, 99), 42, 99));
        assert!(!is_wm_delete(&mk(42, 77), 42, 99), "_NET_WM_PING must be ignored");
        assert!(!is_wm_delete(&mk(43, 99), 42, 99), "other window's delete must be ignored");
    }
}
