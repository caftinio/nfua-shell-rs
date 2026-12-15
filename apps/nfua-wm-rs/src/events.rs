//! X event dispatch: turns protocol events and client messages into [`Wm`] operations.

use crate::client::WinType;
use crate::ewmh::{Atoms, ALL_DESKTOPS};
use crate::frame::{edge_cursor, Button, Hit};
use crate::geom::{Extents, Rect, ResizeEdges, MAX_DIM};
use crate::wm::{
    buttons_of, debug, is_alt_drag_press, may_move, user_resizing, DragOp, GeomRequest, Leave, Wm, WM_STATE_ICONIC,
};
use crate::xi2;
use nfua_common_rs::xcursor::CursorKind;
use std::time::Instant;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Allow, AtomEnum, ButtonPressEvent, ButtonReleaseEvent, ClientMessageEvent, ConfigWindow,
    ConfigureRequestEvent, ConfigureWindowAux, ConnectionExt as _, Gravity, Mapping, MapRequestEvent,
    MotionNotifyEvent, NotifyDetail, NotifyMode, PropertyNotifyEvent, StackMode, UnmapNotifyEvent, Window,
};
use x11rb::protocol::Event;

/// Two title clicks within this time and distance toggle maximize.
const DOUBLE_CLICK_MS: u32 = 400;

/// A signed coordinate from a 32-bit client message field, limited to what X can address.
///
/// Any client can send these, so extreme values must not overflow the geometry arithmetic.
pub fn coord(v: u32) -> i32 {
    (v as i32).clamp(-MAX_DIM, MAX_DIM)
}

/// Whether a `_NET_WM_STATE` request toggles maximize (horizontally or vertically) and nothing that
/// must stay instant (fullscreen).
fn maximize_toggle(a: &Atoms, known: &[u32]) -> bool {
    known.iter().any(|&at| at == a._NET_WM_STATE_MAXIMIZED_HORZ || at == a._NET_WM_STATE_MAXIMIZED_VERT)
        && !known.contains(&a._NET_WM_STATE_FULLSCREEN)
}

/// What the main loop should do after an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Continue,
    /// Another window manager took over `WM_Sn`.
    Replaced,
}

/// Pointer bookkeeping between events.
#[derive(Debug, Default)]
pub struct Pointer {
    last_title_click: Option<(Window, u32, i32, i32)>,
    last_enter: (i16, i16),
    /// Motion waiting to be applied; only the newest one counts.
    motion: Option<MotionNotifyEvent>,
    /// Right button went down on this window's title bar.
    menu_press: Option<Window>,
    keymap_changed: bool,
    /// One or more non-grab FocusIn/FocusOut events arrived; coalesce into one `sync_focus()`.
    focus_dirty: bool,
}

/// Whether `ev` may be handled before a motion still waiting during a drag. Only what the moving
/// window itself brings on qualifies; anything the user or a client does (buttons, keys, windows
/// leaving, requests, screen changes) sees the pointer where it really is first.
pub fn keeps_motion_burst(ev: &Event, root: Window) -> bool {
    match ev {
        Event::ConfigureNotify(e) => e.window != root,
        Event::Expose(_)
        | Event::EnterNotify(_)
        | Event::LeaveNotify(_)
        | Event::PropertyNotify(_)
        | Event::DamageNotify(_)
        | Event::ShapeNotify(_)
        | Event::VisibilityNotify(_)
        | Event::SyncAlarmNotify(_)
        | Event::PresentCompleteNotify(_)
        | Event::PresentIdleNotify(_) => true,
        _ => false,
    }
}

impl Wm {
    fn next_event(&mut self) -> Result<Option<Event>, String> {
        if let Some(e) = self.queue.pop_front() {
            return Ok(Some(e));
        }
        self.x.conn.poll_for_event().map_err(|e| format!("lost the X connection: {e}"))
    }

    /// Handle everything that is pending without blocking, then flush.
    pub fn drain_events(&mut self, ptr: &mut Pointer) -> Result<Flow, String> {
        let mut saw_event = false;
        loop {
            match self.next_event()? {
                Some(Event::MotionNotify(m)) => {
                    saw_event = true;
                    self.note_server_time(m.time);
                    if self.drag.is_some() {
                        self.record_drag_motion(m.root_x.into(), m.root_y.into(), m.time);
                    }
                    ptr.motion = Some(m);
                }
                Some(e) => {
                    saw_event = true;
                    // While dragging, the window's own echoes (configure, expose, crossing, property,
                    // damage, frame counters) do not break up a burst of a high-rate mouse: only the
                    // newest motion of the whole burst is applied.
                    if !(self.drag.is_some() && keeps_motion_burst(&e, self.x.root)) {
                        self.flush_motion(ptr);
                    }
                    if self.handle(e, ptr) == Flow::Replaced {
                        return Ok(Flow::Replaced);
                    }
                }
                None if ptr.motion.is_some() => self.flush_motion(ptr),
                // These ask the server questions, which can bring in further events.
                None if std::mem::take(&mut ptr.keymap_changed) => self.keymap_changed(),
                None if std::mem::take(&mut ptr.focus_dirty) => self.sync_focus(),
                None if !self.recheck.is_empty() => self.settle_redirects(),
                None => break,
            }
        }
        self.paint_pending();
        self.flush_alpha_shapes(Instant::now());
        self.sync_shm_idle(Instant::now(), saw_event);
        self.flush_dirty_halos(Instant::now());
        self.x.conn.flush().map_err(|e| format!("lost the X connection: {e}"))?;
        Ok(Flow::Continue)
    }

