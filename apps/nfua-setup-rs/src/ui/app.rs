//! The wizard window: X11 setup, the event loop, input, and the install worker thread.

use super::keys::*;
use super::pages::{self, Action, Frame, Scroll, ScrollbarGeom, WIN_H, WIN_H_COMPACT, WIN_W};
use super::paint::{Painter, Palette};
use super::state::*;
use super::{display, WizardOptions};
use crate::runner::{self, ProgressEvent, RunOptions};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::shm_surface::{self, ShmSurface};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::window_geom;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt as _, EventMask, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const APP: &str = "nfua-setup";
const XK_SPACE: u32 = 0x0020;
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

/// Async-signal-safe termination request flag set by `SIGINT` / `SIGTERM`.
static TERM_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Serializes slow `os-prober` / `ntfsresize` / `dumpe2fs` enrichment threads so two refreshes
/// never race on `/var/lib/os-prober/mount`.
static PROBE_ENRICH_LOCK: Mutex<()> = Mutex::new(());
/// Latest requested probe generation so superseded queued threads can skip work immediately.
static LATEST_PROBE_GEN: AtomicU64 = AtomicU64::new(0);

extern "C" fn on_term_signal(_sig: libc::c_int) {
    TERM_REQUESTED.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    TERM_REQUESTED.store(false, Ordering::Relaxed);
    // SAFETY: `on_term_signal` only performs an async-signal-safe atomic store.
    unsafe {
        libc::signal(libc::SIGINT, on_term_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_term_signal as *const () as libc::sighandler_t);
    }
}

struct App {
    conn: RustConnection,
    win: Window,
    gc: u32,
    depth: u8,
    wm_delete: u32,
    surf: ShmSurface,
    text: TextEngine,
    wiz: Wizard,
    frame: Frame,
    /// Device pixels per logical pixel right now.
    s: f32,
    /// Active logical window height (`WIN_H` or `WIN_H_COMPACT` on compact workareas).
    win_h: i32,
    /// The monitor workarea the window sits inside (device pixels: taskbar already subtracted).
    mon: (i32, i32, i32, i32),
    /// Full primary monitor height (to detect whether workarea already excluded a taskbar).
    mon_full_h: i32,
    pointer: Option<(f32, f32)>,
    hover_idx: Option<usize>,
    pressed: Option<Action>,
    pressed_pos: Option<(f32, f32)>,
    dragging_slider: bool,
    dragging_scrollbar: Option<(ScrollbarGeom, i32)>,
    dragging_field: Option<Field>,
    field_last_click_at: Option<Instant>,
    field_last_click_pos: (f32, f32),
    field_last_click_target: Option<Field>,
    field_click_count: u8,
    keymap: Keymap,
    clipboard: Option<ClipboardManager>,
    worker: Option<Receiver<ProgressEvent>>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
    /// Monotonic generation tag for background enrichment; stale results are dropped.
    probe_gen: u64,
    /// Active background enrichment thread handles (joined before diskmgmt / install).
    enrich_handles: Vec<std::thread::JoinHandle<()>>,
    /// Channel for generation-tagged background enrichment (`os-prober` + unmounted `used_bytes`).
    probe_enrich_rx: Option<Receiver<(u64, crate::probe::ProbeEnrichment)>>,
    /// Debounce timer preventing accidental double-click spawns of `nfua-diskmgmt`.
    last_diskmgmt_launch: Option<Instant>,
    /// Real live ISO session (the layouts can be applied to the live X server for typing tests).
    live_iso: bool,
    demo: bool,
    quit: Option<i32>,
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(h) = self.worker_handle.take() {
            let _ = h.join();
        }
    }
}

/// Reserve logical height for WM titlebar/borders (`36 lpx` scaled: exact `1.50x` on
/// `1920x1080@150%` and `1.00x` on `1280x720@100%`) + horizontal padding (`16 lpx` scaled).
const WM_FRAME_H_LPX: f32 = 36.0;
const WM_FRAME_W_LPX: f32 = 16.0;
/// Fallback taskbar height when `_NET_WORKAREA` did not subtract it yet.
const FALLBACK_TASKBAR_LPX: f32 = 52.0;

/// Compute usable workarea rectangle `(x, y, w, h)` on primary monitor `m` from `_NET_WORKAREA`.
fn workarea_on_monitor(m: nfua_common_rs::x11::Rect, raw_wa: nfua_common_rs::x11::Rect) -> (i32, i32, i32, i32) {
    let x0 = m.x.max(raw_wa.x);
    let y0 = m.y.max(raw_wa.y);
    let x1 = (m.x + m.width).min(raw_wa.x + raw_wa.width);
    let y1 = (m.y + m.height).min(raw_wa.y + raw_wa.height);
    if x1 - x0 >= 400 && y1 - y0 >= 400 {
        (x0, y0, x1 - x0, y1 - y0)
    } else {
        (m.x, m.y, m.width, m.height)
    }
}

/// Select full airy logical height (`WIN_H`) when the monitor workarea can host it at `want`
/// scale, or fall back cleanly to `WIN_H_COMPACT` (`640 lpx`) on compact displays (`1366×768@100%`,
/// `1280×720@100%`, `1920×1080@150%`) so the window never downscales awkwardly.
pub fn choose_win_h(want: f64, wa_w: i32, wa_h: i32, full_mon_h: i32) -> i32 {
    let want_f = (want as f32).max(1.0);
    let avail_h = if wa_h < full_mon_h {
        wa_h as f32
    } else {
        (wa_h as f32 - FALLBACK_TASKBAR_LPX * want_f).max(0.0)
    };
    let need_full_h = (WIN_H as f32 + WM_FRAME_H_LPX) * want_f;
    let need_full_w = (WIN_W as f32 + WM_FRAME_W_LPX) * want_f;
    if avail_h + 0.5 >= need_full_h && (wa_w as f32) + 0.5 >= need_full_w {
        WIN_H
    } else {
        WIN_H_COMPACT
    }
}

/// The scale the window can use inside a usable workarea `wa_w × wa_h` device pixels, reserving
/// properly scaled WM titlebar + bottom border (plus fallback taskbar room when `_NET_WORKAREA`
/// equals the full monitor height) so the Next/Install footer never tucks under the taskbar at
/// `1920x1200 @ 1.75x` or `1366x768 @ 1.0x`.
pub fn fit_scale_in_workarea(want: f64, wa_w: i32, wa_h: i32, full_mon_h: i32) -> f32 {
    let avail_h = if wa_h < full_mon_h {
        wa_h as f32
    } else {
        (wa_h as f32 - FALLBACK_TASKBAR_LPX * (want as f32).max(1.0)).max(0.0)
    };
    let logical_h = choose_win_h(want, wa_w, wa_h, full_mon_h) as f32;
    let fit_w = wa_w as f32 / (WIN_W as f32 + WM_FRAME_W_LPX);
    let fit_h = avail_h / (logical_h + WM_FRAME_H_LPX);
    let fit = fit_w.min(fit_h);
    (want as f32).min(fit).max(0.5)
}

/// Convenience wrapper matching monitor-only dimensions (`fit_scale(want, mw, mh)`).
#[cfg(test)]
pub fn fit_scale(want: f64, mw: i32, mh: i32) -> f32 {
    fit_scale_in_workarea(want, mw, mh, mh)
}

