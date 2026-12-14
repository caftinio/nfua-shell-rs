//! Single-threaded, zero-idle-wakeup X11 OSD daemon (`x11rb` + `tiny-skia` + `poll(2)`).
//!
//! Features:
//! - Live `inotify` watching `theme.json`, `fonts.json`, `icons.json`, and taskbar `geometry.json`
//! - Live `pactl subscribe` stream ONLY while mapped in volume mode (RAII-reaped on hide & Drop)
//! - 40 ms post-show volume re-read and 300/450 ms media re-read timers
//! - Zero background threads, zero child subprocesses, zero wakeups while hidden

use crate::audio;
use crate::bar;
use crate::media::{self, MediaPlayer};
use crate::render::{
    self, HitTarget, OsdKind, RenderReport, RenderState, TextContent, TextRenderer, MARGIN_X,
    MARGIN_Y,
};
use crate::wire::{self, OsdSettings};
use nfua_common_rs::assets;
use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::theme::{self, ThemeCache, ThemeTarget};
use nfua_common_rs::x11::{self, Rect};
use serde_json::{json, Map, Value};
use std::env;
use std::io::Read;
use std::os::unix::io::{AsRawFd, RawFd};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask,
    ImageFormat, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;
use x11rb::COPY_DEPTH_FROM_PARENT;

const FADE_MS: u64 = 300;
const FADE_STEP_MS: u64 = 16;
const KEY_COALESCE_MS: u64 = 25;
const VOLUME_REREAD_MS: u64 = 40;
const MEDIA_KEY_REREAD_MS: u64 = 450;
const MEDIA_BTN_REREAD_MS: u64 = 300;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    // SAFETY: Standard POSIX signal handler writing only to an `AtomicBool`.
    unsafe {
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, handle_signal as *const () as libc::sighandler_t);
    }
}

/// Manages a `pactl subscribe` child process ONLY while the OSD is visible in volume mode.
/// Guarantees clean kill + reap on `stop()` and `Drop` (zero leaked subprocesses/zombies).
struct VolumeWatcher {
    child: Option<Child>,
    stdout: Option<ChildStdout>,
    buf: Vec<u8>,
}

impl VolumeWatcher {
    fn new() -> Self {
        Self {
            child: None,
            stdout: None,
            buf: Vec::new(),
        }
    }

    fn is_running(&self) -> bool {
        self.child.is_some()
    }

    fn fd(&self) -> Option<RawFd> {
        self.stdout.as_ref().map(|s| s.as_raw_fd())
    }