    fn flush_motion(&mut self, ptr: &mut Pointer) {
        if let Some(m) = ptr.motion.take() {
            self.on_motion(m);
        }
    }

    /// Something below a client changed: an embedded window may have come, gone or been resized.
    fn note_child_change(&mut self, ev: &Event) {
        let parent = match ev {
            Event::MapNotify(e) => e.event,
            Event::UnmapNotify(e) => e.event,
            Event::ConfigureNotify(e) => e.event,
            Event::ReparentNotify(e) => e.event,
            Event::DestroyNotify(e) => e.event,
            _ => return,
        };
        // Embedded children (Chromium, Electron) reconfigure on every tick of an interactive resize:
        // looking again then would ask the server about every child per tick. `end_drag` looks once.
        if self.clients.contains_key(&parent) && !user_resizing(self.drag.as_ref(), self.glued(), parent) {
            self.recheck.insert(parent);
        }
    }

    fn note_event_time(&mut self, ev: &Event) {
        let time = match ev {
            Event::MotionNotify(e) => e.time,
            Event::ButtonPress(e) => e.time,
            Event::ButtonRelease(e) => e.time,
            Event::KeyPress(e) => e.time,
            Event::KeyRelease(e) => e.time,
            Event::PropertyNotify(e) => e.time,
            Event::EnterNotify(e) => e.time,
            Event::LeaveNotify(e) => e.time,
            _ => 0,
        };
        self.note_server_time(time);
    }