/// Center `(w, h)` client area cleanly inside workarea `(wx, wy, ww, wh)` leaving room for scaled
/// WM titlebar + frame (including horizontal frame width so the `X` close button never clips and
/// negative-origin monitors are preserved).
pub fn place_window_in_workarea(wa: (i32, i32, i32, i32), full_mon_h: i32, w: u32, h: u32, s: f32) -> (i32, i32) {
    let frame_w = (WM_FRAME_W_LPX * s).round() as i32;
    let frame_h = (WM_FRAME_H_LPX * s).round() as i32;
    let taskbar_reserve = if wa.3 < full_mon_h { 0 } else { (FALLBACK_TASKBAR_LPX * s).round() as i32 };
    let usable_w = (wa.2 - frame_w).max(w as i32);
    let usable_h = (wa.3 - taskbar_reserve - frame_h).max(h as i32);
    let max_x = (wa.0 + wa.2 - w as i32 - frame_w).max(wa.0);
    let max_y = (wa.1 + wa.3 - taskbar_reserve - h as i32 - frame_h).max(wa.1);
    let x = (wa.0 + (usable_w - w as i32) / 2).clamp(wa.0, max_x);
    let y = (wa.1 + (usable_h - h as i32) / 2).clamp(wa.1, max_y);
    (x, y)
}