    fn start(&mut self) {
        if self.child.is_some() {
            return;
        }
        let exe = env::var("NFUA_OSD_PACTL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "pactl".into());
        let Ok(mut child) = Command::new(exe)
            .arg("subscribe")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        if let Some(out) = child.stdout.take() {
            let fd = out.as_raw_fd();
            // SAFETY: Valid pipe fd; enable O_NONBLOCK for poll(2) draining.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
            self.stdout = Some(out);
            self.child = Some(child);
            self.buf.clear();
        } else {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn stop(&mut self) {
        self.stdout = None;
        self.buf.clear();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Drain readable output and return `true` if a sink/server event was seen.
    fn drain_sink_event(&mut self) -> bool {
        let Some(ref mut out) = self.stdout else {
            return false;
        };
        let mut chunk = [0u8; 4096];
        let mut eof = false;
        loop {
            match out.read(&mut chunk) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    if self.buf.len() > 65536 {
                        let keep = self.buf.len() - 4096;
                        self.buf.drain(..keep);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    eof = true;
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&self.buf);
        let hit = text.contains("on sink #") || text.contains("on server");
        if let Some(last_nl) = self.buf.iter().rposition(|&b| b == b'\n') {
            self.buf.drain(..=last_nl);
        } else if hit {
            self.buf.clear();
        }
        if eof {
            self.stop();
        }
        hit
    }
}

impl Drop for VolumeWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

struct OsdDaemon {
    conn: RustConnection,
    screen_num: usize,
    root: Window,
    depth: u8,
    base_scale: f64,
    window: Window,
    gc: u32,
    atom_opacity: Atom,
    keys: KeyTable,
    settings: OsdSettings,
    theme_cache: ThemeCache,
    text_renderer: TextRenderer,
    render_state: RenderState,
    render_report: RenderReport,
    bgrx_scratch: Vec<u8>,
    visible: bool,
    geometry: Rect,
    inside: bool,
    shows: u64,
    media_key: bool,
    taskbar_edge: Option<String>,
    screen_name: Option<String>,
    backdrop_rgba: Option<Vec<u8>>,
    backdrop_px: Option<String>,
    fade_how: String,
    hide_at: Option<Instant>,
    fade_start: Option<Instant>,
    volume_reread_at: Option<Instant>,
    media_reread_at: Option<Instant>,
    pending_keys: Vec<String>,
    key_flush_at: Option<Instant>,
    vol_watcher: VolumeWatcher,
    file_watcher: Option<FileWatcher>,
    quit: bool,
}

impl OsdDaemon {
    fn new() -> Result<Self, String> {
        let (conn, screen_num) = RustConnection::connect(None)
            .map_err(|e| format!("cannot connect to X11 display: {e}"))?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let depth = screen.root_depth;
        let root_visual = screen.root_visual;

        let scale = {
            let s = x11::app_scale(wire::APP);
            let strict = f64::from(nfua_common_rs::shm_surface::detect_scale_strict(Some(&conn), screen_num));
            if (s - 1.0).abs() < 0.01 && (strict - 1.0).abs() > 0.01 {
                strict.clamp(1.0, 4.0)
            } else {
                s
            }
        };
        let settings = OsdSettings::load();
        let _ = i18n::reload_active_locale();
        let theme_cache = ThemeCache::new();
        let text_renderer = TextRenderer::new();

        let render_state = RenderState {
            kind: OsdKind::Volume,
            level: 0,
            muted: false,
            player: None,
            text: None,
            hover: HitTarget::None,
            pressed: HitTarget::None,
            dragging: false,
            scale,
            alpha: 1.0,
        };
        let (init_w, init_h) = render_state.panel_size();

        let window = conn
            .generate_id()
            .map_err(|e| format!("x11 generate_id failed: {e}"))?;
        let gc = conn
            .generate_id()
            .map_err(|e| format!("x11 generate_id failed: {e}"))?;

        let event_mask = EventMask::EXPOSURE
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW
            | EventMask::POINTER_MOTION
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE;

        let win_aux = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0x1f1f1f)
            .border_pixel(0x3d3d3d)
            .event_mask(event_mask);

        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            init_w.max(1) as u16,
            init_h.max(1) as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            root_visual,
            &win_aux,
        )
        .map_err(|e| format!("x11 create_window failed: {e}"))?;

        conn.create_gc(gc, window, &CreateGCAux::new())
            .map_err(|e| format!("x11 create_gc failed: {e}"))?;

        let _ = conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"nfua-osd\0nfua-osd\0",
        );

        let intern = |name: &[u8]| -> Atom {
            conn.intern_atom(false, name)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.atom)
                .unwrap_or(x11rb::NONE)
        };
        let atom_wm_type = intern(b"_NET_WM_WINDOW_TYPE");
        let atom_notif = intern(b"_NET_WM_WINDOW_TYPE_NOTIFICATION");
        let atom_wm_state = intern(b"_NET_WM_STATE");
        let atom_above = intern(b"_NET_WM_STATE_ABOVE");
        let atom_skip_tb = intern(b"_NET_WM_STATE_SKIP_TASKBAR");
        let atom_skip_pg = intern(b"_NET_WM_STATE_SKIP_PAGER");
        let atom_opacity = intern(b"_NET_WM_WINDOW_OPACITY");
        let atom_utf8 = intern(b"UTF8_STRING");
        let atom_net_name = intern(b"_NET_WM_NAME");

        if atom_wm_type != x11rb::NONE && atom_notif != x11rb::NONE {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                window,
                atom_wm_type,
                AtomEnum::ATOM,
                &[atom_notif],
            );
        }
        if atom_wm_state != x11rb::NONE {
            let states: Vec<u32> = [atom_above, atom_skip_tb, atom_skip_pg]
                .into_iter()
                .filter(|&a| a != x11rb::NONE)
                .collect();
            if !states.is_empty() {
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    window,
                    atom_wm_state,
                    AtomEnum::ATOM,
                    &states,
                );
            }
        }
        let _ = conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            wire::APP.as_bytes(),
        );
        if atom_net_name != x11rb::NONE && atom_utf8 != x11rb::NONE {
            let _ = conn.change_property8(
                PropMode::REPLACE,
                window,
                atom_net_name,
                atom_utf8,
                wire::APP.as_bytes(),
            );
        }
        let _ = conn.flush();

        let watched_files = vec![
            theme::theme_file(),
            theme::fonts_file(),
            assets::icons_file(),
            bar::geometry_file(),
            i18n::locale_file(),
        ];
        let file_watcher = FileWatcher::new(&watched_files).ok();

        Ok(Self {
            conn,
            screen_num,
            root,
            depth,
            base_scale: scale,
            window,
            gc,
            atom_opacity,
            keys: wire::key_table(),
            settings,
            theme_cache,
            text_renderer,
            render_state,
            render_report: RenderReport::default(),
            bgrx_scratch: Vec::new(),
            visible: false,
            geometry: Rect {
                x: 0,
                y: 0,
                width: init_w as i32,
                height: init_h as i32,
            },
            inside: false,
            shows: 0,
            media_key: false,
            taskbar_edge: None,
            screen_name: None,
            backdrop_rgba: None,
            backdrop_px: None,
            fade_how: String::new(),
            hide_at: None,
            fade_start: None,
            volume_reread_at: None,
            media_reread_at: None,
            pending_keys: Vec::new(),
            key_flush_at: None,
            vol_watcher: VolumeWatcher::new(),
            file_watcher,
            quit: false,
        })
    }

    fn reload_settings(&mut self) {
        self.settings = OsdSettings::load();
    }

    fn root_rect(&self) -> Rect {
        let scr = &self.conn.setup().roots[self.screen_num];
        Rect {
            x: 0,
            y: 0,
            width: i32::from(scr.width_in_pixels),
            height: i32::from(scr.height_in_pixels),
        }
    }

    fn place_window(&mut self) {
        let fallback_screen = self.root_rect();
        let (mon_rect, mon_name) = x11::primary_monitor(&self.conn, self.root, fallback_screen);
        self.screen_name = mon_name;

        let tb = bar::read_geometry();
        self.taskbar_edge = tb.as_ref().and_then(|g| g.edge.clone());

        let area = tb
            .and_then(|g| g.workarea)
            .unwrap_or_else(|| {
                bar::monitor_workarea(x11::workarea(&self.conn, self.root, mon_rect), mon_rect)
            });

        // Per-monitor DPI: resolve native scale of the monitor OSD opens on from `_NFUA_MONITOR_SCALES`.
        let anchor = (area.x + area.width / 2, area.y + area.height / 2);
        let mon_scale = nfua_common_rs::monitor_scale::resolve_surface_scale(
            &self.conn,
            self.screen_num,
            anchor,
            self.base_scale as f32,
        );
        self.render_state.scale = f64::from(mon_scale).clamp(1.0, 4.0);
        let (w, h) = self.render_state.panel_size();

        let mx = self.render_state.px(MARGIN_X);
        let my = self.render_state.px(MARGIN_Y);
        let (x, y) = bar::place(&self.settings.position, (w as i32, h as i32), area, (mx, my));

        self.geometry = Rect {
            x,
            y,
            width: w as i32,
            height: h as i32,
        };

        let aux = ConfigureWindowAux::new()
            .x(x)
            .y(y)
            .width(w)
            .height(h)
            .stack_mode(StackMode::ABOVE);
        let _ = self.conn.configure_window(self.window, &aux);
    }

    fn grab_backdrop(&mut self) {
        let g = self.geometry;
        if g.width <= 0 || g.height <= 0 {
            self.backdrop_rgba = None;
            self.backdrop_px = None;
            return;
        }
        let Ok(cookie) = self.conn.get_image(
            ImageFormat::Z_PIXMAP,
            self.root,
            g.x as i16,
            g.y as i16,
            g.width as u16,
            g.height as u16,
            u32::MAX,
        ) else {
            self.backdrop_rgba = None;
            self.backdrop_px = None;
            return;
        };
        let Ok(reply) = cookie.reply() else {
            self.backdrop_rgba = None;
            self.backdrop_px = None;
            return;
        };
        let expected = (g.width as usize) * (g.height as usize) * 4;
        if reply.data.len() != expected {
            self.backdrop_rgba = None;
            self.backdrop_px = None;
            return;
        }
        let mut rgba = vec![0u8; expected];
        for (dst, src) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(reply.data.as_chunks::<4>().0.iter()) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        }
        let cx = (g.width as usize) / 2;
        let cy = (g.height as usize) / 2;
        let ci = (cy * (g.width as usize) + cx) * 4;
        self.backdrop_px = Some(format!(
            "#{:02x}{:02x}{:02x}",
            rgba[ci],
            rgba[ci + 1],
            rgba[ci + 2]
        ));
        self.backdrop_rgba = Some(rgba);
    }

    fn set_window_opacity(&self, alpha: f32) {
        if self.atom_opacity == x11rb::NONE {
            return;
        }
        if alpha >= 0.999 {
            let _ = self.conn.delete_property(self.window, self.atom_opacity);
        } else {
            let val = (f64::from(alpha.clamp(0.0, 1.0)) * f64::from(u32::MAX)).round() as u32;
            let _ = self.conn.change_property32(
                PropMode::REPLACE,
                self.window,
                self.atom_opacity,
                AtomEnum::CARDINAL,
                &[val],
            );
        }
    }

    fn paint_and_blit(&mut self) {
        if !self.visible {
            return;
        }
        self.theme_cache.refresh();
        let snap = self.theme_cache.snapshot().clone();
        let glass_on = nfua_common_rs::glass::should_refresh_glass(
            self.theme_cache.glass().glass_enabled,
            nfua_common_rs::glass::is_fullscreen_active(&self.conn, self.root),
        );
        let bg_ref = if glass_on || (self.render_state.alpha < 1.0 && self.fade_how == "blend") {
            self.backdrop_rgba.as_deref()
        } else {
            None
        };
        let Some((pm, report)) = render::render_panel_with_report(
            &self.render_state,
            &snap,
            &mut self.text_renderer,
            bg_ref,
        ) else {
            return;
        };
        self.render_report = report;
        render::pixmap_to_bgrx_into(&pm, &mut self.bgrx_scratch);
        let w = pm.width() as usize;
        let h = pm.height() as usize;
        let row_bytes = w * 4;
        let strip_h = 32usize;
        let mut y = 0usize;
        while y < h {
            let rows = (h - y).min(strip_h);
            let start = y * row_bytes;
            let end = (y + rows) * row_bytes;
            let _ = self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.window,
                self.gc,
                w as u16,
                rows as u16,
                0,
                y as i16,
                0,
                self.depth,
                &self.bgrx_scratch[start..end],
            );
            y += rows;
        }
        let _ = self.conn.flush();
    }

    fn arm_hide_timer(&mut self) {
        if self.inside || self.render_state.dragging {
            self.hide_at = None;
            return;
        }
        let ms = if self.render_state.kind == OsdKind::Text {
            self.render_state
                .text
                .as_ref()
                .and_then(|t| t.ms)
                .unwrap_or(self.settings.timeout_ms)
        } else {
            self.settings.timeout_ms
        };
        self.hide_at = Some(Instant::now() + Duration::from_millis(ms));
    }

    fn sync_volume_watcher(&mut self) {
        if self.visible && self.render_state.kind == OsdKind::Volume {
            self.vol_watcher.start();
        } else {
            self.vol_watcher.stop();
        }
    }

    fn show_now(&mut self) {
        self.theme_cache.refresh();
        self.fade_start = None;
        self.fade_how.clear();
        self.render_state.alpha = 1.0;
        self.set_window_opacity(1.0);

        let (want_w, want_h) = self.render_state.panel_size();
        if !self.visible {
            self.place_window();
            self.backdrop_rgba = None;
            self.backdrop_px = None;
            if !x11::compositor_running(&self.conn, self.screen_num) {
                self.grab_backdrop();
            }
            let _ = self.conn.map_window(self.window);
            let _ = self.conn.configure_window(
                self.window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            );
            self.visible = true;
        } else if self.geometry.width != want_w as i32 || self.geometry.height != want_h as i32 {
            self.backdrop_rgba = None;
            self.backdrop_px = None;
            self.place_window();
        } else {
            let _ = self.conn.configure_window(
                self.window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            );
        }
        self.sync_volume_watcher();
        self.paint_and_blit();
        self.arm_hide_timer();
    }

    fn hide_now(&mut self) {
        self.hide_at = None;
        self.fade_start = None;
        self.volume_reread_at = None;
        self.media_reread_at = None;
        self.fade_how.clear();
        self.render_state.alpha = 1.0;
        self.render_state.hover = HitTarget::None;
        self.render_state.pressed = HitTarget::None;
        self.render_state.dragging = false;
        self.render_state.player = None;
        self.inside = false;
        self.backdrop_rgba = None;
        self.backdrop_px = None;
        self.vol_watcher.stop();
        if self.visible {
            self.set_window_opacity(1.0);
            let _ = self.conn.unmap_window(self.window);
            let _ = self.conn.flush();
            self.visible = false;
        }
    }

    fn start_fade(&mut self) {
        if !self.visible || self.inside || self.render_state.dragging {
            return;
        }
        self.hide_at = None;
        if x11::compositor_running(&self.conn, self.screen_num) {
            self.fade_how = "opacity".into();
            self.fade_start = Some(Instant::now());
        } else if self.backdrop_rgba.is_some() {
            self.fade_how = "blend".into();
            self.fade_start = Some(Instant::now());
        } else {
            self.fade_how = "none".into();
            self.hide_now();
        }
    }

    fn handle_inotify_changes(&mut self, paths: &[std::path::PathBuf]) {
        let tb_path = bar::geometry_file();
        let loc_path = i18n::locale_file();
        let mut need_reposition = false;
        let mut need_repaint = false;
        for p in paths {
            if *p == loc_path {
                let _ = i18n::reload_active_locale();
                need_repaint = true;
            } else if *p == tb_path {
                need_reposition = true;
            } else {
                need_repaint = true;
            }
        }
        let theme_changed = self.theme_cache.refresh();
        if !self.visible {
            return;
        }
        if need_reposition {
            self.backdrop_rgba = None;
            self.backdrop_px = None;
            self.place_window();
            need_repaint = true;
        }
        if need_repaint || theme_changed {
            self.paint_and_blit();
        }
    }

    fn step_timers(&mut self) {
        let now = Instant::now();

        if let Some(flush_at) = self.key_flush_at {
            if now >= flush_at {
                self.key_flush_at = None;
                self.flush_pending_keys();
            }
        }

        if let Some(rr_at) = self.volume_reread_at {
            if now >= rr_at {
                self.volume_reread_at = None;
                if self.visible
                    && self.render_state.kind == OsdKind::Volume
                    && !self.render_state.dragging
                {
                    if let Some((lvl, muted)) = audio::read() {
                        if (lvl, muted) != (self.render_state.level, self.render_state.muted) {
                            self.render_state.level = lvl;
                            self.render_state.muted = muted;
                            self.paint_and_blit();
                        }
                    }
                }
            }
        }

        if let Some(mr_at) = self.media_reread_at {
            if now >= mr_at {
                self.media_reread_at = None;
                if self.visible
                    && self.render_state.kind == OsdKind::Volume
                    && self.settings.show_media
                {
                    let next_player = media::current();
                    if next_player != self.render_state.player {
                        let width_changed =
                            self.render_state.player.is_some() != next_player.is_some();
                        self.render_state.player = next_player;
                        if width_changed {
                            self.backdrop_rgba = None;
                            self.backdrop_px = None;
                            self.place_window();
                        }
                        self.paint_and_blit();
                    }
                }
            }
        }

        if let Some(hide_at) = self.hide_at {
            if now >= hide_at {
                self.hide_at = None;
                self.start_fade();
            }
        }

        if let Some(fstart) = self.fade_start {
            let elapsed = now.duration_since(fstart).as_millis() as f32;
            let t = (elapsed / FADE_MS as f32).clamp(0.0, 1.0);
            if t >= 1.0 {
                self.hide_now();
            } else {
                self.render_state.alpha = 1.0 - t;
                if self.fade_how == "opacity" {
                    self.set_window_opacity(self.render_state.alpha);
                    let _ = self.conn.flush();
                } else {
                    self.paint_and_blit();
                }
            }
        }
    }

    fn next_poll_timeout_ms(&self) -> i32 {
        let now = Instant::now();
        let mut min_ms: Option<u64> = None;

        let mut consider = |t: Instant| {
            let rem = t.saturating_duration_since(now).as_millis() as u64;
            min_ms = Some(match min_ms {
                Some(cur) => cur.min(rem),
                None => rem,
            });
        };

        if let Some(t) = self.key_flush_at {
            consider(t);
        }
        if let Some(t) = self.volume_reread_at {
            consider(t);
        }
        if let Some(t) = self.media_reread_at {
            consider(t);
        }
        if let Some(t) = self.hide_at {
            consider(t);
        }
        if self.fade_start.is_some() {
            min_ms = Some(match min_ms {
                Some(cur) => cur.min(FADE_STEP_MS),
                None => FADE_STEP_MS,
            });
        }

        match min_ms {
            None => -1, // Idle: sleep indefinitely in kernel poll(2)
            Some(ms) => ms.min(i32::MAX as u64) as i32,
        }
    }

    fn show_kind(&mut self, kind_word: &str, level: i32, muted: bool) {
        self.reload_settings();
        if !self.settings.enabled {
            return;
        }
        let kind = match kind_word {
            "media" => {
                self.media_key = true;
                self.media_reread_at =
                    Some(Instant::now() + Duration::from_millis(MEDIA_KEY_REREAD_MS));
                OsdKind::Volume
            }
            "brightness" => {
                self.media_key = false;
                self.media_reread_at = None;
                OsdKind::Brightness
            }
            _ => {
                self.media_key = false;
                OsdKind::Volume
            }
        };
        self.shows += 1;
        self.render_state.kind = kind;
        self.render_state.muted = muted;
        self.render_state.text = None;
        if !self.render_state.dragging {
            self.render_state.level = level;
        }
        if kind == OsdKind::Volume {
            self.volume_reread_at = Some(Instant::now() + Duration::from_millis(VOLUME_REREAD_MS));
            if self.settings.show_media {
                self.render_state.player = media::current();
            } else {
                self.render_state.player = None;
            }
        } else {
            self.volume_reread_at = None;
            self.render_state.player = None;
        }
        self.show_now();
    }

    fn show_text(&mut self, req: TextContent) -> bool {
        self.reload_settings();
        if !self.settings.enabled {
            return false;
        }
        self.shows += 1;
        self.media_key = false;
        self.volume_reread_at = None;
        self.media_reread_at = None;
        self.render_state.kind = OsdKind::Text;
        self.render_state.player = None;
        self.render_state.text = Some(req);
        self.show_now();
        true
    }

    fn enqueue_key(&mut self, action: &str) {
        self.pending_keys.push(action.to_string());
        if self.key_flush_at.is_none() {
            self.key_flush_at = Some(Instant::now() + Duration::from_millis(KEY_COALESCE_MS));
        }
    }

    fn flush_pending_keys(&mut self) {
        if self.pending_keys.is_empty() {
            return;
        }
        let actions: Vec<String> = std::mem::take(&mut self.pending_keys);
        let refs: Vec<&str> = actions.iter().map(String::as_str).collect();
        self.reload_settings();
        match audio::key_batch(&refs, self.settings.step) {
            Some((level, muted)) => {
                if self.settings.enabled {
                    self.show_kind("volume", level, muted);
                }
            }
            None => {
                if self.settings.enabled {
                    let _ = i18n::reload_active_locale();
                    self.show_text(TextContent {
                        title: i18n::tr("No audio output device").into(),
                        sub: String::new(),
                        icon: "audio-volume-muted".into(),
                        slot: None,
                        ms: None,
                    });
                }
            }
        }
    }

    fn status_state(&mut self) -> Map<String, Value> {
        self.theme_cache.refresh();
        let mut st = Map::new();
        st.insert("visible".into(), json!(self.visible));
        st.insert("kind".into(), json!(self.render_state.kind.as_str()));
        st.insert("level".into(), json!(self.render_state.level));
        st.insert("muted".into(), json!(self.render_state.muted));
        st.insert("wide".into(), json!(self.render_state.is_wide()));
        let text_val = if self.render_state.kind == OsdKind::Text {
            self.render_state.text.as_ref().map(|t| {
                json!({
                    "title": t.title,
                    "sub": t.sub,
                    "icon": t.icon,
                    "icon_loaded": self.render_report.icon_loaded,
                    "icon_src_px": self.render_report.icon_src_px,
                    "slot": t.slot,
                    "slot_drawn": self.render_report.slot_drawn,
                    "ms": t.ms,
                })
            })
        } else {
            None
        };
        st.insert("text".into(), text_val.unwrap_or(Value::Null));
        st.insert("media_key".into(), json!(self.media_key));
        let media_val = self.render_state.player.as_ref().map(|m: &MediaPlayer| {
            json!({
                "name": m.name,
                "title": m.title,
                "artist": m.artist,
                "status": m.status,
            })
        });
        st.insert("media".into(), media_val.unwrap_or(Value::Null));
        st.insert(
            "geometry".into(),
            json!([
                self.geometry.x,
                self.geometry.y,
                self.geometry.width,
                self.geometry.height
            ]),
        );
        st.insert(
            "alpha".into(),
            json!((f64::from(self.render_state.alpha) * 1000.0).round() / 1000.0),
        );
        st.insert("fade".into(), json!(self.fade_how));
        st.insert("hovered".into(), json!(self.inside));
        st.insert("dragging".into(), json!(self.render_state.dragging));
        st.insert("watching_volume".into(), json!(self.vol_watcher.is_running()));
        st.insert("shows".into(), json!(self.shows));
        st.insert("taskbar_edge".into(), json!(self.taskbar_edge));
        st.insert("taskbar_watch".into(), json!(self.file_watcher.is_some()));
        st.insert("screen".into(), json!(self.screen_name));
        st.insert("backdrop_px".into(), json!(self.backdrop_px));
        st.insert("scale".into(), json!(self.render_state.scale));
        for (k, v) in theme::status_fields(ThemeTarget::Shell) {
            st.insert(k, v);
        }
        st
    }

    fn apply_setting(&mut self, key: &str, value: Value) -> Result<(), String> {
        let mut patch = Map::new();
        patch.insert(key.to_string(), value);
        config::merge_write(&wire::config_file(), &patch, &[], false)?;
        self.reload_settings();
        match key {
            "enabled" if !self.settings.enabled => self.hide_now(),
            "show_media" if !self.settings.show_media && self.render_state.player.is_some() => {
                self.render_state.player = None;
                if self.visible {
                    self.backdrop_rgba = None;
                    self.place_window();
                    self.paint_and_blit();
                }
            }
            "position" if self.visible => {
                self.backdrop_rgba = None;
                self.place_window();
                self.paint_and_blit();
            }
            "timeout" if self.visible => self.arm_hide_timer(),
            _ => {}
        }
        Ok(())
    }

    fn handle_command(&mut self, line: &str) -> Option<String> {
        let pre_state = if line == "STATUS" {
            Some(self.status_state())
        } else {
            None
        };
        let keys = self.keys.clone();
        if let Some(reply) = cli::serve_hook(
            line,
            &keys,
            || config::read(&wire::config_file()),
            |k, v| self.apply_setting(k, v),
            || pre_state.clone().unwrap_or_default(),
        ) {
            return Some(reply);
        }

        if let Some(rest) = line.strip_prefix("KEY ") {
            let action = rest.trim();
            if !matches!(action, "up" | "down" | "mute") {
                return Some("ERR bad KEY line".into());
            }
            self.enqueue_key(action);
            self.reload_settings();
            return Some(if self.settings.enabled { "OK" } else { "OFF" }.into());
        }

        if let Some(rest) = line.strip_prefix("SHOW ") {
            let Some((kind, level, muted)) = parse_show(rest) else {
                return Some("ERR bad SHOW line".into());
            };
            self.show_kind(kind, level, muted);
            return Some("OK".into());
        }

        if let Some(rest) = line.strip_prefix("TEXT ") {
            let Some(req) = parse_text(rest) else {
                return Some("ERR bad TEXT line".into());
            };
            return Some(if self.show_text(req) { "OK" } else { "OFF" }.into());
        }

        match line {
            "HIDE" => {
                self.hide_now();
                Some("OK".into())
            }
            "FADE" => {
                self.hide_at = None;
                self.start_fade();
                Some("OK".into())
            }
            "QUIT" => {
                self.quit = true;
                Some("OK".into())
            }
            _ => None,
        }
    }

    fn handle_x11_events(&mut self) {
        let mut need_repaint = false;
        // Bar drags write the sink once per drained batch of motion events (not once per
        // event): a fast drag queues dozens of MotionNotify and each write runs `wpctl`.
        let mut drag_level: Option<i32> = None;
        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == self.window && e.count == 0 => {
                    need_repaint = true;
                }
                Event::EnterNotify(e) if e.event == self.window => {
                    self.inside = true;
                    self.hide_at = None;
                    if self.fade_start.is_some() {
                        self.fade_start = None;
                        self.fade_how.clear();
                        self.render_state.alpha = 1.0;
                        self.set_window_opacity(1.0);
                        need_repaint = true;
                    }
                }
                Event::LeaveNotify(e) if e.event == self.window => {
                    self.inside = false;
                    if self.render_state.pressed == HitTarget::None {
                        self.render_state.hover = HitTarget::None;
                        need_repaint = true;
                    }
                    self.arm_hide_timer();
                }
                Event::MotionNotify(e) if e.event == self.window => {
                    let (x, y) = (i32::from(e.event_x), i32::from(e.event_y));
                    if self.render_state.dragging {
                        let lvl = self.render_state.level_at_y(y);
                        self.render_state.level = lvl;
                        self.render_state.muted = self.render_state.muted && lvl == 0;
                        drag_level = Some(lvl);
                        need_repaint = true;
                    } else {
                        let h = self.render_state.hit_test(x, y);
                        if h != self.render_state.hover {
                            self.render_state.hover = h;
                            need_repaint = true;
                        }
                    }
                }
                Event::ButtonPress(e) if e.event == self.window => {
                    let (x, y) = (i32::from(e.event_x), i32::from(e.event_y));
                    match e.detail {
                        1 => {
                            let h = self.render_state.hit_test(x, y);
                            self.render_state.pressed = h;
                            if h == HitTarget::Bar {
                                self.render_state.dragging = true;
                                self.hide_at = None;
                                let lvl = self.render_state.level_at_y(y);
                                self.render_state.level = lvl;
                                self.render_state.muted = self.render_state.muted && lvl == 0;
                                let _ = audio::set_level(lvl);
                            }
                            need_repaint = true;
                        }
                        4 | 5 if self.render_state.kind == OsdKind::Volume => {
                            let up = e.detail == 4;
                            let step = self.settings.step;
                            let next = audio::next_level(self.render_state.level, step, up);
                            self.render_state.level = next;
                            if up {
                                self.render_state.muted = false;
                            }
                            let _ = audio::key(if up { "up" } else { "down" }, step);
                            need_repaint = true;
                        }
                        _ => {}
                    }
                }
                Event::ButtonRelease(e) if e.event == self.window && e.detail == 1 => {
                    let (x, y) = (i32::from(e.event_x), i32::from(e.event_y));
                    let was = self.render_state.pressed;
                    self.render_state.pressed = HitTarget::None;
                    if self.render_state.dragging {
                        self.render_state.dragging = false;
                        let lvl = self.render_state.level_at_y(y);
                        self.render_state.level = lvl;
                        drag_level = None;
                        let _ = audio::set_level(lvl);
                    } else if was != HitTarget::None && was == self.render_state.hit_test(x, y) {
                        match was {
                            HitTarget::Glyph => {
                                self.render_state.muted = !self.render_state.muted;
                                let _ = audio::set_mute(self.render_state.muted);
                            }
                            HitTarget::Prev | HitTarget::Play | HitTarget::Next => {
                                if let Some(ref mut p) = self.render_state.player {
                                    let cmd = match was {
                                        HitTarget::Prev if p.can_prev => Some("Previous"),
                                        HitTarget::Play if p.can_play => {
                                            p.status = if p.status == "Playing" {
                                                "Paused".into()
                                            } else {
                                                "Playing".into()
                                            };
                                            Some("PlayPause")
                                        }
                                        HitTarget::Next if p.can_next => Some("Next"),
                                        _ => None,
                                    };
                                    if let Some(c) = cmd {
                                        let _ = media::command(&p.bus, c);
                                        self.media_reread_at = Some(
                                            Instant::now()
                                                + Duration::from_millis(MEDIA_BTN_REREAD_MS),
                                        );
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    let inside = x >= 0
                        && y >= 0
                        && x < self.geometry.width
                        && y < self.geometry.height;
                    self.inside = inside;
                    self.render_state.hover = if inside {
                        self.render_state.hit_test(x, y)
                    } else {
                        HitTarget::None
                    };
                    need_repaint = true;
                    self.arm_hide_timer();
                }
                _ => {}
            }
        }
        if let Some(lvl) = drag_level {
            let _ = audio::set_level(lvl);
        }
        if need_repaint {
            self.paint_and_blit();
        }
    }
}

pub fn parse_show(text: &str) -> Option<(&str, i32, bool)> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    match parts.as_slice() {
        [kind @ ("volume" | "media"), lvl, muted] => {
            let n = lvl.parse::<i32>().ok()?.clamp(0, 999);
            let m = matches!(*muted, "1" | "true" | "muted");
            Some((*kind, n, m))
        }
        ["brightness", lvl] => {
            let n = lvl.parse::<i32>().ok()?.clamp(0, 100);
            Some(("brightness", n, false))
        }
        _ => None,
    }
}

/// Longest title / subtitle kept from a `TEXT` request (the panel shortens it anyway).
const TEXT_MAX_CHARS: usize = 1024;

/// Collapse newlines, tabs and other control characters into single spaces (the panel is one
/// line per field) and cap the length, so a socket client can never stall the renderer.
pub fn one_line(s: &str) -> String {
    s.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(TEXT_MAX_CHARS)
        .collect()
}

pub fn parse_text(text: &str) -> Option<TextContent> {
    let val: Value = serde_json::from_str(text).ok()?;
    let obj = val.as_object()?;
    let title = one_line(obj.get("title")?.as_str()?);
    if title.is_empty() {
        return None;
    }
    let ms = match obj.get("ms") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v.as_u64()?;
            if !(200..=60000).contains(&n) {
                return None;
            }
            Some(n)
        }
    };
    let sub = one_line(obj.get("sub").and_then(Value::as_str).unwrap_or(""));
    let icon = obj
        .get("icon")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let slot = icon.strip_prefix("slot:").map(String::from);
    Some(TextContent {
        title,
        sub,
        icon,
        slot,
        ms,
    })
}