    fn handle(&mut self, ev: Event, ptr: &mut Pointer) -> Flow {
        self.note_event_time(&ev);
        self.note_child_change(&ev);
        match ev {
            Event::SelectionClear(e) if e.owner == self.x.check => return Flow::Replaced,
            Event::MapRequest(e) => self.on_map_request(e),
            Event::UnmapNotify(e) => self.on_unmap(e),
            Event::DestroyNotify(e) => {
                self.alpha_destroyed(e.window);
                self.popup_gone(e.window);
                self.unmanage(e.window, Leave::Gone);
                self.sync.forget(&self.x.conn, e.window);
            }
            // Menus and other unmanaged windows have frame counters as well.
            Event::MapNotify(e) if e.event == self.x.root => {
                self.watch_unmanaged(e.window, true);
                if e.override_redirect {
                    self.popup_mapped(e.window);
                    self.consider_alpha_shape(e.window);
                }
            }
            Event::ReparentNotify(e) => {
                // Somebody (an embedder, a tray) took the window out of our current frame.
                // Match `e.event == c.frame` so a stale ReparentNotify from an earlier unmanage
                // cannot destroy a freshly re-managed window.
                if self.clients.get(&e.window).is_some_and(|c| e.event == c.frame && e.parent != c.frame) {
                    self.unmanage(e.window, Leave::Gone);
                }
                // Taken away from the root (not into one of our frames): its alpha watch ends, its
                // destruction would no longer be seen.
                if e.parent != self.x.root && !self.frames.contains_key(&e.parent) {
                    self.alpha_left(e.window);
                }
                // An embedded window still waits for its answers.
                self.watch_unmanaged(e.window, e.parent == self.x.root);
            }
            Event::ConfigureRequest(e) => self.on_configure_request(e),
            Event::ConfigureNotify(e) if e.window == self.x.root => self.screen_changed(),
            Event::ConfigureNotify(e) => {
                // Real size changes only (any client can send a synthetic one); a managed popup
                // reports through its frame.
                let real = e.response_type & 0x80 == 0;
                let framed = self.clients.get(&e.window).is_some_and(|c| c.frame == e.event);
                if real && (e.event == e.window || e.event == self.x.root || framed) {
                    self.alpha_resized(e.window, e.width, e.height);
                }
                // A menu or tooltip with a frame counter moved: pace it by the output it is on now.
                if e.event == self.x.root && self.sync.watches(e.window) && !self.clients.contains_key(&e.window) {
                    let r = Rect::new(e.x.into(), e.y.into(), e.width.into(), e.height.into());
                    self.sync.place(e.window, r);
                }
                let client = self.clients.get_mut(&e.window).filter(|c| c.frame == e.event);
                if let Some(r) = client.and_then(|c| c.redirect.as_mut()) {
                    r.configured(&self.x.conn, (e.width.into(), e.height.into()));
                }
            }
            Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => self.screen_changed(),
            Event::ShapeNotify(e) => {
                self.alpha_shape_changed(e.affected_window, e.shape_kind, e.sequence);
                if self.clients.contains_key(&e.affected_window) {
                    self.refresh_shape(e.affected_window);
                    self.on_client_shape_changed(e.affected_window);
                }
            }
            Event::PropertyNotify(e) => self.on_property(e),
            Event::ClientMessage(e) => self.on_message(&e),
            Event::ButtonPress(e) => self.on_press(&e, ptr),
            Event::ButtonRelease(e) => self.on_release(&e, ptr),
            Event::KeyPress(e) => {
                if self.flyout_key(e.detail) {
                    return Flow::Continue;
                }
                if let Some(a) = self.keys.find(e.detail, e.state.into()) {
                    self.run_key(a);
                }
            }
            Event::MappingNotify(e) => ptr.keymap_changed |= e.request != Mapping::POINTER,
            Event::XinputRawKeyPress(e) => {
                let hook = self.raw.as_mut().and_then(|r| r.pressed(&self.x.conn, self.x.root, e.detail));
                hook.into_iter().for_each(|h| xi2::launch(h, self.conf.raw_input_hooks));
                self.refresh_drag_modifiers();
            }
            Event::XinputRawKeyRelease(e) => {
                let hook = self.raw.as_mut().and_then(|r| r.released(&self.x.conn, self.x.root, e.detail));
                hook.into_iter().for_each(|h| xi2::launch(h, self.conf.raw_input_hooks));
                self.refresh_drag_modifiers();
            }
            Event::XinputRawButtonPress(_) => {
                if let Some(r) = self.raw.as_mut() {
                    r.button(&self.x.conn, self.x.root);
                }
            }
            Event::DamageNotify(e) => {
                if self.alpha_damaged(e.damage, e.drawable, e.area) {
                    return Flow::Continue;
                }
                if self.halo_damaged(e.damage, e.drawable, e.area) {
                    return Flow::Continue;
                }
                if self.desktop_damaged(e.drawable, e.damage) || self.client_painted(e.drawable, e.damage) {
                    return Flow::Continue;
                }
                if let Some(r) = self.clients.get_mut(&e.drawable).and_then(|c| c.redirect.as_mut()) {
                    // The top bit of the level: further areas of the same report follow.
                    let more = u8::from(e.level) & 0x80 != 0;
                    r.damaged(e.area, more, Instant::now());
                }
            }
            Event::SyncAlarmNotify(e) => {
                if let Some((win, value)) = self.sync.alarm(&self.x.conn, &e) {
                    self.counter_moved(win, value, Instant::now());
                }
            }
            Event::PresentCompleteNotify(e) => {
                let mut all = self.clients.values_mut();
                if let Some((win, r)) = all.find_map(|c| {
                    c.redirect.as_mut().filter(|r| r.back() == Some(e.window)).map(|r| (c.win, r))
                }) {
                    let now = Instant::now();
                    r.completed(e.serial, now);
                    self.sync.shown(win, e.serial, now);
                }
            }
            Event::PresentIdleNotify(e) => {
                let mut all = self.clients.values_mut().filter_map(|c| c.redirect.as_mut());
                if let Some(r) = all.find(|r| r.back() == Some(e.window)) {
                    r.idle(e.pixmap, e.serial);
                }
            }
            Event::Expose(e) => {
                if self.flyout.as_ref().is_some_and(|f| f.win == e.window) {
                    if let Some(mut f) = self.flyout.take() {
                        f.paint(&self.x.conn, &mut self.renderer);
                        self.flyout = Some(f);
                    }
                    return Flow::Continue;
                }
                let mut all = self.clients.values_mut().filter_map(|c| c.redirect.as_mut());
                if let Some(r) = all.find(|r| r.back() == Some(e.window)) {
                    let area = Rect::new(e.x.into(), e.y.into(), e.width.into(), e.height.into());
                    r.exposed(&self.x.conn, area, Instant::now());
                }
            }
            Event::EnterNotify(e) => {
                if self.flyout.as_ref().is_some_and(|f| f.win == e.event) {
                    self.flyout_enter();
                    self.flyout_motion(e.root_x.into(), e.root_y.into());
                    return Flow::Continue;
                }
                // Windows moving under a resting pointer do not count as the user pointing at them.
                let at = (e.root_x, e.root_y);
                let real = e.mode == NotifyMode::NORMAL && at != ptr.last_enter;
                ptr.last_enter = at;
                if let (true, Some(&win)) = (real, self.frames.get(&e.event)) {
                    self.pointer_entered(win);
                }
            }
            Event::LeaveNotify(e) => {
                if self.flyout.as_ref().is_some_and(|f| f.win == e.event) {
                    self.flyout_leave();
                    return Flow::Continue;
                }
                if self.frames.contains_key(&e.event) && self.drag.is_none() && e.mode == NotifyMode::NORMAL {
                    self.set_hover(None);
                    self.set_frame_cursor(e.event, CursorKind::Arrow);
                }
            }
            Event::FocusIn(e) | Event::FocusOut(e) => {
                let grab = e.mode == NotifyMode::GRAB || e.mode == NotifyMode::UNGRAB;
                let noise = e.detail == NotifyDetail::INFERIOR || e.detail == NotifyDetail::POINTER;
                if !grab && !noise {
                    ptr.focus_dirty = true;
                }
            }
            Event::VisibilityNotify(e) => self.on_visibility(e.window, e.state),
            Event::Error(e) => debug(&format!("X error: {e:?}")),
            _ => {}
        }
        Flow::Continue
    }

    // -----------------------------------------------------------------------------------------
    // Window lifecycle
    // -----------------------------------------------------------------------------------------

    fn on_map_request(&mut self, e: MapRequestEvent) {
        if self.clients.contains_key(&e.window) {
            // A minimized client maps itself again (ICCCM 4.1.4).
            self.activate(e.window);
        } else {
            self.manage(e.window, false);
        }
    }