fn udevadm_settle() {
    let _ = std::process::Command::new("udevadm")
        .args(["settle", "--timeout=5"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Enrichment results (`generation`, data) and the worker that produces them.
type ProbeJob = (Receiver<(u64, crate::probe::ProbeEnrichment)>, std::thread::JoinHandle<()>);

/// Spawn slow read-only `os-prober` + unmounted `used_bytes` enrichment on a serialized,
/// generation-tagged background thread so the installer window appears immediately (< 50 ms)
/// even on multi-SSD systems with NTFS partitions.
fn spawn_probe_enrichment(
    gen: u64,
    disks: &[crate::probe::DiskInfo],
) -> Option<ProbeJob> {
    LATEST_PROBE_GEN.store(gen, Ordering::Release);
    let owned = disks.to_vec();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::Builder::new()
        .name(format!("nfua-setup-probe-{gen}"))
        .spawn(move || {
            let _guard = PROBE_ENRICH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LATEST_PROBE_GEN.load(Ordering::Acquire) != gen {
                return;
            }
            let enr = crate::probe::probe_enrich_slow(&owned);
            let _ = tx.send((gen, enr));
        })
        .ok()?;
    Some((rx, handle))
}

pub fn run(opts: WizardOptions) -> Result<i32, String> {
    shm_surface::configure_glibc_allocator();
    install_signal_handlers();
    let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("cannot connect to the X display: {e}"))?;
    let screen = conn.setup().roots[screen_num].clone();
    let root = screen.root;
    let detected = shm_surface::detect_scale_strict(Some(&conn), screen_num) as f64;
    let monitors = display::detect_monitors(&conn, root);
    let first_mon = monitors.first().map(|m| nfua_common_rs::x11::Rect {
        x: m.x,
        y: m.y,
        width: m.w as i32,
        height: m.h as i32,
    });
    let demo = opts.probe.is_some();
    if !demo && !opts.dry_run {
        match crate::stale_mounts::clear_before_probe() {
            Ok(gone) if !gone.is_empty() => eprintln!("nfua-setup: removed {} mount(s) left by an earlier installer run", gone.len()),
            Ok(_) => {}
            Err(e) => eprintln!("nfua-setup: {e}"),
        }
    }
    let probe = match opts.probe.clone() {
        Some(p) => p,
        None => crate::probe::probe_system_fast()?,
    };
    let mut probe_gen = 0u64;
    let mut enrich_handles = Vec::new();
    let mut probe_enrich_rx = None;
    let mut probe_enriching = false;
    if !demo && crate::probe::may_run_os_prober() {
        probe_gen = 1;
        if let Some((rx, h)) = spawn_probe_enrichment(probe_gen, &probe.disks) {
            probe_enrich_rx = Some(rx);
            enrich_handles.push(h);
            probe_enriching = true;
        }
    }
    let live_locale = nfua_common_rs::i18n::reload_active_locale();
    let mut wiz = Wizard::new(probe, opts.dry_run, monitors, detected);
    wiz.probe_enriching = probe_enriching;
    if !demo {
        wiz.set_locale(&live_locale);
    }
    let full = nfua_common_rs::x11::Rect { x: 0, y: 0, width: i32::from(screen.width_in_pixels), height: i32::from(screen.height_in_pixels) };
    let (m, _) = nfua_common_rs::x11::primary_monitor(&conn, root, first_mon.unwrap_or(full));
    let raw_wa = nfua_common_rs::x11::workarea(&conn, root, m);
    let mon = workarea_on_monitor(m, raw_wa);
    let mon_full_h = m.height;
    // an explicitly forced scale (NFUA_SCALE_FACTOR) wins for the window itself
    let forced = ["NFUA_SCALE_FACTOR", "NFUA_SCALE"].iter().any(|v| std::env::var(v).is_ok_and(|x| x.parse::<f64>().is_ok_and(|f| f > 0.0)));
    let want = if forced { detected } else { wiz.scale };
    if forced {
        wiz.scale = nearest_pill(detected);
    }
    let win_h = choose_win_h(want, mon.2, mon.3, mon_full_h);
    let s = fit_scale_in_workarea(want, mon.2, mon.3, mon_full_h);
    let (w, h) = ((WIN_W as f32 * s).round() as u32, (win_h as f32 * s).round() as u32);
    let (x, y) = place_window_in_workarea(mon, mon_full_h, w, h, s);
    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let zw = window_geom::create_zero_flicker_window(&conn, screen_num, x, y, w, h, w, h, Some((w, h)), mask)?;
    window_geom::set_window_title(&conn, zw.window, wiz.tr(nfua_common_rs::i18n::MsgKey::InstallNfua));
    window_geom::set_wm_class(&conn, zw.window, APP, APP);
    // XKB: key events then carry the active layout group, so Ukrainian types as Ukrainian
    {
        use x11rb::protocol::xkb::{self as xkbp, ConnectionExt as _};
        if conn.xkb_use_extension(1, 0).ok().and_then(|c| c.reply().ok()).is_some_and(|r| r.supported) {
            let ev = xkbp::EventType::NEW_KEYBOARD_NOTIFY | xkbp::EventType::MAP_NOTIFY;
            let _ = conn.xkb_select_events(xkbp::ID::USE_CORE_KBD.into(), xkbp::EventType::from(0u16), ev, xkbp::MapPart::KEY_SYMS, xkbp::MapPart::KEY_SYMS, &xkbp::SelectEventsAux::new());
        }
    }
    let text = TextEngine::new(None).ok_or("no fonts: the text engine could not start (FreeType / Fontconfig)")?;
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, w, h);
    let keymap = Keymap::from_connection(&conn);
    let clipboard = ClipboardManager::new(&conn).ok();
    let mut app = App {
        win: zw.window,
        gc: zw.gc,
        depth: zw.depth,
        wm_delete: zw.wm_delete_window,
        surf,
        text,
        wiz,
        frame: Frame::default(),
        s,
        win_h,
        mon,
        mon_full_h,
        pointer: None,
        hover_idx: None,
        pressed: None,
        pressed_pos: None,
        dragging_slider: false,
        dragging_scrollbar: None,
        dragging_field: None,
        field_last_click_at: None,
        field_last_click_pos: (0.0, 0.0),
        field_last_click_target: None,
        field_click_count: 0,
        keymap,
        clipboard,
        worker: None,
        worker_handle: None,
        probe_gen,
        enrich_handles,
        probe_enrich_rx,
        last_diskmgmt_launch: None,
        live_iso: !demo && std::path::Path::new(runner::STEP_COMMAND).exists(),
        demo,
        quit: None,
        conn,
    };
    app.draw();
    app.conn.map_window(app.win).map_err(|e| e.to_string())?;
    app.conn.flush().map_err(|e| e.to_string())?;
    app.present();
    let res = app.event_loop();
    app.finish_worker();
    res
}

impl App {
    fn draw(&mut self) {
        let pal = Palette::new(self.wiz.light);
        self.surf.clear(pal.bg);
        let mut p = Painter {
            surf: &mut self.surf,
            text: &mut self.text,
            s: self.s,
            pal,
            modern: self.wiz.modern,
            pointer: self.pointer,
            pressed: self.pressed_pos,
            clip_y: None,
        };
        self.frame = pages::render(&self.wiz, &mut p);
        self.hover_idx = self.hit_index();
    }

    fn present(&mut self) {
        let _ = self.surf.present(&self.conn, self.win, self.gc, self.depth);
    }

    fn redraw(&mut self) {
        self.draw();
        self.present();
    }

    fn hit_index(&self) -> Option<usize> {
        let (x, y) = self.pointer?;
        self.frame.hits.iter().rposition(|(r, _)| r.contains(x, y))
    }

    fn finish_worker(&mut self) {
        if let Some(h) = self.worker_handle.take() {
            let _ = h.join();
        }
    }

    fn start_probe_enrichment(&mut self, disks: &[crate::probe::DiskInfo]) {
        self.probe_gen = self.probe_gen.saturating_add(1);
        self.enrich_handles.retain(|h| !h.is_finished());
        if let Some((rx, h)) = spawn_probe_enrichment(self.probe_gen, disks) {
            self.probe_enrich_rx = Some(rx);
            self.enrich_handles.push(h);
            self.wiz.probe_enriching = true;
        } else {
            self.probe_enrich_rx = None;
            self.wiz.probe_enriching = false;
        }
    }

    fn join_and_drain_enrichment(&mut self, apply_matching: bool) {
        for h in self.enrich_handles.drain(..) {
            let _ = h.join();
        }
        if let Some(rx) = self.probe_enrich_rx.take() {
            while let Ok((gen, enr)) = rx.try_recv() {
                if apply_matching && gen == self.probe_gen {
                    self.wiz.apply_probe_enrichment(&enr);
                }
            }
        }
        self.wiz.probe_enriching = false;
    }

    fn rescan_after_failure(&mut self) {
        if self.demo {
            self.wiz.probe_enriching = false;
            return;
        }
        udevadm_settle();
        if let Ok(p) = crate::probe::probe_system_fast() {
            let disks = p.disks.clone();
            self.wiz.refresh_probe(p);
            if crate::probe::may_run_os_prober() {
                self.start_probe_enrichment(&disks);
            } else {
                self.wiz.probe_enriching = false;
            }
        }
    }

    fn event_loop(&mut self) -> Result<i32, String> {
        let fd = self.conn.stream().as_raw_fd();
        loop {
            if let Some(c) = self.quit {
                self.finish_worker();
                return Ok(c);
            }
            let mut dirty = false;
            while self.quit.is_none() {
                let ev = match self.conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(e) => {
                        self.finish_worker();
                        return Err(format!("X connection lost: {e}"));
                    }
                };
                dirty |= self.on_event(ev);
            }
            dirty |= self.pump_probe_enrich();
            dirty |= self.pump_worker();
            if TERM_REQUESTED.load(Ordering::Relaxed) {
                if self.wiz.install.phase == Phase::Running || self.worker.is_some() {
                    if !self.wiz.install.close_blocked_notice {
                        eprintln!("{APP}: signal received during install; waiting for clean completion");
                        self.wiz.install.close_blocked_notice = true;
                        dirty = true;
                    }
                } else {
                    self.quit = Some(if self.wiz.install.phase == Phase::Done { 0 } else { 130 });
                }
            }
            if dirty {
                self.redraw();
            }
            if self.quit.is_some() {
                continue;
            }
            let timeout = if self.worker.is_some() {
                33
            } else if self.probe_enrich_rx.is_some() {
                50
            } else {
                -1
            };
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd for the duration of the call.
            unsafe { libc::poll(&mut pfd, 1, timeout) };
        }
    }

    fn pump_probe_enrich(&mut self) -> bool {
        let Some(rx) = &self.probe_enrich_rx else { return false };
        let mut changed = false;
        let mut done = false;
        loop {
            match rx.try_recv() {
                Ok((gen, enr)) => {
                    if gen == self.probe_gen {
                        self.wiz.apply_probe_enrichment(&enr);
                        self.wiz.probe_enriching = false;
                        done = true;
                        changed = true;
                        break;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.wiz.probe_enriching = false;
                    done = true;
                    changed = true;
                    break;
                }
            }
        }
        if done {
            self.probe_enrich_rx = None;
            self.enrich_handles.retain(|h| !h.is_finished());
        }
        changed
    }

    fn pump_worker(&mut self) -> bool {
        let Some(rx) = &self.worker else { return false };
        let mut changed = false;
        let mut lost = false;
        let mut evs = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(ev) => evs.push(ev),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    lost = true;
                    break;
                }
            }
        }
        for ev in &evs {
            self.wiz.apply_event(ev);
            changed = true;
        }
        if lost {
            self.wiz.worker_lost();
            self.worker = None;
            changed = true;
        }
        if let Phase::Failed { error, .. } = &self.wiz.install.phase {
            if self.worker.is_some() || lost {
                println!("nfua-setup: FAILED: {}", error.replace('\n', " "));
            }
            self.worker = None;
        } else if self.wiz.install.phase == Phase::Done {
            self.worker = None;
        }
        if self.worker.is_none() {
            self.finish_worker();
        }
        changed
    }

    fn on_event(&mut self, ev: Event) -> bool {
        match ev {
            Event::Expose(e) if e.count == 0 => {
                self.present();
                false
            }
            Event::ConfigureNotify(e) if e.window == self.win => {
                let (w, h) = (u32::from(e.width), u32::from(e.height));
                if w != self.surf.width() || h != self.surf.height() {
                    self.surf.ensure_size(&self.conn, w, h);
                    let exp_w = (WIN_W as f32 * self.s).round() as u32;
                    let exp_h = (self.win_h as f32 * self.s).round() as u32;
                    if w != exp_w || h != exp_h {
                        self.s = (w as f32 / WIN_W as f32).min(h as f32 / self.win_h as f32).max(0.5);
                    }
                    return true;
                }
                false
            }
            Event::MotionNotify(e) => {
                let x = f32::from(e.event_x) / self.s;
                let y = f32::from(e.event_y) / self.s;
                self.pointer = Some((x, y));
                if self.dragging_slider {
                    self.update_slider_from_x(x);
                    return true;
                }
                if let Some((g, grab)) = self.dragging_scrollbar {
                    let ns = g.drag_to_scroll(y, grab);
                    self.set_scroll(g.target, ns);
                    return true;
                }
                if let Some(field) = self.dragging_field {
                    return self.drag_field_to_x(field, x);
                }
                self.hit_index() != self.hover_idx || self.pressed.is_some()
            }
            Event::LeaveNotify(_) => {
                self.pointer = None;
                true
            }
            Event::ButtonRelease(e) if e.detail == 1 => {
                let (x, y) = (f32::from(e.event_x) / self.s, f32::from(e.event_y) / self.s);
                self.pointer = Some((x, y));
                self.pressed_pos = None;
                if self.dragging_slider {
                    self.dragging_slider = false;
                    self.pressed = None;
                    return true;
                }
                if self.dragging_scrollbar.take().is_some() {
                    self.pressed = None;
                    return true;
                }
                if let Some(field) = self.dragging_field.take() {
                    self.wiz.field_mut(field).end_drag();
                    return true;
                }
                if let Some(pressed) = self.pressed.take() {
                    if self.frame.action_at(x, y) == Some(&pressed) {
                        self.act(pressed);
                    }
                    return true;
                }
                false
            }
            Event::ButtonPress(e) => {
                let (x, y) = (f32::from(e.event_x) / self.s, f32::from(e.event_y) / self.s);
                self.pointer = Some((x, y));
                let state: u16 = e.state.into();
                let caps = (state & STATE_LOCK) != 0;
                let shift = (state & STATE_SHIFT) != 0;
                self.wiz.caps_lock = caps;
                match e.detail {
                    1 => {
                        if let Some((g, grab, jumped)) = self.frame.scrollbar_press(x, y) {
                            self.pressed = None;
                            self.pressed_pos = None;
                            self.dragging_field = None;
                            self.dragging_slider = false;
                            self.dragging_scrollbar = Some((g, grab));
                            if let Some(ns) = jumped {
                                self.set_scroll(g.target, ns);
                            }
                            return true;
                        }
                        let a = self.frame.action_at(x, y).cloned();
                        match a {
                            Some(Action::Focus(field)) => {
                                self.pressed = None;
                                self.pressed_pos = None;
                                self.handle_field_press(field, x, y, shift, Instant::now());
                            }
                            Some(a @ Action::ShrinkDragStart) => {
                                self.pressed = None;
                                self.pressed_pos = None;
                                self.dragging_field = None;
                                self.act(a);
                            }
                            Some(Action::None) => {
                                self.pressed = None;
                                self.pressed_pos = None;
                                self.dragging_field = None;
                            }
                            Some(a) => {
                                self.pressed = Some(a);
                                self.pressed_pos = Some((x, y));
                                self.dragging_field = None;
                            }
                            None => {
                                self.pressed = None;
                                self.pressed_pos = None;
                                self.dragging_field = None;
                                self.wiz.focus = None;
                                self.wiz.dropdown = None;
                                self.wiz.confirm_cancel = false;
                                self.wiz.confirm_restart = false;
                            }
                        }
                        true
                    }
                    4 | 5 => self.scroll(x, y, if e.detail == 4 { -1 } else { 1 }),
                    _ => false,
                }
            }
            Event::SelectionRequest(req) => {
                if let Some(ref cb) = self.clipboard {
                    cb.handle_selection_request(&self.conn, &req);
                }
                false
            }
            Event::SelectionClear(sc) => {
                if let Some(ref mut cb) = self.clipboard {
                    cb.handle_selection_clear(&sc);
                }
                false
            }
            Event::KeyPress(e) => self.key(e.detail, e.state.into()),
            Event::MappingNotify(_) | Event::XkbMapNotify(_) | Event::XkbNewKeyboardNotify(_) => {
                self.keymap = Keymap::from_connection(&self.conn);
                false
            }
            Event::ClientMessage(e) if e.data.as_data32()[0] == self.wm_delete => {
                if self.wiz.install.phase == Phase::Running {
                    // never close in the middle of writing a disk
                    eprintln!("{APP}: the install is running: the window stays open until it ends");
                    self.wiz.install.close_blocked_notice = true;
                    return true;
                } else {
                    self.quit = Some(0);
                }
                false
            }
            _ => false,
        }
    }

    fn set_scroll(&mut self, target: Scroll, val: usize) {
        match target {
            Scroll::Lang => self.wiz.lang_scroll = val,
            Scroll::Tz => self.wiz.tz_scroll = val,
            Scroll::Disks => self.wiz.disk_scroll = val,
            Scroll::Replace => self.wiz.replace_scroll = val,
            Scroll::Dropdown => self.wiz.dd_scroll = val,
            Scroll::Review => self.wiz.review_scroll = val,
            Scroll::Log => self.wiz.install.log_scroll = val,
        }
    }

    fn scroll(&mut self, x: f32, y: f32, dir: i32) -> bool {
        let Some((target, max)) = self.frame.scroll_at(x, y) else { return false };
        let step = |cur: usize, n: usize| -> usize {
            let c = cur.min(max) as i64 + dir as i64 * n as i64;
            c.clamp(0, max as i64) as usize
        };
        match target {
            Scroll::Lang => self.wiz.lang_scroll = step(self.wiz.lang_scroll, 2),
            Scroll::Tz => self.wiz.tz_scroll = step(self.wiz.tz_scroll, 3),
            Scroll::Disks => self.wiz.disk_scroll = step(self.wiz.disk_scroll, 1),
            Scroll::Replace => self.wiz.replace_scroll = step(self.wiz.replace_scroll, 1),
            Scroll::Dropdown => self.wiz.dd_scroll = step(self.wiz.dd_scroll, 2),
            Scroll::Review => self.wiz.review_scroll = step(self.wiz.review_scroll, 1),
            Scroll::Log => {
                // log offset counts up from the newest line: wheel up = older
                let c = self.wiz.install.log_scroll.min(max) as i64 - dir as i64 * 3;
                self.wiz.install.log_scroll = c.clamp(0, max as i64) as usize;
            }
        }
        true
    }

    /// Resize the window for a new scale, centred on its monitor workarea.
    fn rescale(&mut self) {
        let win_h = choose_win_h(self.wiz.scale, self.mon.2, self.mon.3, self.mon_full_h);
        let s = fit_scale_in_workarea(self.wiz.scale, self.mon.2, self.mon.3, self.mon_full_h);
        if (s - self.s).abs() < 0.001 && win_h == self.win_h {
            return;
        }
        self.s = s;
        self.win_h = win_h;
        let (w, h) = ((WIN_W as f32 * s).round() as u32, (win_h as f32 * s).round() as u32);
        let (x, y) = place_window_in_workarea(self.mon, self.mon_full_h, w, h, s);
        window_geom::apply_normal_hints(&self.conn, self.win, x, y, w, h, w, h, Some((w, h)));
        let _ = self.conn.configure_window(self.win, &ConfigureWindowAux::new().x(x).y(y).width(w).height(h));
        self.surf.ensure_size(&self.conn, w, h);
        let _ = self.conn.flush();
        self.pointer = None;
    }

    /// Typing test on the live ISO: the chosen layouts on the live X server (no grp: option,
    /// the live session's own switcher keeps working).
    fn apply_live_layouts(&mut self) {
        if !self.live_iso {
            return;
        }
        let (l, v, _) = crate::postinstall::xkb_settings(&self.wiz.region());
        let _ = std::process::Command::new("setxkbmap").args(["-layout", &l, "-variant", &v]).status();
        self.keymap = Keymap::from_connection(&self.conn);
    }

    /// Update X11 window title and live ISO keyboard layouts after a language change.
    fn sync_locale_chrome_and_kb(&mut self) {
        let title = self.wiz.tr(nfua_common_rs::i18n::MsgKey::InstallNfua);
        window_geom::set_window_title(&self.conn, self.win, title);
        self.apply_live_layouts();
    }

    fn start_worker(&mut self, plan: crate::plan::InstallPlan) {
        // 1. Join ALL pending enrichment handles FIRST, apply any matching-generation enrichment
        //    into `self.wiz`, and drain `self.probe_enrich_rx` cleanly so `os-prober` never races
        //    with `verify_target_disk_unchanged()` / `mkfs` / `mount` and stale results never leak
        //    into a subsequent Retry.
        self.join_and_drain_enrichment(true);
        // 2. Fast lsblk-only verification (~25 ms) against the settled probe snapshot.
        let probe = self.wiz.probe.clone();
        if !self.demo && !self.wiz.dry_run {
            if let Err(e) = crate::probe::probe_system_fast()
                .and_then(|live| crate::probe::verify_target_disk_unchanged(&probe, &live, &plan.mode))
            {
                self.wiz.install.phase = Phase::Failed { stage: "Checking the plan".into(), error: e.clone() };
                println!("nfua-setup: FAILED: {}", e.replace('\n', " "));
                return;
            }
        }
        let mut opts = RunOptions { dry_run: self.wiz.dry_run, ..RunOptions::default() };
        if opts.dry_run && opts.dry_step_delay.is_zero() {
            // a dry run in the window animates like a real one
            opts.dry_step_delay = Duration::from_millis(70);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new().name("nfua-setup-install".into()).spawn(move || {
            let _ = runner::run_install_with(&plan, &probe, &opts, tx);
        });
        match spawned {
            Ok(h) => {
                self.worker = Some(rx);
                self.worker_handle = Some(h);
            }
            Err(e) => {
                self.wiz.install.phase = Phase::Failed { stage: "Preparing".into(), error: format!("could not start the install: {e}") };
                println!("nfua-setup: FAILED: could not start the install: {e}");
            }
        }
    }

    fn update_slider_from_x(&mut self, x: f32) {
        if let Some(bar) = self.frame.shrink_slider {
            let frac = ((x - bar.x as f32) / bar.w.max(1) as f32).clamp(0.0, 1.0);
            self.wiz.set_shrink_ratio(frac);
        }
    }

    fn field_char_idx_at_x(&mut self, field: Field, mx: f32) -> usize {
        let raw = self.wiz.field(field).text.clone();
        if let Some(g) = self.frame.input_geom(field) {
            pages::click_x_to_char_idx(
                &mut self.text,
                &raw,
                g.masked,
                g.vis_start,
                mx - g.text_x,
                g.font_size,
                self.s,
            )
        } else {
            raw.chars().count()
        }
    }

    fn handle_field_press(&mut self, field: Field, mx: f32, my: f32, shift: bool, now: Instant) {
        self.wiz.dropdown = None;
        self.wiz.confirm_cancel = false;
        self.wiz.confirm_restart = false;
        self.wiz.install.log_copied = false;
        self.wiz.focus = Some(field);
        if field == Field::TestTyping {
            self.apply_live_layouts();
        }

        let same_spot = self.field_last_click_target == Some(field)
            && (mx - self.field_last_click_pos.0).abs() <= 6.0
            && (my - self.field_last_click_pos.1).abs() <= 6.0;
        let rapid = self
            .field_last_click_at
            .is_some_and(|t| now.saturating_duration_since(t) <= MULTI_CLICK_WINDOW);
        let click_count = if rapid && same_spot {
            match self.field_click_count {
                1 => 2,
                2 => 3,
                _ => 1,
            }
        } else {
            1
        };
        self.field_last_click_at = Some(now);
        self.field_last_click_pos = (mx, my);
        self.field_last_click_target = Some(field);
        self.field_click_count = click_count;

        let idx = self.field_char_idx_at_x(field, mx);
        match click_count {
            2 => {
                self.wiz.field_mut(field).select_word_at(idx);
                self.dragging_field = None;
            }
            3 => {
                self.wiz.field_mut(field).select_all();
                self.dragging_field = None;
            }
            _ => {
                self.wiz.field_mut(field).start_drag(idx, shift);
                self.dragging_field = Some(field);
            }
        }
    }

    fn drag_field_to_x(&mut self, field: Field, mx: f32) -> bool {
        let idx = self.field_char_idx_at_x(field, mx);
        self.wiz.field_mut(field).drag_to(idx)
    }

    fn act(&mut self, a: Action) {
        let w = &mut self.wiz;
        if !matches!(a, Action::Focus(_) | Action::ToggleShowPassword | Action::ToggleShowLuks | Action::None) {
            w.focus = None;
        }
        if !matches!(a, Action::Cancel) {
            w.confirm_cancel = false;
        }
        if !matches!(a, Action::Restart) {
            w.confirm_restart = false;
        }
        if !matches!(a, Action::CopyLog) {
            w.install.log_copied = false;
        }
        match a {
            Action::None => {}
            Action::GoStep(i) => {
                let leaving_failed = matches!(w.install.phase, Phase::Failed { .. }) && i < STEP_INSTALL && w.can_go(i);
                w.go(i);
                if leaving_failed {
                    self.rescan_after_failure();
                }
            }
            Action::Next => {
                w.next();
            }
            Action::Back => w.back(),
            Action::SetScale(s) => {
                w.scale = s;
                self.rescale();
            }
            Action::SetLight(b) => w.light = b,
            Action::SetModern(b) => w.modern = b,
            Action::ToggleLiveDisplay => w.apply_live_display = !w.apply_live_display,
            Action::SetLocale(c) => {
                w.set_locale(c);
                self.sync_locale_chrome_and_kb();
            }
            Action::ToggleLangExtras => w.toggle_lang_extras(),
            Action::OpenDropdown(d) => {
                w.dropdown = Some(d);
                let sel = pages::dropdown_items(w, d).iter().position(|i| i.2).unwrap_or(0);
                w.dd_scroll = sel.saturating_sub(3);
            }
            Action::CloseDropdown => w.dropdown = None,
            Action::Pick(d, i) => {
                pages::pick_dropdown(w, d, i);
                if d == Dropdown::Language {
                    self.sync_locale_chrome_and_kb();
                } else if matches!(d, Dropdown::KbMain | Dropdown::KbExtra) {
                    self.apply_live_layouts();
                }
            }
            Action::Focus(f) => {
                w.dropdown = None;
                w.focus = Some(f);
                w.field_mut(f).end();
                if f == Field::TestTyping {
                    self.apply_live_layouts();
                }
            }
            Action::SetTz(z) => w.set_timezone(&z),
            Action::KbPreset(i) => {
                w.set_kb_preset(i);
                self.apply_live_layouts();
            }
            Action::SetSwitch(v) => {
                w.kb_switch = v.into();
                w.region_touched = true;
            }
            Action::SelectDisk(d) => w.select_disk(&d),
            Action::DiskPage(delta) => w.scroll_disks(delta),
            Action::SetMode(m) => w.set_mode(m),
            Action::SetFs(fs) => {
                w.root_fs = fs;
                w.confirm_erase = false;
            }
            Action::ShrinkDragStart => {
                self.dragging_slider = true;
                if let Some((x, _)) = self.pointer {
                    self.update_slider_from_x(x);
                }
            }
            Action::ShrinkPreset(p) => w.apply_shrink_preset(p),
            Action::ToggleLuks2 => w.toggle_luks2(),
            Action::ToggleShowLuks => w.show_luks_passphrase = !w.show_luks_passphrase,
            Action::SelectReplace(p) => w.select_replace(p),
            Action::ToggleFormat(s) => w.toggle_manual_format(s),
            Action::OpenDiskMgmt => {
                if self.last_diskmgmt_launch.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                    return;
                }
                self.last_diskmgmt_launch = Some(Instant::now());
                // Ensure any active os-prober / ntfsresize background pass finishes before spawning
                // the partition editor so the two never race on block devices or mount points.
                self.join_and_drain_enrichment(true);
                let argv = super::diskmgmt::command_for_this_session();
                self.wiz.disk_status = Some(if self.demo || self.wiz.dry_run {
                    println!("nfua-setup: dry run: would open the partition editor: {}", argv.join(" "));
                    "Dry run: the partition editor is not opened. Click Refresh after editing partitions.".into()
                } else {
                    match super::diskmgmt::spawn_detached(&argv) {
                        Ok(()) => "Partition editor opened. When you are done, click Refresh to see the changes.".into(),
                        Err(e) => format!("Could not open the partition editor: {e}"),
                    }
                });
            }
            Action::RefreshDisks => {
                let fresh = if self.demo { Ok(w.probe.clone()) } else { crate::probe::probe_system_fast() };
                let mut enrich_disks = None;
                w.disk_status = Some(match fresh {
                    Ok(p) => {
                        if !self.demo && crate::probe::may_run_os_prober() {
                            enrich_disks = Some(p.disks.clone());
                        }
                        w.refresh_probe(p);
                        "Disks refreshed.".into()
                    }
                    Err(e) => format!("Could not read the disks again: {e}"),
                });
                if let Some(disks) = enrich_disks {
                    self.start_probe_enrichment(&disks);
                } else {
                    self.wiz.probe_enriching = false;
                }
            }
            Action::ToggleShowPassword => w.show_password = !w.show_password,
            Action::ToggleAutologin => w.autologin = !w.autologin,
            Action::ToggleConfirm => w.confirm_erase = !w.confirm_erase,
            Action::Install => {
                if let Some(plan) = w.start_install() {
                    self.start_worker(plan);
                }
            }
            Action::ToggleLog => {
                w.install.show_log = !w.install.show_log;
                w.install.log_scroll = 0;
            }
            Action::CopyLog => {
                let text = w.install.log.join("\n");
                if let Some(ref mut cb) = self.clipboard {
                    cb.set_text(&self.conn, self.win, text);
                }
                w.install.log_copied = true;
            }
            Action::Retry => {
                if self.worker.is_some() || !matches!(w.install.phase, Phase::Failed { .. }) {
                    return;
                }
                let failed_stage_idx = w.install.stage_idx;
                let was_shrink = w.mode == DiskMode::Shrink;
                w.back_to_review();
                let mut shrink_needs_review = was_shrink && failed_stage_idx >= 1;
                if !self.demo {
                    udevadm_settle();
                    if let Ok(p) = crate::probe::probe_system_fast() {
                        let disks = p.disks.clone();
                        self.wiz.refresh_probe(p);
                        let missing_used = self
                            .wiz
                            .shrink_part
                            .as_deref()
                            .and_then(|sp| self.wiz.probe.partition(sp))
                            .is_none_or(|(_, part)| part.used_bytes.is_none());
                        if was_shrink && missing_used {
                            shrink_needs_review = true;
                        }
                        if shrink_needs_review {
                            if crate::probe::may_run_os_prober() {
                                self.start_probe_enrichment(&disks);
                            } else {
                                self.wiz.probe_enriching = false;
                            }
                        } else {
                            self.wiz.probe_enriching = false;
                        }
                    }
                }
                if shrink_needs_review {
                    self.wiz.confirm_erase = false;
                    self.wiz.step = STEP_DISK;
                    self.wiz.disk_status = Some(
                        "The previous dual-boot resize may have changed partitions. Re-check the split before trying again."
                            .into(),
                    );
                    return;
                }
                self.wiz.confirm_erase = true;
                if let Some(plan) = self.wiz.start_install() {
                    self.start_worker(plan);
                } else {
                    self.wiz.confirm_erase = false;
                }
            }
            Action::BackToReview => {
                if matches!(w.install.phase, Phase::Failed { .. }) {
                    w.back_to_review();
                    self.rescan_after_failure();
                }
            }
            Action::Restart => {
                if !w.confirm_restart {
                    w.confirm_restart = true;
                    return;
                }
                if w.dry_run {
                    println!("nfua-setup: dry run: would restart now (systemctl -i reboot)");
                } else {
                    let _ = std::process::Command::new("systemctl").args(["-i", "reboot"]).status();
                }
                self.quit = Some(0);
            }
            Action::Cancel => {
                if w.step > 0 && !w.confirm_cancel {
                    w.confirm_cancel = true;
                } else {
                    self.quit = Some(0);
                }
            }
            Action::KeepLive => self.quit = Some(0),
        }
    }

    fn key(&mut self, code: u8, state: u16) -> bool {
        let sym = self.keymap.keysym(code, state & !STATE_LOCK);
        let ctrl = state & STATE_CONTROL != 0;
        let shift = state & STATE_SHIFT != 0;
        let alt = state & STATE_MOD1 != 0;
        let w = &mut self.wiz;
        w.caps_lock = (state & STATE_LOCK) != 0;
        if sym == XK_ESCAPE {
            if w.dropdown.is_some() {
                w.dropdown = None;
            } else if w.confirm_cancel || w.confirm_restart {
                w.confirm_cancel = false;
                w.confirm_restart = false;
            } else {
                w.focus = None;
            }
            return true;
        }
        w.confirm_cancel = false;
        w.confirm_restart = false;
        if let Some(d) = w.dropdown {
            match sym {
                XK_UP | XK_DOWN => {
                    let items = pages::dropdown_items(w, d);
                    if !items.is_empty() {
                        let dir = if sym == XK_UP { -1 } else { 1 };
                        let cur = items.iter().position(|i| i.2).unwrap_or(0);
                        let next = (cur as i32 + dir).clamp(0, items.len() as i32 - 1) as usize;
                        pages::pick_dropdown(w, d, next);
                        w.dropdown = Some(d);
                        let vis = self.frame.dd_rows.max(1);
                        if next < w.dd_scroll {
                            w.dd_scroll = next;
                        } else if next >= w.dd_scroll + vis {
                            w.dd_scroll = next.saturating_sub(vis - 1);
                        }
                        if d == Dropdown::Language {
                            self.sync_locale_chrome_and_kb();
                        } else if matches!(d, Dropdown::KbMain | Dropdown::KbExtra) {
                            self.apply_live_layouts();
                        }
                    }
                    return true;
                }
                XK_RETURN | XK_KP_ENTER => {
                    w.dropdown = None;
                    return true;
                }
                _ => return false,
            }
        }
        let tz_rows = self.frame.tz_rows.max(1);
        let max_scroll_for = |target: Scroll| -> usize {
            self.frame.scrolls.iter().rev().find(|(_, s, _)| *s == target).map_or(0, |(_, _, m)| *m)
        };
        let Some(f) = w.focus else {
            return match sym {
                XK_RETURN | XK_KP_ENTER if w.step < STEP_REVIEW => w.next(),
                XK_SPACE if w.step == STEP_REVIEW => {
                    w.confirm_erase = !w.confirm_erase;
                    true
                }
                XK_TAB if w.step == STEP_WELCOME => {
                    w.focus = Some(Field::LangFilter);
                    true
                }
                XK_TAB if w.step == STEP_REGION => {
                    w.focus = Some(Field::TzFilter);
                    true
                }
                XK_TAB if w.step == STEP_DISK && w.encrypt_luks2 => {
                    w.focus = Some(Field::LuksPassphrase);
                    true
                }
                XK_TAB if w.step == STEP_ACCOUNT => {
                    w.focus = Some(Field::FullName);
                    true
                }
                XK_UP | XK_DOWN | XK_PAGE_UP | XK_PAGE_DOWN if w.step == STEP_WELCOME => {
                    let delta = match sym {
                        XK_UP => -1,
                        XK_DOWN => 1,
                        XK_PAGE_UP => -(LANG_LIST_VISIBLE_ROWS as i32),
                        _ => LANG_LIST_VISIBLE_ROWS as i32,
                    };
                    move_lang(w, delta);
                    self.sync_locale_chrome_and_kb();
                    true
                }
                XK_UP | XK_DOWN | XK_PAGE_UP | XK_PAGE_DOWN if w.step == STEP_REGION => {
                    let delta = match sym {
                        XK_UP => -1,
                        XK_DOWN => 1,
                        XK_PAGE_UP => -(tz_rows as i32),
                        _ => tz_rows as i32,
                    };
                    move_tz(w, delta, tz_rows);
                    true
                }
                XK_LEFT | XK_RIGHT if w.step == STEP_DISK && w.mode == DiskMode::Shrink => {
                    let step = if sym == XK_LEFT { -5 } else { 5 };
                    w.step_shrink(step)
                }
                XK_UP | XK_DOWN | XK_PAGE_UP | XK_PAGE_DOWN if w.step == STEP_REVIEW => {
                    let max = max_scroll_for(Scroll::Review);
                    match sym {
                        XK_UP => w.review_scroll = w.review_scroll.saturating_sub(1),
                        XK_DOWN => w.review_scroll = (w.review_scroll + 1).min(max),
                        XK_PAGE_UP => w.review_scroll = w.review_scroll.saturating_sub(4),
                        _ => w.review_scroll = (w.review_scroll + 4).min(max),
                    }
                    true
                }
                XK_UP | XK_DOWN | XK_PAGE_UP | XK_PAGE_DOWN
                    if w.step == STEP_INSTALL && (w.install.show_log || matches!(w.install.phase, Phase::Failed { .. })) =>
                {
                    let max = max_scroll_for(Scroll::Log);
                    match sym {
                        XK_UP => w.install.log_scroll = (w.install.log_scroll + 1).min(max),
                        XK_DOWN => w.install.log_scroll = w.install.log_scroll.saturating_sub(1),
                        XK_PAGE_UP => w.install.log_scroll = (w.install.log_scroll + 10).min(max),
                        _ => w.install.log_scroll = w.install.log_scroll.saturating_sub(10),
                    }
                    true
                }
                _ => false,
            };
        };
        match sym {
            XK_TAB | XK_ISO_LEFT_TAB => {
                let ring: Option<&[Field]> = if ACCOUNT_FIELDS.contains(&f) {
                    Some(&ACCOUNT_FIELDS)
                } else if DISK_LUKS_FIELDS.contains(&f) {
                    Some(&DISK_LUKS_FIELDS)
                } else if REGION_FIELDS.contains(&f) {
                    Some(&REGION_FIELDS)
                } else {
                    None
                };
                if let Some(fields) = ring {
                    if let Some(i) = fields.iter().position(|x| *x == f) {
                        let back = sym == XK_ISO_LEFT_TAB || state & STATE_SHIFT != 0;
                        let n = fields.len();
                        let next = fields[(i + if back { n - 1 } else { 1 }) % n];
                        w.focus = Some(next);
                        w.field_mut(next).end();
                        if next == Field::TestTyping {
                            self.apply_live_layouts();
                        }
                    }
                } else if matches!(f, Field::LangFilter) {
                    w.focus = None;
                }
            }
            XK_RETURN | XK_KP_ENTER => match f {
                Field::LangFilter => {
                    if w.commit_lang_filter() {
                        self.sync_locale_chrome_and_kb();
                    }
                }
                Field::TzFilter => {
                    w.commit_tz_filter();
                }
                _ if DISK_LUKS_FIELDS.contains(&f) => {
                    if w.blocker(STEP_DISK).is_none() {
                        w.next();
                    } else if f == Field::LuksPassphrase {
                        w.focus = Some(Field::LuksConfirm);
                    }
                }
                _ if ACCOUNT_FIELDS.contains(&f) => {
                    if w.blocker(STEP_ACCOUNT).is_none() {
                        w.next();
                    } else if let Some(i) = ACCOUNT_FIELDS.iter().position(|x| *x == f) {
                        let next = ACCOUNT_FIELDS[(i + 1) % ACCOUNT_FIELDS.len()];
                        w.focus = Some(next);
                    }
                }
                _ => {}
            },
            XK_BACKSPACE if ctrl => w.edit(f, TextField::backspace_word),
            XK_BACKSPACE => w.edit(f, TextField::backspace),
            XK_DELETE | XK_KP_DELETE if ctrl => w.edit(f, TextField::delete_word),
            XK_DELETE | XK_KP_DELETE => w.edit(f, TextField::delete),
            XK_LEFT | XK_KP_LEFT if ctrl => w.field_mut(f).move_word(-1, shift),
            XK_RIGHT | XK_KP_RIGHT if ctrl => w.field_mut(f).move_word(1, shift),
            XK_LEFT | XK_KP_LEFT => w.field_mut(f).move_left(shift),
            XK_RIGHT | XK_KP_RIGHT => w.field_mut(f).move_right(shift),
            XK_HOME | XK_KP_HOME => w.field_mut(f).move_home(shift),
            XK_END | XK_KP_END => w.field_mut(f).move_end(shift),
            XK_UP | XK_KP_UP | XK_DOWN | XK_KP_DOWN | XK_PAGE_UP | XK_KP_PRIOR | XK_PAGE_DOWN | XK_KP_NEXT if f == Field::LangFilter => {
                let delta = match sym {
                    XK_UP | XK_KP_UP => -1,
                    XK_DOWN | XK_KP_DOWN => 1,
                    XK_PAGE_UP | XK_KP_PRIOR => -(LANG_LIST_VISIBLE_ROWS as i32),
                    _ => LANG_LIST_VISIBLE_ROWS as i32,
                };
                move_lang(w, delta);
                self.sync_locale_chrome_and_kb();
            }
            XK_UP | XK_KP_UP | XK_DOWN | XK_KP_DOWN | XK_PAGE_UP | XK_KP_PRIOR | XK_PAGE_DOWN | XK_KP_NEXT if f == Field::TzFilter => {
                let delta = match sym {
                    XK_UP | XK_KP_UP => -1,
                    XK_DOWN | XK_KP_DOWN => 1,
                    XK_PAGE_UP | XK_KP_PRIOR => -(tz_rows as i32),
                    _ => tz_rows as i32,
                };
                move_tz(w, delta, tz_rows);
            }
            _ if ctrl => match self.keymap.latin_keysym(code) {
                0x61 | 0x41 => w.field_mut(f).select_all(),
                0x63 | 0x43 => {
                    // Secret password/LUKS fields refuse copy via copy_field_selection.
                    if let Some(text) = w.copy_field_selection(f) {
                        if let Some(ref mut cb) = self.clipboard {
                            cb.set_text(&self.conn, self.win, text);
                        }
                    }
                }
                0x78 | 0x58 => {
                    // Secret password/LUKS fields refuse cut via cut_field_selection.
                    if let Some(text) = w.cut_field_selection(f) {
                        if let Some(ref mut cb) = self.clipboard {
                            cb.set_text(&self.conn, self.win, text);
                        }
                    }
                }
                0x76 | 0x56 => {
                    let pasted = self
                        .clipboard
                        .as_mut()
                        .and_then(|cb| cb.read_text(&self.conn, self.win, false, Duration::from_millis(120)));
                    if let Some(text) = pasted {
                        self.wiz.edit(f, |t| t.paste(&text));
                    }
                }
                _ => return false,
            },
            _ if alt => return false,
            _ => match self.keymap.char_of(code, state) {
                Some(ch) => w.edit(f, |t| t.insert(ch)),
                None => return false,
            },
        }
        true
    }
}