/// Run the resident OSD daemon until `QUIT` or termination signal.
pub fn run(first: Option<&str>) -> i32 {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    install_signal_handlers();

    let sock_path = wire::socket_path();
    let _lock = match InstanceLock::acquire_app(wire::APP) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            let msg = match first {
                Some(f) if f.starts_with("TEXT ") || f.starts_with("KEY ") => f.to_string(),
                Some(f) => format!("SHOW {f}"),
                None => ipc::PING.to_string(),
            };
            return if ipc::hand_over(
                &sock_path,
                &msg,
                Duration::from_secs(8),
                Duration::from_millis(2500),
            )
            .is_some()
            {
                0
            } else {
                1
            };
        }
        Err(e) => {
            eprintln!("{}: cannot acquire lock: {e}", wire::APP);
            return 1;
        }
    };

    let mut daemon = match OsdDaemon::new() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{}: {e}", wire::APP);
            return 1;
        }
    };

    let mut server = match LineServer::bind(&sock_path) {
        Ok(Some(s)) => s,
        Ok(None) => {
            eprintln!(
                "{}: another instance already listens on {}",
                wire::APP,
                sock_path.display()
            );
            return 0;
        }
        Err(e) => {
            eprintln!(
                "{}: cannot listen on {}: {e}",
                wire::APP,
                sock_path.display()
            );
            return 1;
        }
    };

    if let Some(first_req) = first {
        let wire_line = if first_req.starts_with("TEXT ") || first_req.starts_with("KEY ") {
            first_req.to_string()
        } else {
            format!("SHOW {first_req}")
        };
        let _ = daemon.handle_command(&wire_line);
    }

    let x11_fd = daemon.conn.stream().as_raw_fd();

    while !daemon.quit && !STOP_REQUESTED.load(Ordering::SeqCst) {
        daemon.handle_x11_events();

        let mut pollfds = Vec::with_capacity(10);
        pollfds.push(libc::pollfd {
            fd: x11_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        pollfds.push(libc::pollfd {
            fd: server.listener_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let inotify_idx = if let Some(ref fw) = daemon.file_watcher {
            let idx = pollfds.len();
            pollfds.push(libc::pollfd {
                fd: fw.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        let vol_idx = if let Some(vfd) = daemon.vol_watcher.fd() {
            let idx = pollfds.len();
            pollfds.push(libc::pollfd {
                fd: vfd,
                events: libc::POLLIN,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        for cfd in server.client_fds() {
            pollfds.push(libc::pollfd {
                fd: cfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }

        let timeout = daemon.next_poll_timeout_ms();
        // SAFETY: `pollfds` is a valid mutable slice of `libc::pollfd`.
        let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, timeout) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if pollfds[0].revents & (libc::POLLERR | libc::POLLHUP) != 0 {
            break;
        }
        if pollfds[0].revents & libc::POLLIN != 0 {
            daemon.handle_x11_events();
        }

        if let Some(ii) = inotify_idx {
            if pollfds[ii].revents & libc::POLLIN != 0 {
                let changed = daemon
                    .file_watcher
                    .as_mut()
                    .map(|fw| fw.drain_changes())
                    .unwrap_or_default();
                if !changed.is_empty() {
                    daemon.handle_inotify_changes(&changed);
                }
            }
        }

        if let Some(vi) = vol_idx {
            if pollfds[vi].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
                && daemon.vol_watcher.drain_sink_event()
            {
                daemon.volume_reread_at =
                    Some(Instant::now() + Duration::from_millis(VOLUME_REREAD_MS));
            }
        }

        server.poll_once(|line, _pid| daemon.handle_command(line));
        daemon.step_timers();
    }

    daemon.hide_now();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_show_and_text() {
        assert_eq!(parse_show("volume 40 1"), Some(("volume", 40, true)));
        assert_eq!(parse_show("media 72 0"), Some(("media", 72, false)));
        assert_eq!(parse_show("brightness 60"), Some(("brightness", 60, false)));
        assert_eq!(parse_show("brightness 999"), Some(("brightness", 100, false)));
        assert_eq!(parse_show("bogus"), None);

        let t = parse_text(
            r#"{"title":"Airplane mode on","sub":"","icon":"slot:osd.airplane-on","ms":1500}"#,
        )
        .unwrap();
        assert_eq!(t.title, "Airplane mode on");
        assert_eq!(t.slot.as_deref(), Some("osd.airplane-on"));
        assert_eq!(t.ms, Some(1500));

        assert!(parse_text(r#"{"title":"","ms":500}"#).is_none());
        assert!(parse_text(r#"{"title":"Hi","ms":50}"#).is_none());
    }

    #[test]
    fn test_parse_show_rejects_malformed_lines() {
        assert_eq!(parse_show(""), None);
        assert_eq!(parse_show("volume"), None);
        assert_eq!(parse_show("volume abc 0"), None);
        assert_eq!(parse_show("volume 40"), None);
        assert_eq!(parse_show("volume 40 1 extra"), None);
        assert_eq!(parse_show("brightness -5"), Some(("brightness", 0, false)));
        assert_eq!(parse_show("volume 99999999999 0"), None); // i32 overflow
        assert_eq!(parse_show("volume 5000 0"), Some(("volume", 999, false)));
        assert_eq!(parse_show("media -3 yes"), Some(("media", 0, false)));
    }

    #[test]
    fn test_parse_text_rejects_malformed_and_normalises() {
        for bad in [
            "",
            "{",
            "null",
            "[]",
            "\"title\"",
            r#"{"sub":"x"}"#,
            r#"{"title":42}"#,
            r#"{"title":"   \n\t "}"#,
            r#"{"title":"Hi","ms":-1}"#,
            r#"{"title":"Hi","ms":1.5}"#,
            r#"{"title":"Hi","ms":"500"}"#,
            r#"{"title":"Hi","ms":60001}"#,
        ] {
            assert!(parse_text(bad).is_none(), "accepted {bad:?}");
        }
        let t = parse_text(r#"{"title":"A\nB\tC\u0007D","sub":" x \r\n y ","icon":" vol ","ms":null}"#)
            .unwrap();
        assert_eq!(t.title, "A B C D");
        assert_eq!(t.sub, "x y");
        assert_eq!(t.icon, "vol");
        assert_eq!(t.ms, None);
        assert_eq!(t.slot, None);

        // Oversized titles are capped, multi-byte text is cut on a char boundary.
        let long = "Ї".repeat(100_000);
        let t = parse_text(&serde_json::json!({ "title": long }).to_string()).unwrap();
        assert_eq!(t.title.chars().count(), TEXT_MAX_CHARS);

        // Non-string sub / icon fall back to empty instead of failing the request.
        let t = parse_text(r#"{"title":"Hi","sub":7,"icon":false}"#).unwrap();
        assert_eq!((t.sub.as_str(), t.icon.as_str()), ("", ""));
    }
}