    fn on_unmap(&mut self, e: UnmapNotifyEvent) {
        if e.event == self.x.root && !self.clients.contains_key(&e.window) {
            self.alpha_left(e.window);
        }
        let Some(c) = self.clients.get_mut(&e.window) else { return self.popup_gone(e.window) };
        let synthetic = e.response_type & 0x80 != 0;
        if synthetic {
            // ICCCM 4.1.4: withdrawal of a window that may already be unmapped.
            if e.event == self.x.root {
                self.unmanage(e.window, Leave::Withdrawn);
            }
        } else if e.event == c.frame {
            if c.ignore_unmaps > 0 {
                c.ignore_unmaps -= 1;
                // Its off-screen pixmap went with it, whoever unmapped it.
                if let Some(r) = c.redirect.as_mut() {
                    r.forget_pixmap(&self.x.conn);
                }
            } else {
                self.unmanage(e.window, Leave::Withdrawn);
            }
        }
        // Real events reported to the root come from our own reparenting.
    }

    fn on_configure_request(&mut self, e: ConfigureRequestEvent) {
        let has = |m: ConfigWindow| u16::from(e.value_mask) & u16::from(m) != 0;
        if !self.clients.contains_key(&e.window) {
            let _ = self.x.conn.configure_window(e.window, &ConfigureWindowAux::from_configure_request(&e));
            return;
        }
        if has(ConfigWindow::X) || has(ConfigWindow::Y) || has(ConfigWindow::WIDTH) || has(ConfigWindow::HEIGHT) {
            let req = GeomRequest {
                x: has(ConfigWindow::X).then_some(e.x.into()),
                y: has(ConfigWindow::Y).then_some(e.y.into()),
                w: has(ConfigWindow::WIDTH).then_some(e.width.into()),
                h: has(ConfigWindow::HEIGHT).then_some(e.height.into()),
                gravity: None,
                constrain: false,
            };
            self.request_geometry(e.window, req);
        } else {
            self.send_configure(e.window);
        }
        if has(ConfigWindow::STACK_MODE) {
            let sibling = has(ConfigWindow::SIBLING).then_some(e.sibling);
            self.restack_request(e.window, sibling, e.stack_mode);
        }
    }

    fn restack_request(&mut self, win: Window, sibling: Option<Window>, mode: StackMode) {
        // A sibling can be named by its client or by its frame.
        let sibling = sibling.map(|s| self.frames.get(&s).copied().unwrap_or(s));
        match (mode, sibling.filter(|s| self.clients.contains_key(s))) {
            (StackMode::ABOVE, Some(s)) => self.stack_beside(win, s, true),
            (StackMode::BELOW, Some(s)) => self.stack_beside(win, s, false),
            (StackMode::ABOVE, None) => self.raise(win),
            (StackMode::BELOW, None) => self.lower(win),
            _ => {}
        }
    }

    fn on_property(&mut self, e: PropertyNotifyEvent) {
        let win = e.window;
        if win == self.x.root {
            self.halo.on_root_property(&self.x.conn, e.atom);
            if e.atom == self.x.atoms._NFUA_FULLSCREEN_ACTIVE {
                let expected = u32::from(self.fullscreen_active());
                let current = self.x.get32(
                    self.x.root,
                    self.x.atoms._NFUA_FULLSCREEN_ACTIVE,
                    AtomEnum::CARDINAL,
                    1,
                );
                if current != [expected] {
                    self.x
                        .set_cardinals(self.x.root, self.x.atoms._NFUA_FULLSCREEN_ACTIVE, &[expected]);
                }
            } else if e.atom == self.x.atoms._NFUA_WALLPAPER_BLUR_SEQ {
                self.on_wallpaper_blur_seq();
            }
            return;
        }
        if !self.clients.contains_key(&win) {
            return;
        }
        let a = self.x.atoms;
        let prop = e.atom;
        let is = |p: AtomEnum| prop == u32::from(p);
        macro_rules! store {
            ($($field:ident = $value:expr),+) => {{
                $(let $field = $value;)+
                if let Some(c) = self.clients.get_mut(&win) {
                    $(c.$field = $field;)+
                }
            }};
        }
        if prop == a._NET_WM_NAME || is(AtomEnum::WM_NAME) {
            store!(name = self.x.read_title(win));
            self.update_title(win);
        } else if is(AtomEnum::WM_NORMAL_HINTS) {
            store!(hints = self.x.read_size_hints(win));
            self.write_allowed_actions(win);
            self.update_title(win);
            self.update_grip(win);
        } else if prop == a._NET_WM_ICON {
            self.refresh_icon(win);
            self.update_title(win);
        } else if prop == a._NET_WM_SYNC_REQUEST_COUNTER {
            store!(counters = self.x.read_counters(win));
            self.clear_resize_sync(win);
            // A new counter needs a new clock.
            self.drop_redirect(win);
            self.watch_frames(win);
            self.watch_children(win);
            self.recheck.insert(win);
        } else if prop == a._NET_WM_BYPASS_COMPOSITOR {
            store!(bypass = self.x.read_bypass(win));
            self.recheck.insert(win);
            self.on_client_bypass_changed(win);
        } else if prop == a._NFUA_WINDOW_SHAPE {
            let next = self.x.read_window_shape(win);
            self.on_client_window_shape_changed(win, next);
        } else if prop == a._NFUA_NO_WM_SHADOW {
            let next = self.x.read_no_wm_shadow(win);
            self.on_client_no_wm_shadow_changed(win, next);
        } else if prop == a._NFUA_CSD_RADIUS {
            let next = self.x.read_csd_radius(win);
            self.on_client_csd_radius_changed(win, next);
        } else if is(AtomEnum::WM_HINTS) {
            let (wm_input, urgent, _) = self.x.read_wm_hints(win);
            store!(input = wm_input);
            if urgent && self.focus != Some(win) {
                self.set_state(win, |s| s.attention = true);
            }
        } else if is(AtomEnum::WM_TRANSIENT_FOR) {
            store!(transient_for = self.x.read_transient(win));
            self.restack();
        } else if is(AtomEnum::WM_CLASS) {
            let (inst, cls) = self.x.read_class(win);
            store!(listed = self.conf.wants_composite(&inst, &cls), instance = inst, class = cls);
            self.recheck.insert(win);
        } else if prop == a.WM_PROTOCOLS {
            let next = self.x.read_protocols(win);
            if !next.sync {
                self.clear_resize_sync(win);
            }
            store!(protocols = next);
        } else if prop == a._MOTIF_WM_HINTS {
            store!(motif = self.x.read_motif(win));
            self.decorations_changed(win);
        } else if prop == a._NET_WM_WINDOW_TYPE {
            let transient = self.clients[&win].transient_for.is_some();
            store!(kind = self.x.read_kind(win, transient));
            self.decorations_changed(win);
            self.update_fullscreen_active();
            self.restack();
            self.sync_visibility();
        } else if prop == a._NET_WM_STRUT || prop == a._NET_WM_STRUT_PARTIAL {
            store!(strut = self.x.read_strut(win, self.screen));
            self.update_struts();
        }
    }