/// Up / Down in the language list.
fn move_lang(w: &mut Wizard, d: i32) {
    let list = w.languages_filtered();
    if list.is_empty() {
        return;
    }
    let i = list
        .iter()
        .position(|m| m.code == w.locale_code)
        .map_or(0, |i| (i as i32 + d).clamp(0, list.len() as i32 - 1) as usize);
    if let Some(m) = list.get(i) {
        w.set_locale(m.code);
    }
}

/// Up / Down in the time zone list.
fn move_tz(w: &mut Wizard, d: i32, vis_rows: usize) {
    let list = w.zones_filtered();
    if list.is_empty() {
        return;
    }
    let vis = vis_rows.max(1);
    let i = list.iter().position(|z| *z == w.timezone).map_or(0, |i| (i as i32 + d).clamp(0, list.len() as i32 - 1) as usize);
    if let Some(z) = list.get(i).map(|z| z.to_string()) {
        w.set_timezone(&z);
        if i < w.tz_scroll {
            w.tz_scroll = i;
        } else if i >= w.tz_scroll + vis {
            w.tz_scroll = i.saturating_sub(vis - 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_fits_the_monitor() {
        assert_eq!(fit_scale(2.0, 3840, 2160), 2.0);
        assert_eq!(choose_win_h(2.0, 3840, 2160, 2160), WIN_H);
        assert_eq!(fit_scale(1.0, 1920, 1080), 1.0);
        assert_eq!(choose_win_h(1.0, 1920, 1080, 1080), WIN_H);
        assert_eq!(fit_scale(1.25, 1920, 1080), 1.25);
        let s = fit_scale(2.0, 1920, 1080);
        let h_1080 = choose_win_h(2.0, 1920, 1080, 1080) as f32;
        assert!(s < 1.6 && h_1080 * s <= 1080.0 - 112.0, "{s}");
        let s_1366_full = fit_scale(1.25, 1366, 768);
        let h_1366_full = choose_win_h(1.25, 1366, 768, 768) as f32;
        assert_eq!(h_1366_full as i32, WIN_H_COMPACT);
        assert!(
            (h_1366_full + WM_FRAME_H_LPX) * s_1366_full <= 768.0 - FALLBACK_TASKBAR_LPX * 1.25 + 1.0,
            "s={s_1366_full}"
        );

        // Exact scales on common HiDPI / HD workareas with WM_FRAME_H_LPX = 36.0:
        // 1920x1080 @ 150% (60px taskbar -> workarea 1020px) => compact fallback 640 lpx, exact 1.50
        assert_eq!(choose_win_h(1.5, 1920, 1020, 1080), WIN_H_COMPACT);
        assert_eq!(fit_scale_in_workarea(1.5, 1920, 1020, 1080), 1.5);
        // 1280x720 @ 100% (40px taskbar -> workarea 680px) => compact fallback 640 lpx, exact 1.00
        assert_eq!(choose_win_h(1.0, 1280, 680, 720), WIN_H_COMPACT);
        assert_eq!(fit_scale_in_workarea(1.0, 1280, 680, 720), 1.0);
        // 3840x2160 @ 200% (80px taskbar -> workarea 2080px) => full airy 708 lpx, exact 2.00
        assert_eq!(choose_win_h(2.0, 3840, 2080, 2160), WIN_H);
        assert_eq!(fit_scale_in_workarea(2.0, 3840, 2080, 2160), 2.0);

        // 640x480 fallback VGA fits without clipping the right edge / X close button (floor 0.5)
        let s_vga = fit_scale_in_workarea(1.0, 640, 440, 480);
        let h_vga_lpx = choose_win_h(1.0, 640, 440, 480) as f32;
        assert!((0.5..=0.70).contains(&s_vga), "s_vga={s_vga}");
        let w_vga = (WIN_W as f32 * s_vga).round() as u32;
        let h_vga = (h_vga_lpx * s_vga).round() as u32;
        let fw_vga = (WM_FRAME_W_LPX * s_vga).round() as i32;
        let fh_vga = (WM_FRAME_H_LPX * s_vga).round() as i32;
        let (xv, yv) = place_window_in_workarea((0, 0, 640, 440), 480, w_vga, h_vga, s_vga);
        assert!(xv >= 0 && xv + w_vga as i32 + fw_vga <= 640, "xv={xv} w={w_vga} fw={fw_vga}");
        assert!(yv >= 0 && yv + h_vga as i32 + fh_vga <= 440, "yv={yv} h={h_vga} fh={fh_vga}");

        // 1920x1200 @ 1.75x with 70px taskbar (workarea height = 1130 px, 646 lpx @ 1.75x):
        // client height + scaled WM frame fits strictly inside workarea so footer buttons stay visible.
        let s_175 = fit_scale_in_workarea(1.75, 1920, 1130, 1200);
        let h_175_lpx = choose_win_h(1.75, 1920, 1130, 1200) as f32;
        let h_175 = (h_175_lpx * s_175).round() as i32;
        let frame_175 = (WM_FRAME_H_LPX * s_175).round() as i32;
        assert!(h_175 + frame_175 <= 1130, "s={s_175} h={h_175} frame={frame_175}");
        let (px, py) = place_window_in_workarea((0, 0, 1920, 1130), 1200, (WIN_W as f32 * s_175).round() as u32, h_175 as u32, s_175);
        assert!(px >= 0 && py >= 0 && py + h_175 + frame_175 <= 1130);

        // 1366x768 @ 1.0x uses compact 640 lpx and keeps 1.00 scale while fitting cleanly inside workarea (720 px).
        let s_1366 = fit_scale_in_workarea(1.0, 1366, 720, 768);
        let h_1366 = choose_win_h(1.0, 1366, 720, 768);
        assert_eq!(h_1366, WIN_H_COMPACT);
        assert_eq!(s_1366, 1.0);
        assert!((h_1366 as f32 * s_1366).round() as i32 + WM_FRAME_H_LPX as i32 <= 720);

        // Negative-origin left monitor keeps x inside [-1920, -w - frame_w] (never clamped to 0)
        let s_neg = fit_scale_in_workarea(1.5, 1920, 1020, 1080);
        assert_eq!(s_neg, 1.5);
        let w_neg = (WIN_W as f32 * s_neg).round() as u32;
        let h_neg = (choose_win_h(1.5, 1920, 1020, 1080) as f32 * s_neg).round() as u32;
        let fw_neg = (WM_FRAME_W_LPX * s_neg).round() as i32;
        let (nx, ny) = place_window_in_workarea((-1920, 0, 1920, 1020), 1080, w_neg, h_neg, s_neg);
        assert!(nx >= -1920 && nx + w_neg as i32 + fw_neg <= 0, "nx={nx} w={w_neg} fw={fw_neg}");
        assert!(ny >= 0 && ny + h_neg as i32 + (WM_FRAME_H_LPX * s_neg).round() as i32 <= 1020);
    }
}