    fn decorations_changed(&mut self, win: Window) {
        self.apply_geometry(win, false);
        self.write_allowed_actions(win);
        self.update_title(win);
        self.update_grab(win);
        self.update_alt_drag_grab(win);
        self.update_grip(win);
        self.recheck.insert(win);
    }

    // -----------------------------------------------------------------------------------------
    // Client messages
    // -----------------------------------------------------------------------------------------

    fn on_message(&mut self, e: &ClientMessageEvent) {
        if e.format != 32 {
            return;
        }
        let a = self.x.atoms;
        let d = e.data.as_data32();
        let win = e.window;
        // Root-level requests first, they are not about a managed window.
        match e.type_ {
            t if t == a._NET_CURRENT_DESKTOP => return self.switch_desktop(d[0]),
            t if t == a._NET_NUMBER_OF_DESKTOPS => return self.set_desktop_count(d[0]),
            t if t == a._NET_SHOWING_DESKTOP => return self.showing_desktop(d[0] != 0),
            t if t == a.WM_PROTOCOLS && d[0] == a._NET_WM_PING => return self.pong(d[2]),
            t if t == a._NET_REQUEST_FRAME_EXTENTS => return self.answer_frame_extents(win),
            t if t == a._NFUA_APP_STARTING => return self.on_app_starting(d[0]),
            // Untrusted X11 ClientMessage for _NFUA_WM_RELOAD is intentionally ignored;
            // reload is accepted exclusively over the authenticated 0600 LineServer IPC socket.
            t if t == a._NFUA_WM_RELOAD => return,
            _ => {}
        }
        if !self.clients.contains_key(&win) {
            return;
        }
        match e.type_ {
            t if t == a._NET_ACTIVE_WINDOW => self.activate_request(win, d[0]),
            t if t == a._NET_CLOSE_WINDOW => self.close(win),
            t if t == a.WM_CHANGE_STATE && d[0] == WM_STATE_ICONIC => self.minimize(win),
            t if t == a._NET_WM_STATE => self.on_state_message(win, d[0], [d[1], d[2]]),
            t if t == a._NET_WM_DESKTOP => {
                self.send_to_desktop(win, (d[0] != ALL_DESKTOPS).then_some(d[0]));
            }
            t if t == a._NET_RESTACK_WINDOW => {
                self.restack_request(win, (d[1] != 0).then_some(d[1]), StackMode::from(d[2] as u8));
            }
            t if t == a._NET_MOVERESIZE_WINDOW => {
                // Bits 8..11 say which of x, y, width, height are present, the low byte is the gravity.
                let given = |i: usize| (d[0] & (0x100 << i) != 0).then_some(coord(d[i + 1]));
                let gravity = (d[0] & 0xff) as u8;
                self.request_geometry(win, GeomRequest {
                    x: given(0),
                    y: given(1),
                    w: given(2),
                    h: given(3),
                    gravity: (gravity != 0).then(|| Gravity::from(gravity)),
                    constrain: true,
                });
            }
            t if t == a._NET_WM_MOVERESIZE => self.on_moveresize(win, &d),
            // Untrusted X11 ClientMessage for _NFUA_WM_SNAP_RECT is intentionally ignored;
            // snap requests are accepted exclusively over the authenticated LineServer IPC socket.
            t if t == a._NFUA_WM_SNAP_RECT => {}
            _ => {}
        }
    }

    fn on_state_message(&mut self, win: Window, action: u32, atoms: [u32; 2]) {
        let a = self.x.atoms;
        let Some(c) = self.clients.get(&win) else { return };
        let mut probe = c.state;
        // `focused` is the WM's own business.
        let known: Vec<u32> = atoms
            .into_iter()
            .filter(|&at| at != a._NET_WM_STATE_FOCUSED && probe.field(&a, at).is_some())
            .collect();
        let all_set = known.iter().all(|&at| probe.field(&a, at).is_some_and(|f| *f));
        let on = match action {
            0 => false,
            1 => true,
            2 => !all_set,
            _ => return,
        };
        // A client's own Maximize / Restore button (client-side decorations) glides like ours does.
        // Fullscreen never glides: it stays instant and unredirected.
        let glide = maximize_toggle(&a, &known) && !c.state.fullscreen;
        let apply = move |wm: &mut Self| {
            wm.set_state(win, |s| {
                for at in known {
                    if let Some(f) = s.field(&a, at) {
                        *f = on;
                    }
                }
            })
        };
        if glide {
            self.with_motion(None, apply);
        } else {
            apply(self);
        }
    }

    fn on_moveresize(&mut self, win: Window, d: &[u32; 5]) {
        const MOVE: u32 = 8;
        const CANCEL: u32 = 11;
        let at = (coord(d[0]), coord(d[1]));
        let op = match d[2] {
            CANCEL => return self.end_drag(),
            MOVE => DragOp::Move,
            // Keyboard move / resize (9, 10) have no pointer part and are not handled yet.
            dir => match ResizeEdges::from_net_direction(dir) {
                Some(e) => DragOp::Resize(e),
                None => return,
            },
        };
        let mods = self
            .x
            .conn
            .query_pointer(self.x.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(0, |p| u16::from(p.mask));
        self.begin_drag(win, op, at, Some(if d[3] == 0 { 1 } else { d[3].min(255) as u8 }), mods);
    }

    /// `_NET_REQUEST_FRAME_EXTENTS`: tell a not yet mapped window what its frame will look like.
    fn answer_frame_extents(&mut self, win: Window) {
        if self.clients.contains_key(&win) {
            return; // already published
        }
        let transient = self.x.read_transient(win).is_some();
        let decorated = self.x.read_kind(win, transient).framed() && self.x.read_motif(win).decorated;
        // Asked before the window is mapped: the scale of where it is going to be (its own spot, or
        // the pointer's monitor where unplaced windows open).
        let at = self.x.conn.get_geometry(win).ok().and_then(|c| c.reply().ok());
        let scale = match at {
            Some(g) if g.x != 0 || g.y != 0 => self.scale_of_rect(Rect::new(g.x.into(), g.y.into(), g.width.into(), g.height.into())),
            _ => self.scale_at_pointer(),
        };
        let e = self.metrics_for(scale).extents(decorated, false);
        let v = [e.left as u32, e.right as u32, e.top as u32, e.bottom as u32];
        self.x.set_cardinals(win, self.x.atoms._NET_FRAME_EXTENTS, &v);
    }

    // -----------------------------------------------------------------------------------------
    // Pointer
    // -----------------------------------------------------------------------------------------

    fn hit(&self, frame: Window, x: i16, y: i16) -> Option<(Window, Hit)> {
        let win = *self.frames.get(&frame)?;
        let c = self.clients.get(&win)?;
        let size = (c.outer.w, c.outer.h);
        let m = &self.metrics_of(c);
        Some((win, m.hit(x.into(), y.into(), size, c.extents, buttons_of(c), c.can_resize())))
    }

    /// Edges the pointer is at on a resize ring window.
    fn ring_hit(&self, win: Window, x: i16, y: i16) -> ResizeEdges {
        let c = &self.clients[&win];
        self.metrics_of(c).ring_hit(x.into(), y.into(), (c.outer.w, c.outer.h))
    }

    fn on_press(&mut self, e: &ButtonPressEvent, ptr: &mut Pointer) {
        ptr.menu_press = None;
        if self.flyout.as_ref().is_some_and(|f| f.win == e.event) {
            if e.detail == 1
                && self.flyout.as_ref().is_some_and(|f| f.geom.contains_root(e.root_x.into(), e.root_y.into()))
            {
                self.flyout_click(e.root_x.into(), e.root_y.into());
            } else {
                self.close_flyout();
            }
            return;
        }
        if self.flyout.is_some() {
            self.close_flyout();
            if e.event == self.x.root {
                if let Some(r) = self.raw.as_mut() {
                    r.button(&self.x.conn, self.x.root);
                }
                if self.drag.is_none() {
                    let _ = self.x.conn.allow_events(Allow::REPLAY_POINTER, e.time);
                }
                return;
            }
        }
        if let Some(&win) = self.grips.get(&e.event) {
            if e.detail == 1 && self.drag.is_none() {
                let edges = self.ring_hit(win, e.event_x, e.event_y);
                self.clicked(win);
                self.begin_drag(
                    win,
                    DragOp::Resize(edges),
                    (e.root_x.into(), e.root_y.into()),
                    Some(1),
                    u16::from(e.state),
                );
            }
            return;
        }
        if let Some(&win) = self.frames.get(&e.event) {
            if self.drag.is_none() && is_alt_drag_press(u16::from(e.state), e.detail) {
                // Alt + left drag: move from anywhere on the window, title bar or not.
                let movable = self.conf.alt_drag
                    && self.clients.get(&win).is_some_and(|c| may_move(c, &self.monitors));
                if !movable {
                    let _ = self.x.conn.allow_events(Allow::REPLAY_POINTER, e.time);
                    return;
                }
                let _ = self.x.conn.allow_events(Allow::ASYNC_POINTER, e.time);
                self.clicked(win);
                self.begin_drag(win, DragOp::Move, (e.root_x.into(), e.root_y.into()), Some(1), u16::from(e.state));
                return;
            }
        }
        if e.event == self.x.root {
            if let Some(r) = self.raw.as_mut() {
                r.button(&self.x.conn, self.x.root);
            }
            if self.drag.is_none() {
                let _ = self.x.conn.allow_events(Allow::REPLAY_POINTER, e.time);
            }
            return;
        }
        if !self.frames.contains_key(&e.event) {
            if self.drag.is_none() {
                // Click-to-focus grab: restack and focus, then let the client have the very same click
                // at once. The title repaints of the focus change wait for the end of the drain.
                self.clicked(e.event);
                let _ = self.x.conn.allow_events(Allow::REPLAY_POINTER, e.time);
                let _ = self.x.conn.flush();
            }
            return;
        }
        let Some((win, hit)) = self.hit(e.event, e.event_x, e.event_y) else { return };
        if self.drag.is_some() || !(1..=3).contains(&e.detail) {
            return;
        }
        if hit != Hit::None || self.focus != Some(win) {
            self.clicked(win);
        }
        if e.detail == 3 && hit == Hit::Title {
            ptr.menu_press = Some(win);
        }
        if e.detail != 1 {
            return;
        }
        let at = (i32::from(e.root_x), i32::from(e.root_y));
        match hit {
            Hit::Button(b) => {
                self.pressed = Some((win, b));
                self.set_hover(Some((win, b)));
                self.update_title(win);
            }
            Hit::Title => {
                let near = (6.0 * self.clients.get(&win).map_or(self.renderer.metrics.scale, |c| c.dpi.scale)) as i32;
                let double = ptr.last_title_click.take().is_some_and(|(w, t, x, y)| {
                    w == win
                        && e.time.wrapping_sub(t) <= DOUBLE_CLICK_MS
                        && (x - at.0).abs() <= near
                        && (y - at.1).abs() <= near
                });
                if double {
                    self.toggle_maximize(win);
                } else {
                    ptr.last_title_click = Some((win, e.time, at.0, at.1));
                    self.begin_drag(win, DragOp::Move, at, Some(1), u16::from(e.state));
                }
            }
            Hit::Edge(edges) => self.begin_drag(win, DragOp::Resize(edges), at, Some(1), u16::from(e.state)),
            Hit::None => {}
        }
    }

    fn on_release(&mut self, e: &ButtonReleaseEvent, ptr: &mut Pointer) {
        if let Some(d) = self.drag {
            if !(4..=5).contains(&e.detail) && d.drag_button.is_none_or(|b| b == e.detail) {
                self.note_drag_release(e.time);
                self.drag_motion(e.root_x.into(), e.root_y.into(), u16::from(e.state));
                self.finish_drag(e.root_x.into(), e.root_y.into());
            }
            return;
        }
        if e.detail == 3 {
            let win = ptr.menu_press.take();
            if let Some(w) = win.filter(|&w| self.hit(e.event, e.event_x, e.event_y) == Some((w, Hit::Title))) {
                self.open_menu(w, (e.root_x.into(), e.root_y.into()));
            }
            return;
        }
        if e.detail != 1 {
            return;
        }
        let Some((win, button)) = self.pressed.take() else { return };
        let released_on = self.hit(e.event, e.event_x, e.event_y);
        self.update_title(win);
        if released_on != Some((win, Hit::Button(button))) {
            return;
        }
        match button {
            Button::Minimize => {
                self.set_hover(None);
                self.minimize(win);
            }
            Button::Maximize => {
                self.set_hover(None);
                self.toggle_maximize(win);
            }
            Button::Close => self.close(win),
        }
    }

    fn on_motion(&mut self, e: MotionNotifyEvent) {
        if self.drag.is_some() {
            return self.drag_motion(e.root_x.into(), e.root_y.into(), u16::from(e.state));
        }
        if self.flyout.as_ref().is_some_and(|f| f.win == e.event) {
            return self.flyout_motion(e.root_x.into(), e.root_y.into());
        }
        if let Some(&win) = self.grips.get(&e.event) {
            let edges = self.ring_hit(win, e.event_x, e.event_y);
            return self.set_frame_cursor(e.event, edge_cursor(edges));
        }
        let Some((win, hit)) = self.hit(e.event, e.event_x, e.event_y) else { return };
        if self.clients.get(&win).is_some_and(|c| c.extents == Extents::NONE) {
            return;
        }
        // While a button is held only that button reacts.
        let hover = match hit {
            Hit::Button(b) if self.pressed.is_none_or(|p| p == (win, b)) => Some((win, b)),
            _ => None,
        };
        self.set_hover(hover);
        if self.pressed.is_none() {
            self.set_frame_cursor(e.event, hit.cursor());
        }
    }

    // -----------------------------------------------------------------------------------------
    // Focus tracking
    // -----------------------------------------------------------------------------------------

    /// Follow focus changes the WM did not make, and recover when the focus fell into the void.
    fn sync_focus(&mut self) {
        let Some(now) = self.x.conn.get_input_focus().ok().and_then(|c| c.reply().ok()) else { return };
        const POINTER_ROOT: u32 = 1;
        let mut dock = None;
        if now.focus == x11rb::NONE || now.focus == POINTER_ROOT || now.focus == self.x.root {
            let keep = self.focus.filter(|f| self.clients.get(f).is_some_and(|c| c.shown && c.focusable()));
            self.set_focused_dock(None);
            match keep {
                Some(w) => self.set_focus(Some(w)),
                None => self.focus_next(None),
            }
            return;
        }
        // Toolkits may focus a child of the window that is managed.
        let mut w = now.focus;
        for _ in 0..8 {
            if let Some(c) = self.clients.get(&w) {
                if c.kind == WinType::Dock {
                    dock = Some(w);
                } else if let Some(active) = focus_owner(c.kind, c.transient_for, |p| self.clients.contains_key(&p), w) {
                    // A managed menu / toast / splash that focused itself is not the window in use:
                    // its parent is (or nobody new). A background program grabbing the keyboard
                    // over a fullscreen game gives it straight back and only asks for attention.
                    if self.focus != Some(active) && self.fullscreen_blocks_focus(active) {
                        if let Some(game) = self.focus {
                            self.set_focus(Some(game));
                        }
                        self.set_state(active, |s| s.attention = true);
                    } else if self.secure_keeps_focus(active) {
                        // Nothing takes the keyboard from a password prompt behind the user's back.
                        if let Some(prompt) = self.focus {
                            self.set_focus(Some(prompt));
                        }
                        self.set_state(active, |s| s.attention = true);
                    } else if self.focus != Some(active) {
                        self.mark_active(Some(active));
                    }
                }
                break;
            }
            let tree = self.x.conn.query_tree(w).ok().and_then(|c| c.reply().ok());
            match tree {
                Some(t) if t.parent != x11rb::NONE && t.parent != self.x.root => w = t.parent,
                _ => break, // an override-redirect popup or the check window: the active client stays
            }
        }
        self.set_focused_dock(dock);
    }
}

/// The window that becomes the active one when the client `w` of `kind` gets the keyboard by its
/// own `XSetInputFocus`: itself when it is a window one focuses (normal, dialog, toolbar, ...),
/// its managed transient parent for a popup or splash, else nobody (the active window stays).
pub fn focus_owner(kind: WinType, transient_for: Option<Window>, managed: impl Fn(Window) -> bool, w: Window) -> Option<Window> {
    if kind.takes_focus_on_click() {
        Some(w)
    } else {
        transient_for.filter(|p| managed(*p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::frame_origin;

    #[test]
    fn client_message_coordinates_are_bounded() {
        assert_eq!(coord(0), 0);
        assert_eq!(coord(1234), 1234);
        assert_eq!(coord((-50i32) as u32), -50);
        assert_eq!(coord(u32::MAX), -1);
        assert_eq!(coord(0x7fff_ffff), MAX_DIM);
        assert_eq!(coord(0x8000_0000), -MAX_DIM);
        // The frame origin math right after it must stay in range for every gravity.
        let e = Extents { left: 2, right: 2, top: 62, bottom: 2 };
        for g in 0..=10u8 {
            for v in [0u32, 0x7fff_ffff, 0x8000_0000, u32::MAX] {
                let (x, y) = frame_origin(coord(v), coord(v), Gravity::from(g), e);
                assert!(x.abs() <= MAX_DIM + 100 && y.abs() <= MAX_DIM + 100);
            }
        }
    }

    fn configure(window: Window) -> Event {
        Event::ConfigureNotify(x11rb::protocol::xproto::ConfigureNotifyEvent { window, ..Default::default() })
    }

    #[test]
    fn a_dragged_windows_echoes_do_not_break_a_motion_burst() {
        let root = 1;
        assert!(keeps_motion_burst(&configure(42), root));
        assert!(keeps_motion_burst(&Event::Expose(Default::default()), root));
        assert!(keeps_motion_burst(&Event::EnterNotify(Default::default()), root));
        assert!(keeps_motion_burst(&Event::LeaveNotify(Default::default()), root));
        assert!(keeps_motion_burst(&Event::PropertyNotify(Default::default()), root));
        // The user and the clients see the real pointer first.
        assert!(!keeps_motion_burst(&configure(root), root), "a screen change");
        assert!(!keeps_motion_burst(&Event::ButtonRelease(Default::default()), root));
        assert!(!keeps_motion_burst(&Event::ButtonPress(Default::default()), root));
        assert!(!keeps_motion_burst(&Event::KeyPress(Default::default()), root));
        assert!(!keeps_motion_burst(&Event::UnmapNotify(Default::default()), root));
        assert!(!keeps_motion_burst(&Event::DestroyNotify(Default::default()), root));
        assert!(!keeps_motion_burst(&Event::ConfigureRequest(Default::default()), root));
    }

    /// The motion part of `drain_events`: how many motions are applied for `events`.
    fn applied(events: &[Event], dragging: bool) -> Vec<i16> {
        let (mut held, mut out) = (None, Vec::new());
        for e in events {
            match e {
                Event::MotionNotify(m) => held = Some(m.root_x),
                e if dragging && keeps_motion_burst(e, 1) => {}
                _ => out.extend(held.take()),
            }
        }
        out.extend(held.take()); // queue empty
        out
    }

    #[test]
    fn motion_is_coalesced_across_echoes_while_dragging() {
        let motion = |x| Event::MotionNotify(MotionNotifyEvent { root_x: x, ..Default::default() });
        let echo = [configure(42), Event::Expose(Default::default()), Event::EnterNotify(Default::default())];
        let mut burst = Vec::new();
        for x in 0..32 {
            burst.push(motion(x));
            burst.push(echo[x as usize % 3].clone());
        }
        assert_eq!(applied(&burst, true), [31], "one motion for the whole burst");
        assert_eq!(applied(&burst, false).len(), 32, "outside a drag every event still sees the pointer first");
        // The release lands on the newest pointer position: the motion before it is applied first.
        burst.push(motion(99));
        burst.push(Event::ButtonRelease(Default::default()));
        assert_eq!(applied(&burst, true), [99]);
        // Real drain_events uses exactly this filter.
        let src = include_str!("events.rs");
        assert!(src.contains("if !(self.drag.is_some() && keeps_motion_burst(&e, self.x.root)) {"));
    }
}
