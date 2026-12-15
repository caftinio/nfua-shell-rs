//! Zero-flicker native X11 MIT-SHM GUI event loop for `nfua-network-rs`.
//!
//! Uses `nfua-common-rs` toolkit modules:
//! - `window_geom` (drift-free outer geometry persistence + zero-flicker pre-paint mapping)
//! - `xcursor::CursorManager` (48px HiDPI desktop-themed cursors)
//! - `clipboard::ClipboardManager` (native X11 CLIPBOARD owner + paste)
//! - `context_menu` (right-click & menubar dropdowns with uncomposited expose repaints)
//! - `dialogs` (native HiDPI confirm, About with strict 90° sharp 3×3 NFUA logo, Shortcuts)

use crate::actions;
use crate::consts as K;
use crate::gate;
use crate::icons::NetIconCache;
use crate::ipconf;
use crate::model;
use crate::nm::NmClient;
use crate::proxy;
use crate::qrcode;
use crate::regdomain;
use crate::render;
use crate::state::{FieldId, HitAction, UiState, ViewMode};
use crate::theme::NetPalette;
use crate::wifi;
use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuOutcome,
};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME,
    XK_RETURN, XK_UP,
};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme::{self, ThemeTarget};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore, ZeroFlickerWindow};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConnectionExt, EventMask, KeyButMask,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const XK_BACKSPACE: u32 = 0xff08;
const XK_F2: u32 = 0xffbf;
const XK_F5: u32 = 0xffc2;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

#[derive(Debug, Clone, Default)]
pub struct WindowRequest {
    pub page: Option<String>,
    pub properties: Option<String>,
    pub details: Option<String>,
    pub import_vpn: Option<String>,
    pub standalone: bool,
    pub shot: Option<PathBuf>,
    pub theme_pin: Option<String>,
}

fn default_logical_size(view: &ViewMode) -> (i32, i32) {
    match view {
        ViewMode::Main { .. } => (920, 580),
        ViewMode::Adapters => (860, 460),
        ViewMode::StatusDialog { .. } => (440, 440),
        ViewMode::DetailsDialog { .. } => (520, 400),
        ViewMode::PropertiesDialog { .. } => (460, 560),
        ViewMode::IpDialog { .. } => (490, 520),
        ViewMode::AdvancedIpDialog { .. } => (560, 540),
        ViewMode::KnownNetworksDialog => (640, 540),
        ViewMode::RegDomainDialog => (560, 480),
        ViewMode::ConfigureDialog { .. } => (460, 320),
        ViewMode::DiagnoseDialog { .. } => (580, 400),
        ViewMode::ResetDialog => (600, 520),
        ViewMode::OverviewDialog => (600, 460),
        ViewMode::KeepDialog => (460, 240),
    }
}

fn geom_key_for(view: &ViewMode) -> &'static str {
    match view {
        ViewMode::Main { .. } => "main",
        ViewMode::Adapters => "adapters",
        ViewMode::StatusDialog { .. } => "status",
        ViewMode::DetailsDialog { .. } => "details",
        ViewMode::PropertiesDialog { .. } => "props",
        ViewMode::IpDialog { fam: 4, .. } => "ip4",
        ViewMode::IpDialog { .. } => "ip6",
        ViewMode::AdvancedIpDialog { fam: 4, .. } => "adv_ip4",
        ViewMode::AdvancedIpDialog { .. } => "adv_ip6",
        ViewMode::KnownNetworksDialog => "known_wifi",
        ViewMode::RegDomainDialog => "regdomain",
        ViewMode::ConfigureDialog { .. } => "configure",
        ViewMode::DiagnoseDialog { .. } => "diagnose",
        ViewMode::ResetDialog => "reset",
        ViewMode::OverviewDialog => "overview",
        ViewMode::KeepDialog => "keep",
    }
}

fn resolve_initial_view(req: &WindowRequest, snap: &model::NetworkSnapshot, start_page: &str) -> ViewMode {
    if let Some(ref key) = req.properties {
        if let Some(p) = model::find_profile(snap, key) {
            return ViewMode::PropertiesDialog {
                profile_path: p.path.clone(),
            };
        }
    }
    if let Some(ref iface) = req.details {
        return ViewMode::StatusDialog {
            iface: iface.clone(),
        };
    }
    if let Some(ref p) = req.page {
        return match p.as_str() {
            "adapters" => ViewMode::Adapters,
            "reset" => ViewMode::ResetDialog,
            other => ViewMode::Main {
                page: other.to_string(),
            },
        };
    }
    if req.import_vpn.is_some() {
        return ViewMode::Main {
            page: "vpn".to_string(),
        };
    }
    ViewMode::Main {
        page: start_page.to_string(),
    }
}

pub fn run_gui(
    req: WindowRequest,
    cfg_path: &Path,
    sock_path: &Path,
    keys: &KeyTable,
) -> i32 {
    shm_surface::configure_glibc_allocator();

    // Single-instance lock & socket unless --standalone or --shot
    let is_isolated = req.standalone || req.shot.is_some();
    let _lock: Option<InstanceLock> = if is_isolated {
        None
    } else {
        match InstanceLock::acquire_app(K::APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                let msg = format!(
                    "SHOW {}",
                    json!({
                        "page": req.page,
                        "properties": req.properties,
                        "details": req.details,
                        "import_vpn": req.import_vpn,
                    })
                );
                return if ipc::hand_over(
                    sock_path,
                    &msg,
                    Duration::from_secs(5),
                    Duration::from_secs(2),
                )
                .is_some()
                {
                    0
                } else {
                    1
                };
            }
            Err(_) => None,
        }
    };

    let mut server: Option<LineServer> = if is_isolated {
        None
    } else {
        LineServer::bind(sock_path).ok().flatten()
    };

    // Read settings
    let mut cfg_map = config::read(cfg_path);
    let eff = keys.effective(&cfg_map);
    let start_page = eff
        .get("start_page")
        .and_then(Value::as_str)
        .unwrap_or("status")
        .to_string();
    let adapters_view = eff
        .get("adapters_view")
        .and_then(Value::as_str)
        .unwrap_or("tiles")
        .to_string();
    let show_hidden = eff
        .get("show_hidden_adapters")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Connect to NetworkManager & read initial snapshot
    let mut nm_client = NmClient::new();
    let snap = model::snapshot(&mut nm_client);
    let gate_why = gate::gate();
    let initial_view = resolve_initial_view(&req, &snap, &start_page);

    let mut st = UiState::new(
        snap,
        gate_why,
        initial_view.clone(),
        start_page,
        adapters_view,
        show_hidden,
    );
    if st.snap.running {
        st.wifi_reg_helper = crate::regdomain::helper_ready(&mut nm_client);
        st.kill_switch = actions::kill_switch_state(&mut nm_client);
    }
    let mut pending_import_vpn = if req.shot.is_none() {
        req.import_vpn.clone()
    } else {
        None
    };

    // Open X11 connection
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: cannot open X11 display: {e}", K::APP);
            return 1;
        }
    };

    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut text = match TextEngine::new(theme::ui_font_family().as_deref()) {
        Some(t) => t,
        None => {
            eprintln!("{}: failed to initialize FreeType/Fontconfig text engine", K::APP);
            return 1;
        }
    };
    let mut icons_cache = NetIconCache::new();
    let mut menu_icons = IconLoader::new();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clipboard = match ClipboardManager::new(&conn) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: clipboard init failed: {e}", K::APP);
            return 1;
        }
    };
    let pkeys = PhysicalKeys::from_connection(&conn);
    // Become XKB-aware so core key events carry the active layout group (state bits 13-14);
    // without it the server folds the group away and the Ukrainian layout typed Latin.
    // An XKB-aware client gets XKB NewKeyboard/Map notifies instead of core MappingNotify.
    let xkb_event = nfua_common_rs::xkb::enable_xkb_text_input(&conn);
    let mut key_text = crate::keytext::KeyText::load(&conn);

    // Theme, font & locale file watchers (honors C1-C6 Modern palettes + Light Mode + live accent + i18n)
    let _ = i18n::reload_active_locale();
    let theme_path = theme::theme_file();
    let fonts_path = theme::fonts_file();
    let locale_path = i18n::locale_file();
    let mut theme_sig = config::signature(&theme_path);
    let mut fonts_sig = config::signature(&fonts_path);
    let mut locale_sig = config::signature(&locale_path);
    // inotify on the theme/font/locale files: zero idle wakeups. Without inotify the loop falls back
    // to checking the files' signatures every 500 ms.
    let mut theme_watch = nfua_common_rs::inotify::FileWatcher::new(&[
        theme_path.clone(),
        fonts_path.clone(),
        locale_path.clone(),
    ])
    .ok();
    let mut pal = NetPalette::resolve(req.theme_pin.as_deref());

    // Window geometry load + zero-flicker creation
    let geom_store = WindowGeomStore::for_app(K::APP).ok();
    let (def_w, def_h) = default_logical_size(&st.view);
    let phys_def_w = (def_w as f32 * scale).round() as u32;
    let phys_def_h = (def_h as f32 * scale).round() as u32;
    let gkey = geom_key_for(&st.view);
    let saved = if is_isolated {
        None
    } else {
        geom_store.as_ref().and_then(|s| s.load(gkey, scale))
    };
    let init_g = saved.unwrap_or(SavedGeom::new(120, 80, phys_def_w, phys_def_h, false, scale));
    let min_w = (360.0 * scale).round() as u32;
    let min_h = (260.0 * scale).round() as u32;
    let (wx, wy, ww, wh) = if req.shot.is_some() {
        (0, 0, phys_def_w, phys_def_h)
    } else {
        window_geom::clamp_client_to_workarea(
            &conn,
            screen_num,
            init_g.x,
            init_g.y,
            init_g.w,
            init_g.h,
            min_w,
            min_h,
        )
    };

    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let win = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        ev_mask,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{}: failed to create X11 window: {e}", K::APP);
            return 1;
        }
    };
    window_geom::set_window_title(&conn, win.window, &render::tr_window_title(&st));
    window_geom::set_wm_class(&conn, win.window, K::APP, K::APP);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    // Paint initial frame BEFORE mapping (zero flash on uncomposited X11!)
    render::render_and_clamp(&mut surf, &mut text, &mut icons_cache, &mut st, &pal, scale);

    if let Some(ref shot_path) = req.shot {
        if let Some(parent) = shot_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let rc = match surf.save_png(shot_path) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{}: shot failed: {e}", K::APP);
                1
            }
        };
        cursors.release(&conn);
        surf.release(&conn);
        let _ = conn.destroy_window(win.window);
        let _ = conn.flush();
        return rc;
    }

    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let term_pipe = term_signal::install();
    let mut running = true;
    let mut dirty = false;
    let mut last_tick = Instant::now();
    let mut last_theme_check = Instant::now();
    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut last_title = render::tr_window_title(&st);

    while running {
        if term_signal::requested() {
            break;
        }
        if let Some(vpn_file) = pending_import_vpn.take() {
            if let Some(ref why) = st.gate {
                st.vpn_status_msg = why.clone();
                dirty = true;
            } else {
                let fname = Path::new(&vpn_file)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(vpn_file.as_str());
                let heading = render::tr_text("Import VPN profile?");
                let body = format!(
                    "Import \"{fname}\" ({vpn_file})?\n\n{}",
                    render::tr_text(
                        "This adds a VPN configuration to NetworkManager with automatic connection disabled."
                    )
                );
                let conf_lbl = render::tr_text("Import");
                let canc_lbl = i18n::tr("Cancel");
                let mut repaint = || {
                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                };
                let proceed = dialogs::show_confirm_dialog(
                    &conn,
                    screen_num,
                    win.window,
                    &mut text,
                    scale,
                    pal.light,
                    &ConfirmOpts {
                        title: &heading,
                        heading: &heading,
                        body: &body,
                        confirm_label: &conf_lbl,
                        cancel_label: canc_lbl,
                        danger: false,
                    },
                    &mut repaint,
                );
                if proceed {
                    match actions::vpn_import_file(&vpn_file) {
                        Ok(msg) => {
                            st.vpn_status_msg = if msg.is_empty() {
                                format!("Imported VPN profile from {fname}.")
                            } else {
                                msg
                            };
                            st.update_snapshot(model::snapshot(&mut nm_client));
                        }
                        Err(e) => st.vpn_status_msg = e,
                    }
                } else {
                    st.vpn_status_msg = "VPN import cancelled.".to_string();
                }
                dirty = true;
            }
        }
        // 1. Poll IPC socket
        if let Some(ref mut srv) = server {
            let mut want_quit = false;
            let mut want_show: Option<Value> = None;
            let mut want_refresh = false;
            let mut setting_updates: Vec<(String, Value)> = Vec::new();
            let snap_running = st.snap.running;
            let is_ro = st.gate.is_some();
            let pending_cnt = if st.pending.is_some() { 1 } else { 0 };
            let win_name = st.current_page_name();

            srv.poll_once(|line, _pid| {
                if line == "QUIT" {
                    want_quit = true;
                    return Some("OK".to_string());
                }
                if let Some(rest) = line.strip_prefix("SHOW") {
                    if let Ok(v) = serde_json::from_str::<Value>(rest.trim()) {
                        want_show = Some(v);
                        return Some("OK".to_string());
                    }
                    return Some("ERR bad request".to_string());
                }
                if let Some(rest) = line.strip_prefix("DO ") {
                    if rest.trim() == "refresh" {
                        want_refresh = true;
                        return Some("OK".to_string());
                    }
                }
                cli::serve_hook(
                    line,
                    keys,
                    || cfg_map.clone(),
                    |k, v| {
                        setting_updates.push((k.to_string(), v));
                        Ok(())
                    },
                    || {
                        let mut m = Map::new();
                        m.insert("windows".into(), json!([win_name]));
                        m.insert("network_manager".into(), json!(snap_running));
                        m.insert("read_only".into(), json!(is_ro));
                        m.insert("pending_changes".into(), json!(pending_cnt));
                        m.insert("painted".into(), json!(true));
                        for (tk, tv) in theme::status_fields(ThemeTarget::Apps) {
                            m.insert(tk, tv);
                        }
                        m
                    },
                )
            });

            if !setting_updates.is_empty() {
                for (k, v) in setting_updates {
                    cfg_map.insert(k.clone(), v.clone());
                    if k == "start_page" {
                        if let Some(s) = v.as_str() {
                            st.start_page = s.to_string();
                        }
                    } else if k == "adapters_view" {
                        if let Some(s) = v.as_str() {
                            st.adapters_view = s.to_string();
                        }
                    } else if k == "show_hidden_adapters" {
                        if let Some(b) = v.as_bool() {
                            st.show_hidden_adapters = b;
                        }
                    }
                }
                let _ = config::atomic_write_json(cfg_path, &cfg_map);
                dirty = true;
            }
            if want_refresh {
                st.update_snapshot(model::snapshot(&mut nm_client));
                if st.snap.running {
                    st.kill_switch = actions::kill_switch_state(&mut nm_client);
                }
                dirty = true;
            }
            if let Some(v) = want_show {
                let r = WindowRequest {
                    page: v.get("page").and_then(Value::as_str).map(String::from),
                    properties: v.get("properties").and_then(Value::as_str).map(String::from),
                    details: v.get("details").and_then(Value::as_str).map(String::from),
                    import_vpn: v.get("import_vpn").and_then(Value::as_str).map(String::from),
                    standalone: false,
                    shot: None,
                    theme_pin: req.theme_pin.clone(),
                };
                st.view = resolve_initial_view(&r, &st.snap, &st.start_page);
                if matches!(&st.view, ViewMode::Main { page } if page == "vpn") && st.snap.running {
                    st.kill_switch = actions::kill_switch_state(&mut nm_client);
                }
                if let Some(vpn_file) = r.import_vpn {
                    pending_import_vpn = Some(vpn_file);
                }
                st.scroll_y = 0;
                st.scroll_dragging = false;
                window_geom::raise_and_activate(&conn, win.root, win.window);
                dirty = true;
            }
            if want_quit {
                break;
            }
        }

        // 2. Drain X11 events (coalescing MotionNotify to eliminate uncomposited hover flicker)
        let mut pending_motion: Option<(i32, i32)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.count == 0 {
                        let _ = surf.present(&conn, win.window, win.gc, win.depth);
                    }
                }
                Event::ConfigureNotify(cn) => {
                    let nw = (cn.width as u32).max(1);
                    let nh = (cn.height as u32).max(1);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surf.ensure_size(&conn, cur_w, cur_h);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == win.wm_protocols
                        && cm.data.as_data32()[0] == win.wm_delete_window
                    {
                        running = false;
                        break;
                    }
                }
                Event::MappingNotify(_) => {
                    key_text = crate::keytext::KeyText::load(&conn);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    key_text = crate::keytext::KeyText::load(&conn);
                }
                Event::SelectionRequest(req_ev) => {
                    clipboard.handle_selection_request(&conn, &req_ev);
                }
                Event::SelectionClear(clr_ev) => {
                    clipboard.handle_selection_clear(&clr_ev);
                }
                Event::MotionNotify(mn) => {
                    pending_motion = Some((mn.event_x as i32, mn.event_y as i32));
                }
                Event::LeaveNotify(_) => {
                    st.mouse_x = -1;
                    st.mouse_y = -1;
                    cursors.set(&conn, win.window, CursorKind::Arrow);
                    dirty = true;
                }
                Event::ButtonRelease(br) => {
                    if br.detail == 1 && st.scroll_dragging {
                        st.scroll_dragging = false;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    let bx = bp.event_x as i32;
                    let by = bp.event_y as i32;
                    st.mouse_x = bx;
                    st.mouse_y = by;

                    // Direct wheel scrolling (no WheelCoalescer::accept so global 3x nfua-scroll speed is preserved)
                    if bp.detail == 4 || bp.detail == 5 {
                        let step = (36.0 * scale).round() as i32;
                        if bp.detail == 4 {
                            st.scroll_by(-step);
                        } else {
                            st.scroll_by(step);
                        }
                        dirty = true;
                        continue;
                    }

                    // Left click
                    if bp.detail == 1 {
                        // Smooth scrollbar thumb drag / track jump
                        if let Some(sb) = st.vscroll {
                            if let Some((grab, jumped)) = sb.on_press(bx, by) {
                                st.scroll_dragging = true;
                                st.scroll_grab_offset = grab;
                                if let Some(ns) = jumped {
                                    st.scroll_y = ns;
                                }
                                dirty = true;
                                continue;
                            }
                        }

                        let act = st.hit_at(bx, by).map(|h| h.action.clone());
                        if let Some(action) = act {
                            let should_quit = handle_action(
                                action,
                                &conn,
                                screen_num,
                                &win,
                                &mut surf,
                                &mut text,
                                &mut icons_cache,
                                &mut menu_icons,
                                &mut clipboard,
                                &mut nm_client,
                                &mut st,
                                &pal,
                                scale,
                                &mut cfg_map,
                                cfg_path,
                            );
                            if should_quit {
                                running = false;
                                break;
                            }
                            dirty = true;
                        } else if st.focused_field.is_some() {
                            st.focused_field = None;
                            dirty = true;
                        }
                    } else if bp.detail == 3 && st.view == ViewMode::Adapters {
                        // Right-click context menu on Network Connections adapter
                        if let Some(HitAction::AdapterSelect(iface)) =
                            st.hit_at(bx, by).map(|h| h.action.clone())
                        {
                            st.adapter_selected_iface = Some(iface.clone());
                            render::render_and_clamp(&mut surf, &mut text, &mut icons_cache, &mut st, &pal, scale);
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            open_adapter_context_menu(
                                &conn,
                                screen_num,
                                &win,
                                &mut surf,
                                &mut text,
                                &mut icons_cache,
                                &mut menu_icons,
                                &mut clipboard,
                                &mut nm_client,
                                &mut st,
                                &pal,
                                scale,
                                &iface,
                                bp.root_x as i32,
                                bp.root_y as i32,
                            );
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let sym = pkeys.shifted_keysym(kp.detail, shift);
                    let g0 = pkeys.group0_keysym(kp.detail);
                    let typed = key_text.typed_char(kp.detail, u16::from(kp.state));

                    if handle_key(
                        sym,
                        g0,
                        typed,
                        ctrl,
                        &conn,
                        win.window,
                        &mut clipboard,
                        &mut nm_client,
                        &mut st,
                        scale,
                    ) {
                        running = false;
                        break;
                    }
                    dirty = true;
                }
                _ => {}
            }
        }

        if let Some((mx, my)) = pending_motion {
            if mx != st.mouse_x || my != st.mouse_y {
                st.mouse_x = mx;
                st.mouse_y = my;
                if st.scroll_dragging {
                    if let Some(sb) = st.vscroll {
                        st.scroll_y = sb.drag_scroll(my, st.scroll_grab_offset);
                    }
                    cursors.set(&conn, win.window, CursorKind::Arrow);
                } else {
                    let want_cursor = st
                        .hit_at(mx, my)
                        .map(|h| h.cursor)
                        .unwrap_or(CursorKind::Arrow);
                    cursors.set(&conn, win.window, want_cursor);
                }
                dirty = true;
            }
        }

        // 3. Periodic 1-second tick (Status live counters + Keep countdown)
        let now = Instant::now();
        if now.duration_since(last_tick) >= Duration::from_secs(1) {
            last_tick = now;
            if matches!(st.view, ViewMode::StatusDialog { .. }) {
                dirty = true;
            }
            if st.view == ViewMode::KeepDialog {
                if st.keep_left_secs <= 1 {
                    if let Some(mut pend) = st.pending.take() {
                        let _ = actions::revert(&mut nm_client, &mut pend);
                    }
                    st.update_snapshot(model::snapshot(&mut nm_client));
                    if !st.pop_view() {
                        st.view = ViewMode::Main {
                            page: st.start_page.clone(),
                        };
                    }
                } else {
                    st.keep_left_secs -= 1;
                }
                dirty = true;
            }
        }

        // 4. Live theme / font smoothing / locale reload (inotify, or a 500 ms fallback check)
        let theme_due = match theme_watch.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => now.duration_since(last_theme_check) >= Duration::from_millis(500),
        };
        if theme_due {
            last_theme_check = now;
            let tsig = config::signature(&theme_path);
            let fsig = config::signature(&fonts_path);
            let lsig = config::signature(&locale_path);
            if tsig != theme_sig {
                theme_sig = tsig;
                pal = NetPalette::resolve(req.theme_pin.as_deref());
                icons_cache.clear();
                dirty = true;
            }
            if fsig != fonts_sig {
                fonts_sig = fsig;
                text.reload_smoothing();
                dirty = true;
            }
            if lsig != locale_sig {
                locale_sig = lsig;
                let _ = i18n::reload_active_locale();
                dirty = true;
            }
        }

        if !running {
            break;
        }

        if dirty {
            let new_title = render::tr_window_title(&st);
            if new_title != last_title {
                window_geom::set_window_title(&conn, win.window, &new_title);
                last_title = new_title;
            }
            render::render_and_clamp(&mut surf, &mut text, &mut icons_cache, &mut st, &pal, scale);
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            dirty = false;
        }

        if !running {
            break;
        }

        // 5. Wait cleanly with poll(2) on X11 fd + IPC listener/client fds + inotify + the
        // signal pipe. Idle = no timeout at all; only live dialogs need the 1 s tick.
        let _ = conn.flush();
        let mut fds = vec![libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(ref w) = theme_watch {
            fds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(fd) = term_pipe {
            fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = server {
            fds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                fds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        let wants_tick = matches!(st.view, ViewMode::StatusDialog { .. } | ViewMode::KeepDialog);
        let timeout = poll_timeout_ms(
            wants_tick,
            last_tick.elapsed(),
            theme_watch.is_none(),
            last_theme_check.elapsed(),
        );
        // SAFETY: `fds` is a live Vec of initialised pollfd structs for the whole call.
        unsafe {
            libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout);
        }
    }

    // Revert any unanswered KeepDialog change safely on exit!
    if let Some(mut pend) = st.pending.take() {
        if pend.needs_answer() {
            let _ = actions::revert(&mut nm_client, &mut pend);
        }
    }

    // Save outer window geometry on close
    if !req.standalone {
        if let Some(ref store) = geom_store {
            if let Some((ox, oy, ow, oh)) =
                window_geom::query_outer_geometry(&conn, win.root, win.window)
            {
                let _ = store.save(gkey, SavedGeom::new(ox, oy, ow, oh, false, scale));
            }
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    0
}

/// poll(2) timeout for the main loop: `-1` (sleep until an event) when nothing is timed,
/// else the milliseconds until the next 1 s dialog tick / 500 ms theme fallback check.
fn poll_timeout_ms(
    wants_tick: bool,
    since_tick: Duration,
    theme_fallback: bool,
    since_theme: Duration,
) -> i32 {
    let left = |period: Duration, since: Duration| -> i32 {
        period.saturating_sub(since).as_millis().clamp(1, period.as_millis()) as i32
    };
    let mut t = -1;
    if wants_tick {
        t = left(Duration::from_secs(1), since_tick);
    }
    if theme_fallback {
        let th = left(Duration::from_millis(500), since_theme);
        t = if t < 0 { th } else { t.min(th) };
    }
    t
}

/// SIGTERM / SIGINT → leave the main loop cleanly (an unanswered keep-or-revert change is
/// reverted, the window geometry saved). A self-pipe wakes the idle poll(2) without a timeout.
mod term_signal {
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    static REQUESTED: AtomicBool = AtomicBool::new(false);
    static WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn on_term(_sig: libc::c_int) {
        REQUESTED.store(true, Ordering::SeqCst);
        let fd = WRITE_FD.load(Ordering::SeqCst);
        if fd >= 0 {
            let b = 1u8;
            // SAFETY: write(2) is async-signal-safe; the pipe is non-blocking.
            unsafe {
                libc::write(fd, (&b as *const u8).cast(), 1);
            }
        }
    }

    /// Install the handlers once; returns the pipe's read end for poll(2).
    pub fn install() -> Option<i32> {
        let mut p = [-1i32; 2];
        // SAFETY: `p` is a valid 2-int buffer.
        if unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return None;
        }
        WRITE_FD.store(p[1], Ordering::SeqCst);
        for sig in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: zeroed sigaction + a plain extern "C" handler is a valid disposition.
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = on_term as extern "C" fn(libc::c_int) as usize;
                libc::sigemptyset(&mut sa.sa_mask);
                libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
        }
        Some(p[0])
    }

    pub fn requested() -> bool {
        REQUESTED.load(Ordering::SeqCst)
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_action(
    action: HitAction,
    conn: &RustConnection,
    screen_num: usize,
    win: &ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    menu_icons: &mut IconLoader,
    clipboard: &mut ClipboardManager,
    nm_client: &mut NmClient,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    cfg_map: &mut Map<String, Value>,
    cfg_path: &Path,
) -> bool {
    match action {
        HitAction::CloseWindow => return true,
        HitAction::ReturnView => {
            if !st.pop_view() {
                return true;
            }
        }
        HitAction::NavPage(page) => {
            if page == "wifi" {
                if let Some(d) = st.snap.devices.iter().find(|d| d.kind == "wifi") {
                    let _ = nm_client.request_scan(&d.path);
                }
            } else if page == "vpn" && st.snap.running {
                st.kill_switch = actions::kill_switch_state(nm_client);
            }
            st.view = ViewMode::Main { page };
            st.scroll_y = 0;
            st.focused_field = None;
            st.eth_detail_iface = None;
        }
        HitAction::FocusField(fid) => {
            if st.focused_field == Some(FieldId::IpAddr) && fid != FieldId::IpAddr {
                if let Some(ref mut ie) = st.ip_edit {
                    if !ie.addr_text.trim().is_empty() && ie.mask_text.trim().is_empty() {
                        if ie.fam == 4 {
                            ie.mask_text = ipconf::classful_mask(&ie.addr_text).to_string();
                        } else {
                            ie.mask_text = "64".to_string();
                        }
                    }
                }
            }
            st.focused_field = Some(fid);
        }
        HitAction::OpenPrimaryProps => {
            if let Some(d) = model::primary_device(&st.snap) {
                if let Some(pp) = model::profile_for_device(&st.snap, d) {
                    st.init_props_edit(&pp);
                    st.push_view(ViewMode::PropertiesDialog { profile_path: pp });
                }
            }
        }
        HitAction::CopyLocalIp => {
            let ip = model::local_ip(&st.snap);
            if !ip.is_empty() {
                clipboard.set_text(conn, win.window, ip.clone());
                st.ip_copied_note = format!("Copied {ip}");
            }
        }
        HitAction::OpenAdapters => {
            st.push_view(ViewMode::Adapters);
        }
        HitAction::OpenOverview => {
            st.push_view(ViewMode::OverviewDialog);
        }
        HitAction::OpenDiagnosePrimary => {
            if let Some(d) = model::primary_device(&st.snap).cloned() {
                st.run_diagnose_sync(&d.iface);
                st.push_view(ViewMode::DiagnoseDialog { iface: d.iface });
            } else {
                st.toast_msg = "No network connection is in use to check.".to_string();
            }
        }
        HitAction::OpenReset => {
            st.reset_word.clear();
            st.push_view(ViewMode::ResetDialog);
        }
        HitAction::UsbTetherConnect(iface) => {
            match actions::usb_tether_connect(&iface) {
                Ok(()) => {
                    st.toast_msg = format!("Connecting to {iface}…");
                    st.update_snapshot(model::snapshot(nm_client));
                }
                Err(e) => st.toast_msg = e.message,
            }
        }
        HitAction::UsbTetherDisconnect(iface) => {
            match actions::usb_tether_disconnect(&iface) {
                Ok(()) => {
                    st.toast_msg = format!("Disconnected {iface}.");
                    st.update_snapshot(model::snapshot(nm_client));
                }
                Err(e) => st.toast_msg = e.message,
            }
        }
        HitAction::UsbTrustIPhone => {
            match actions::usb_trust_iphone() {
                Ok(msg) => {
                    st.toast_msg = msg;
                    st.update_snapshot(model::snapshot(nm_client));
                }
                Err(e) => st.toast_msg = e.message,
            }
        }
        HitAction::EthSelect(iface) => {
            st.eth_detail_iface = Some(iface);
            st.scroll_y = 0;
        }
        HitAction::EthBack => {
            st.eth_detail_iface = None;
            st.scroll_y = 0;
        }
        HitAction::EthToggleMetered(iface) => {
            if let Some(d) = model::find_device(&st.snap, &iface).cloned() {
                if let Some(pp) = model::profile_for_device(&st.snap, &d) {
                    let was = model::find_profile(&st.snap, &pp)
                        .map(|p| matches!(p.metered, K::METERED_YES | K::METERED_GUESS_YES))
                        .unwrap_or(false);
                    match actions::set_metered(nm_client, &pp, !was) {
                        Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                        Err(e) => st.toast_msg = e.message,
                    }
                }
            }
        }
        HitAction::EthEditIp(pp, fam) => {
            st.init_ip_edit(&pp, fam);
            st.push_view(ViewMode::IpDialog {
                profile_path: pp,
                fam,
            });
        }
        HitAction::EthCopyProps(iface) => {
            if let Some(d) = model::find_device(&st.snap, &iface) {
                clipboard.set_text(conn, win.window, model::adapter_properties(d));
                st.toast_msg = "Properties copied to clipboard.".to_string();
            }
        }
        HitAction::EthCopyIp(iface) => {
            if let Some(d) = model::find_device(&st.snap, &iface) {
                let ip = model::device_ip(d);
                if !ip.is_empty() {
                    clipboard.set_text(conn, win.window, ip.clone());
                    st.toast_msg = format!("Copied {ip}");
                }
            }
        }
        HitAction::EthAdvancedProps(pp) => {
            st.init_props_edit(&pp);
            st.push_view(ViewMode::PropertiesDialog { profile_path: pp });
        }
        HitAction::WifiToggleSwitch => {
            let on = !st.snap.wireless.enabled;
            let (tier, why) = actions::radio_tier(&st.snap, "WirelessEnabled", on);
            let proceed = confirm_if_needed(
                conn, screen_num, win, surf, text, icons_cache, st, pal, scale, tier,
                "Turn Wi-Fi off?", &why, "Turn off",
            );
            if proceed {
                match actions::set_radio(nm_client, "WirelessEnabled", on) {
                    Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                    Err(e) => st.toast_msg = e.message,
                }
            }
        }
        HitAction::WifiSelectRow(ssid) => {
            if st.wifi_expanded_ssid.as_deref() == Some(ssid.as_str()) {
                st.wifi_expanded_ssid = None;
            } else {
                st.wifi_expanded_ssid = Some(ssid);
                st.wifi_key_input.clear();
                st.wifi_error.clear();
            }
        }
        HitAction::WifiToggleAutoConnect => {
            st.wifi_auto_connect = !st.wifi_auto_connect;
        }
        HitAction::WifiToggleShowKey => {
            st.wifi_show_key = !st.wifi_show_key;
        }
        HitAction::WifiConnect(ssid) => {
            st.wifi_error.clear();
            if let Some(d) = st.snap.devices.iter().find(|d| d.kind == "wifi").cloned() {
                if let Some(net) = d.networks.iter().find(|n| n.ssid == ssid).cloned() {
                    let key_arg = if net.saved.is_some() {
                        ""
                    } else {
                        st.wifi_key_input.as_str()
                    };
                    match actions::wifi_connect(
                        nm_client,
                        &st.snap,
                        &d.path,
                        &ssid,
                        &net.security,
                        key_arg,
                        st.wifi_auto_connect,
                        false,
                        Some(&net.path),
                    ) {
                        Ok(_) => {
                            st.wifi_key_input.clear();
                            st.wifi_expanded_ssid = None;
                            st.toast_msg = format!("Connecting to {ssid}…");
                            st.update_snapshot(model::snapshot(nm_client));
                        }
                        Err(e) => st.wifi_error = e.message,
                    }
                }
            }
        }
        HitAction::WifiDisconnect(dev_path) => {
            match actions::disconnect(nm_client, &st.snap, &dev_path) {
                Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                Err(e) => st.toast_msg = e.message,
            }
        }
        HitAction::WifiHiddenConnect => {
            st.wifi_error.clear();
            if let Some(d) = st.snap.devices.iter().find(|d| d.kind == "wifi").cloned() {
                let sec = wifi::HIDDEN_SECURITY
                    .get(st.wifi_hidden_sec_idx)
                    .map(|(k, _)| *k)
                    .unwrap_or("wpa-psk");
                let ssid = st.wifi_hidden_ssid.trim().to_string();
                let key = st.wifi_key_input.clone();
                match actions::wifi_connect(
                    nm_client,
                    &st.snap,
                    &d.path,
                    &ssid,
                    sec,
                    &key,
                    st.wifi_auto_connect,
                    true,
                    None,
                ) {
                    Ok(_) => {
                        st.wifi_hidden_ssid.clear();
                        st.wifi_key_input.clear();
                        st.wifi_expanded_ssid = None;
                        st.toast_msg = format!("Connecting to hidden network {ssid}…");
                        st.update_snapshot(model::snapshot(nm_client));
                    }
                    Err(e) => st.wifi_error = e.message,
                }
            } else {
                st.wifi_error = "No Wi-Fi adapter found.".to_string();
            }
        }
        HitAction::WifiCycleHiddenSec => {
            st.wifi_hidden_sec_idx = (st.wifi_hidden_sec_idx + 1) % wifi::HIDDEN_SECURITY.len();
            st.wifi_error.clear();
        }
        HitAction::WifiCyclePowersave => {
            if let Some(d) = st.snap.devices.iter().find(|d| d.kind == "wifi") {
                if let Some(cp) = d.connection.as_deref() {
                    if let Some(p) = model::find_profile(&st.snap, cp) {
                        let next = match p.powersave {
                            wifi::PS_DEFAULT => wifi::PS_ENABLE,
                            wifi::PS_ENABLE => wifi::PS_DISABLE,
                            wifi::PS_DISABLE => wifi::PS_IGNORE,
                            _ => wifi::PS_DEFAULT,
                        };
                        match actions::set_wifi_powersave(nm_client, &p.path, next) {
                            Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                            Err(e) => st.toast_msg = e.message,
                        }
                    }
                }
            }
        }
        HitAction::WifiOpenHardware => {
            if let Some(d) = st.snap.devices.iter().find(|d| d.kind == "wifi").cloned() {
                st.status_started = Instant::now();
                st.push_view(ViewMode::StatusDialog { iface: d.iface });
            }
        }
        HitAction::WifiOpenKnown => {
            st.known_qr_err.clear();
            st.push_view(ViewMode::KnownNetworksDialog);
        }
        HitAction::WifiOpenRegDomain => {
            if let Some(c) = st.wifi_reg.as_ref().and_then(|r| r.country.as_deref()) {
                if regdomain::COUNTRIES.iter().any(|(k, _)| *k == c) {
                    st.wifi_reg_selected = c.to_string();
                }
            }
            st.push_view(ViewMode::RegDomainDialog);
        }
        HitAction::RegDomainSelect(code) => {
            st.wifi_reg_selected = code;
        }
        HitAction::RegDomainApply => {
            match regdomain::set_country(nm_client, &st.wifi_reg_selected) {
                Ok(()) => {
                    st.wifi_reg = Some(regdomain::read());
                    st.toast_msg = format!(
                        "Wi-Fi country set to {} ({}).",
                        regdomain::country_name(Some(&st.wifi_reg_selected)),
                        st.wifi_reg_selected
                    );
                    st.pop_view();
                }
                Err(e) => st.toast_msg = e.message,
            }
        }
        HitAction::KnownToggleAuto(pp) => {
            let cur = model::find_profile(&st.snap, &pp)
                .map(|p| p.autoconnect)
                .unwrap_or(false);
            match actions::set_profile_autoconnect(nm_client, &pp, !cur) {
                Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                Err(e) => st.known_qr_err = e.message,
            }
        }
        HitAction::KnownShowQr(pp) => {
            st.known_qr_err.clear();
            st.known_selected_path = Some(pp.clone());
            match actions::wifi_password(nm_client, &pp) {
                Ok(info) => match qrcode::encode(&info.qr_payload) {
                    Ok(mat) => {
                        st.known_qr_info = Some(info);
                        st.known_qr_matrix = Some(mat);
                    }
                    Err(e) => {
                        st.known_qr_info = None;
                        st.known_qr_matrix = None;
                        st.known_qr_err = e;
                    }
                },
                Err(e) => {
                    st.known_qr_info = None;
                    st.known_qr_matrix = None;
                    st.known_qr_err = e.message;
                }
            }
        }
        HitAction::KnownCopyPw => {
            if let Some(ref info) = st.known_qr_info {
                if !info.password.is_empty() {
                    clipboard.set_secret_text(conn, win.window, info.password.clone());
                    st.toast_msg = format!("Copied password for \"{}\".", info.ssid);
                }
            }
        }
        HitAction::KnownForget(pp) => {
            let name = model::find_profile(&st.snap, &pp)
                .map(|p| p.id.clone())
                .unwrap_or_else(|| "network".to_string());
            if confirm_if_needed(
                conn,
                screen_num,
                win,
                surf,
                text,
                icons_cache,
                st,
                pal,
                scale,
                "yellow",
                &format!("Forget \"{name}\"?"),
                "This deletes the saved Wi-Fi profile and its password from this computer.",
                "Forget",
            ) {
                match actions::forget_profile(nm_client, &pp) {
                    Ok(()) => {
                        if st.known_selected_path.as_deref() == Some(pp.as_str()) {
                            st.known_selected_path = None;
                            st.known_qr_info = None;
                            st.known_qr_matrix = None;
                        }
                        st.update_snapshot(model::snapshot(nm_client));
                    }
                    Err(e) => st.known_qr_err = e.message,
                }
            }
        }
        HitAction::AirplaneToggleMain => {
            let on = !actions::airplane_on(&st.snap);
            let (tier, why) = if on {
                actions::airplane_tier(&st.snap)
            } else {
                ("none", String::new())
            };
            if confirm_if_needed(
                conn, screen_num, win, surf, text, icons_cache, st, pal, scale, tier,
                "Turn on airplane mode?", &why, "Turn on",
            ) {
                match actions::set_airplane(nm_client, on) {
                    Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                    Err(e) => st.toast_msg = e.message,
                }
            }
        }
        HitAction::AirplaneToggleWifi => {
            let on = !st.snap.wireless.enabled;
            let (tier, why) = actions::radio_tier(&st.snap, "WirelessEnabled", on);
            if confirm_if_needed(
                conn, screen_num, win, surf, text, icons_cache, st, pal, scale, tier,
                "Turn off Wi-Fi?", &why, "Turn off",
            ) {
                match actions::set_radio(nm_client, "WirelessEnabled", on) {
                    Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                    Err(e) => st.toast_msg = e.message,
                }
            }
        }
        HitAction::AirplaneToggleWwan => {
            let on = !st.snap.wwan.enabled;
            let (tier, why) = actions::radio_tier(&st.snap, "WwanEnabled", on);
            if confirm_if_needed(
                conn, screen_num, win, surf, text, icons_cache, st, pal, scale, tier,
                "Turn off mobile broadband?", &why, "Turn off",
            ) {
                match actions::set_radio(nm_client, "WwanEnabled", on) {
                    Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                    Err(e) => st.toast_msg = e.message,
                }
            }
        }
        HitAction::HotspotToggle => {
            st.hotspot_err.clear();
            let hs = st.hotspot_state.clone();
            if hs.on {
                match actions::hotspot_off(nm_client, &st.snap) {
                    Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                    Err(e) => st.toast_msg = e.message,
                }
            } else {
                let (tier, why) = actions::hotspot_tier(&st.snap);
                if confirm_if_needed(
                    conn, screen_num, win, surf, text, icons_cache, st, pal, scale, tier,
                    "Turn on mobile hotspot?", &why, "Turn on",
                ) {
                    if hs.profile.is_none() {
                        let name = if st.hotspot_ssid_input.trim().is_empty() {
                            "NFUA-Hotspot".to_string()
                        } else {
                            st.hotspot_ssid_input.trim().to_string()
                        };
                        let pw = if st.hotspot_pw_input.trim().is_empty() {
                            wifi::random_password(12)
                        } else {
                            st.hotspot_pw_input.clone()
                        };
                        let band = wifi::BANDS
                            .get(st.hotspot_band_idx)
                            .map(|(k, _)| *k)
                            .unwrap_or("");
                        match actions::hotspot_save(nm_client, &st.snap, &name, &pw, band) {
                            Ok(_) => {
                                st.hotspot_pw_cached = pw;
                                st.update_snapshot(model::snapshot(nm_client));
                            }
                            Err(e) => {
                                st.toast_msg = e.message;
                                return false;
                            }
                        }
                    }
                    match actions::hotspot_on(nm_client, &st.snap, actions::KEEP_SECONDS) {
                        Ok(Some(pend)) => {
                            st.update_snapshot(model::snapshot(nm_client));
                            st.pending = Some(pend);
                            st.keep_left_secs = actions::KEEP_SECONDS;
                            st.push_view(ViewMode::KeepDialog);
                        }
                        Ok(None) => st.update_snapshot(model::snapshot(nm_client)),
                        Err(e) => st.toast_msg = e.message,
                    }
                }
            }
        }
        HitAction::HotspotToggleShowPw => {
            st.hotspot_show_pw = !st.hotspot_show_pw;
            if st.hotspot_show_pw && st.hotspot_pw_cached.is_empty() && st.gate.is_none() {
                st.hotspot_pw_cached = actions::hotspot_password(nm_client, &st.snap);
            }
        }
        HitAction::HotspotEditToggle => {
            st.hotspot_editing = !st.hotspot_editing;
            st.hotspot_err.clear();
            if st.hotspot_editing {
                if let Some(ref prof) = st.hotspot_state.profile {
                    if let Some(ref ssid) = prof.ssid {
                        st.hotspot_ssid_input = ssid.clone();
                    }
                    st.hotspot_band_idx = wifi::BANDS
                        .iter()
                        .position(|(k, _)| *k == prof.band.as_str())
                        .unwrap_or(0);
                } else if st.hotspot_pw_input.is_empty() {
                    st.hotspot_pw_input = wifi::random_password(12);
                }
            }
        }
        HitAction::HotspotCycleBand => {
            st.hotspot_band_idx = (st.hotspot_band_idx + 1) % wifi::BANDS.len();
        }
        HitAction::HotspotGenPw => {
            st.hotspot_pw_input = wifi::random_password(12);
            st.hotspot_err.clear();
        }
        HitAction::HotspotSave => {
            st.hotspot_err.clear();
            let band = wifi::BANDS
                .get(st.hotspot_band_idx)
                .map(|(k, _)| *k)
                .unwrap_or("");
            let name = st.hotspot_ssid_input.trim().to_string();
            let pw = st.hotspot_pw_input.clone();
            match actions::hotspot_save(nm_client, &st.snap, &name, &pw, band) {
                Ok(_) => {
                    if !pw.is_empty() {
                        st.hotspot_pw_cached = pw;
                    }
                    st.hotspot_pw_input.clear();
                    st.hotspot_editing = false;
                    st.toast_msg = format!("Hotspot \"{name}\" saved.");
                    st.update_snapshot(model::snapshot(nm_client));
                }
                Err(e) => st.hotspot_err = e.message,
            }
        }
        HitAction::VpnSelect(uuid) => {
            st.vpn_selected_uuid = Some(uuid);
        }
        HitAction::VpnToggleConnect(pp) => {
            let active = model::find_profile(&st.snap, &pp).and_then(|p| p.active.clone());
            let res = if let Some(ac) = active {
                nm_client.deactivate(&ac).map(|_| ())
            } else {
                actions::connect(nm_client, &pp, K::NO_PATH).map(|_| ())
            };
            match res {
                Ok(()) => {
                    st.update_snapshot(model::snapshot(nm_client));
                    if st.snap.running {
                        st.kill_switch = actions::kill_switch_state(nm_client);
                    }
                }
                Err(e) => st.vpn_status_msg = e.message,
            }
        }
        HitAction::VpnOpenProps(pp) => {
            st.init_props_edit(&pp);
            st.push_view(ViewMode::PropertiesDialog { profile_path: pp });
        }
        HitAction::VpnRemove(pp) => {
            if confirm_if_needed(
                conn, screen_num, win, surf, text, icons_cache, st, pal, scale, "yellow",
                "Remove VPN connection?", "This deletes the saved VPN connection profile.", "Remove",
            ) {
                match actions::forget_profile(nm_client, &pp) {
                    Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                    Err(e) => st.vpn_status_msg = e.message,
                }
            }
        }
        HitAction::VpnToggleAutoConnect(pp) => {
            let cur = model::find_profile(&st.snap, &pp)
                .map(|p| p.autoconnect)
                .unwrap_or(false);
            match actions::set_profile_autoconnect(nm_client, &pp, !cur) {
                Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                Err(e) => st.vpn_status_msg = e.message,
            }
        }
        HitAction::VpnToggleDnsLeak(pp) => {
            let cur = model::find_profile(&st.snap, &pp)
                .map(|p| p.dns_leak)
                .unwrap_or(false);
            match actions::set_vpn_dns_leak(nm_client, &st.snap, &pp, !cur) {
                Ok(outcome) => {
                    let state_word = if !cur { "enabled" } else { "disabled" };
                    st.vpn_status_msg = match outcome {
                        actions::VpnDnsApplyOutcome::Reapplied => {
                            format!("DNS leak protection {state_word} and applied live.")
                        }
                        actions::VpnDnsApplyOutcome::NeedsReconnect => {
                            format!("DNS leak protection {state_word}. Reconnect VPN to apply.")
                        }
                        actions::VpnDnsApplyOutcome::SavedInactive => {
                            format!("DNS leak protection {state_word}.")
                        }
                    };
                    st.update_snapshot(model::snapshot(nm_client));
                }
                Err(e) => st.vpn_status_msg = e.message,
            }
        }
        HitAction::VpnToggleAllowLan(pp) => {
            let cur = model::find_profile(&st.snap, &pp)
                .map(|p| p.allow_lan)
                .unwrap_or(false);
            let want_allow_lan = !cur;
            match actions::set_vpn_allow_lan(nm_client, &pp, want_allow_lan) {
                Ok(()) => {
                    st.update_snapshot(model::snapshot(nm_client));
                    if st.kill_switch.active {
                        let sel_prof = model::find_profile(&st.snap, &pp).cloned();
                        match actions::set_vpn_kill_switch(
                            nm_client,
                            true,
                            sel_prof.as_ref(),
                            want_allow_lan,
                        ) {
                            Ok(ks) => {
                                st.kill_switch = ks;
                                st.vpn_status_msg = format!(
                                    "Local network access {} and Kill Switch rules updated.",
                                    if want_allow_lan { "allowed" } else { "blocked" }
                                );
                            }
                            Err(e) => {
                                st.kill_switch = actions::kill_switch_state(nm_client);
                                st.vpn_status_msg = format!(
                                    "Local network setting saved, but Kill Switch update failed: {}",
                                    e.message
                                );
                            }
                        }
                    } else {
                        st.vpn_status_msg = format!(
                            "Local network access {}.",
                            if want_allow_lan { "allowed" } else { "blocked" }
                        );
                    }
                }
                Err(e) => st.vpn_status_msg = e.message,
            }
        }
        HitAction::VpnToggleKillSwitch => {
            let want = !st.kill_switch.active;
            let proceed = if want {
                confirm_if_needed(
                    conn,
                    screen_num,
                    win,
                    surf,
                    text,
                    icons_cache,
                    st,
                    pal,
                    scale,
                    "yellow",
                    "Turn on VPN Kill Switch?",
                    "While the Kill Switch is active, all outgoing Internet traffic outside the VPN tunnel is blocked by NFUA Firewall.",
                    "Turn on",
                )
            } else {
                true
            };
            if proceed {
                let sel_prof = st
                    .vpn_selected_uuid
                    .as_deref()
                    .and_then(|u| st.snap.profiles.iter().find(|p| p.uuid == u))
                    .cloned();
                let allow_lan = sel_prof.as_ref().map(|p| p.allow_lan).unwrap_or(false);
                match actions::set_vpn_kill_switch(nm_client, want, sel_prof.as_ref(), allow_lan) {
                    Ok(ks) => {
                        st.kill_switch = ks;
                        st.vpn_status_msg = if want {
                            "VPN Kill Switch enabled.".to_string()
                        } else {
                            "VPN Kill Switch disabled.".to_string()
                        };
                    }
                    Err(e) => st.vpn_status_msg = e.message,
                }
            }
        }
        HitAction::VpnAddHint => {
            if let Some(path) = pick_vpn_file() {
                match actions::vpn_import_file(&path) {
                    Ok(msg) => {
                        st.vpn_status_msg = if msg.is_empty() {
                            format!("Imported VPN profile from {path}.")
                        } else {
                            msg
                        };
                        st.update_snapshot(model::snapshot(nm_client));
                    }
                    Err(e) => st.vpn_status_msg = e,
                }
            }
        }
        HitAction::ProxyToggleAuto => {
            st.proxy_ui.auto_on = !st.proxy_ui.auto_on;
            if st.proxy_ui.auto_on {
                st.proxy_ui.manual_on = false;
            }
        }
        HitAction::ProxyToggleManual => {
            st.proxy_ui.manual_on = !st.proxy_ui.manual_on;
            if st.proxy_ui.manual_on {
                st.proxy_ui.auto_on = false;
            }
        }
        HitAction::ProxyToggleLocal => {
            st.proxy_ui.bypass_local = !st.proxy_ui.bypass_local;
        }
        HitAction::ProxySave => {
            let cfg = st.proxy_ui.to_config();
            let probs = proxy::check(&cfg, Some(&st.proxy_ui.port));
            st.proxy_ui.script_err = probs
                .iter()
                .find(|(f, _)| f == "script")
                .map(|(_, t)| t.clone())
                .unwrap_or_default();
            st.proxy_ui.host_err = probs
                .iter()
                .filter(|(f, _)| f == "host" || f == "port")
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            st.proxy_ui.bypass_err = probs
                .iter()
                .filter(|(f, _)| f.starts_with("bypass"))
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            if probs.is_empty() {
                let tier = if cfg.mode != "none" { "yellow" } else { "none" };
                if confirm_if_needed(
                    conn,
                    screen_num,
                    win,
                    surf,
                    text,
                    icons_cache,
                    st,
                    pal,
                    scale,
                    tier,
                    "Use this proxy?",
                    "A wrong proxy stops web pages and downloads from working until it is fixed here. The previous settings are saved and can be restored.",
                    "Save",
                ) {
                    match proxy::write(&cfg) {
                        Ok(_) => {
                            st.proxy_ui.status_msg =
                                "Saved. Sign out and in again so every program uses it.".to_string();
                            st.proxy_ui.has_backup = !proxy::backups().is_empty();
                        }
                        Err(e) => st.proxy_ui.status_msg = e,
                    }
                }
            }
        }
        HitAction::ProxyUndo => {
            if let Some((bpath, _)) = proxy::backups().first() {
                match proxy::undo(bpath) {
                    Ok(()) => {
                        let cfg = proxy::read();
                        st.proxy_ui = crate::state::ProxyUiState::from_config(&cfg);
                        st.proxy_ui.status_msg = "The previous proxy settings are back.".to_string();
                    }
                    Err(e) => st.proxy_ui.status_msg = e,
                }
            }
        }
        HitAction::AdapterSelect(iface) => {
            let now = Instant::now();
            let double = st
                .last_click_iface
                .as_ref()
                .map(|(prev, t)| prev == &iface && now.duration_since(*t) < Duration::from_millis(450))
                .unwrap_or(false);
            st.adapter_selected_iface = Some(iface.clone());
            st.last_click_iface = Some((iface.clone(), now));
            if double {
                st.status_started = Instant::now();
                st.push_view(ViewMode::StatusDialog { iface });
            }
        }
        HitAction::AdapterToolDisable => {
            if let Some(iface) = st.adapter_selected_iface.clone() {
                toggle_device_enabled(
                    conn, screen_num, win, surf, text, icons_cache, nm_client, st, pal, scale,
                    &iface,
                );
            }
        }
        HitAction::AdapterToolDiagnose => {
            if let Some(iface) = st.adapter_selected_iface.clone() {
                st.run_diagnose_sync(&iface);
                st.push_view(ViewMode::DiagnoseDialog { iface });
            }
        }
        HitAction::AdapterToolRename => {
            if st.gate.is_none() {
                if let Some(iface) = st.adapter_selected_iface.clone() {
                    if let Some(d) = model::find_device(&st.snap, &iface) {
                        st.adapters_view = "tiles".to_string();
                        st.adapter_rename_buf = model::tile_name(&st.snap, d);
                        st.adapter_renaming_iface = Some(iface);
                        st.focused_field = Some(FieldId::AdapterRename);
                    }
                }
            }
        }
        HitAction::AdapterToolStatus => {
            if let Some(iface) = st.adapter_selected_iface.clone() {
                st.status_started = Instant::now();
                st.push_view(ViewMode::StatusDialog { iface });
            }
        }
        HitAction::AdapterToolProps => {
            if let Some(iface) = st.adapter_selected_iface.clone() {
                if let Some(d) = model::find_device(&st.snap, &iface) {
                    if let Some(pp) = model::profile_for_device(&st.snap, d) {
                        st.init_props_edit(&pp);
                        st.push_view(ViewMode::PropertiesDialog { profile_path: pp });
                    }
                }
            }
        }
        HitAction::MenuView => {
            open_menubar(
                0, conn, screen_num, win, surf, text, icons_cache, menu_icons, nm_client, st, pal,
                scale, cfg_map, cfg_path,
            );
        }
        HitAction::MenuHelp => {
            open_menubar(
                1, conn, screen_num, win, surf, text, icons_cache, menu_icons, nm_client, st, pal,
                scale, cfg_map, cfg_path,
            );
        }
        HitAction::StatusOpenDetails(iface) => {
            st.push_view(ViewMode::DetailsDialog { iface });
        }
        HitAction::StatusOpenProps(iface) => {
            if let Some(d) = model::find_device(&st.snap, &iface) {
                if let Some(pp) = model::profile_for_device(&st.snap, d) {
                    st.init_props_edit(&pp);
                    st.push_view(ViewMode::PropertiesDialog { profile_path: pp });
                }
            }
        }
        HitAction::StatusDisable(iface) => {
            toggle_device_enabled(
                conn, screen_num, win, surf, text, icons_cache, nm_client, st, pal, scale, &iface,
            );
        }
        HitAction::StatusDiagnose(iface) => {
            st.run_diagnose_sync(&iface);
            st.push_view(ViewMode::DiagnoseDialog { iface });
        }
        HitAction::DetailsCopy => {
            if let ViewMode::DetailsDialog { ref iface } = st.view {
                if let Some(d) = model::find_device(&st.snap, iface) {
                    let body = model::detail_rows(d)
                        .into_iter()
                        .map(|(k, v)| format!("{k}\t{v}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    clipboard.set_text(conn, win.window, body);
                    st.toast_msg = "Details copied.".to_string();
                }
            }
        }
        HitAction::OverviewCopy => {
            clipboard.set_text(conn, win.window, model::overview_text(&st.snap));
            st.toast_msg = "Hardware properties copied.".to_string();
        }
        HitAction::DiagnoseAgain(iface) => {
            st.update_snapshot(model::snapshot(nm_client));
            st.run_diagnose_sync(&iface);
        }
        HitAction::DiagnoseReconnect(iface) => {
            if let Some(d) = model::find_device(&st.snap, &iface).cloned() {
                let pp = model::profile_for_device(&st.snap, &d)
                    .unwrap_or_else(|| K::NO_PATH.to_string());
                match actions::connect(nm_client, &pp, &d.path) {
                    Ok(_) => {
                        st.update_snapshot(model::snapshot(nm_client));
                        st.run_diagnose_sync(&iface);
                    }
                    Err(e) => st.toast_msg = e.message,
                }
            }
        }
        HitAction::PropsSelectItem(idx) => {
            if let Some(ref mut pe) = st.props_edit {
                pe.selected_item = idx;
            }
        }
        HitAction::PropsToggleItem(idx) => {
            if let Some(ref mut pe) = st.props_edit {
                match idx {
                    0 => pe.ipv4_enabled = !pe.ipv4_enabled,
                    1 => pe.ipv6_enabled = !pe.ipv6_enabled,
                    _ => pe.lldp_enabled = !pe.lldp_enabled,
                }
            }
        }
        HitAction::PropsOpenItem(idx) => {
            if let Some(ref pe) = st.props_edit {
                let pp = pe.profile_path.clone();
                let fam = if idx == 0 { 4 } else { 6 };
                st.init_ip_edit(&pp, fam);
                st.push_view(ViewMode::IpDialog {
                    profile_path: pp,
                    fam,
                });
            }
        }
        HitAction::PropsOpenConfigure => {
            if let Some(ref pe) = st.props_edit {
                let pp = pe.profile_path.clone();
                st.push_view(ViewMode::ConfigureDialog { profile_path: pp });
            }
        }
        HitAction::PropsToggleAutoConnect => {
            if let Some(ref mut pe) = st.props_edit {
                pe.autoconnect = !pe.autoconnect;
            }
        }
        HitAction::PropsToggleMetered => {
            if let Some(ref mut pe) = st.props_edit {
                pe.metered = !pe.metered;
            }
        }
        HitAction::PropsOk => {
            if let Some(pe) = st.props_edit.clone() {
                match nm_client.get_settings(&pe.profile_path) {
                    Ok(mut raw) => {
                        ipconf::apply_props_to_raw(
                            &mut raw,
                            pe.ipv4_enabled,
                            pe.ipv6_enabled,
                            pe.lldp_enabled,
                            pe.autoconnect,
                            pe.metered,
                        );
                        match actions::apply_profile(
                            nm_client,
                            &st.snap,
                            &pe.profile_path,
                            &raw,
                            actions::KEEP_SECONDS,
                            "properties",
                        ) {
                            Ok(pend) => {
                                st.update_snapshot(model::snapshot(nm_client));
                                if pend.needs_answer() {
                                    st.pending = Some(pend);
                                    st.keep_left_secs = actions::KEEP_SECONDS;
                                    st.view = ViewMode::KeepDialog;
                                } else if !st.pop_view() {
                                    return true;
                                }
                            }
                            Err(e) => st.toast_msg = e.message,
                        }
                    }
                    Err(e) => st.toast_msg = e.message,
                }
            }
        }
        HitAction::IpSetAuto(auto) => {
            if let Some(ref mut ie) = st.ip_edit {
                ie.form.auto = auto;
                if !auto {
                    ie.form.dns_auto = false;
                }
                ie.problems.clear();
            }
        }
        HitAction::IpSetDnsAuto(dauto) => {
            if let Some(ref mut ie) = st.ip_edit {
                ie.form.dns_auto = dauto;
                ie.problems.clear();
            }
        }
        HitAction::IpToggleValidate => {
            if let Some(ref mut ie) = st.ip_edit {
                ie.validate_after = !ie.validate_after;
            }
        }
        HitAction::IpOpenAdvanced => {
            if let Some(ref ie) = st.ip_edit {
                st.adv_ip_extra_addr.clear();
                st.adv_ip_extra_mask.clear();
                st.adv_ip_route_input.clear();
                st.adv_ip_search_text = ie.form.search.join(", ");
                st.adv_ip_metric_text = if ie.form.metric < 0 {
                    String::new()
                } else {
                    ie.form.metric.to_string()
                };
                st.adv_ip_err.clear();
                let pp = ie.profile_path.clone();
                let fam = ie.fam;
                st.push_view(ViewMode::AdvancedIpDialog {
                    profile_path: pp,
                    fam,
                });
            }
        }
        HitAction::AdvIpAddAddr => {
            st.adv_ip_err.clear();
            if let Some(ref mut ie) = st.ip_edit {
                let addr_s = st.adv_ip_extra_addr.trim().to_string();
                let mask_s = st.adv_ip_extra_mask.trim().to_string();
                if let Err(e) = ipconf::check_address(&addr_s, ie.fam, "IP address") {
                    st.adv_ip_err = e;
                    return false;
                }
                let pfx = if ie.fam == 4 {
                    ipconf::parse_mask(&mask_s)
                } else {
                    ipconf::parse_prefix6(&mask_s)
                };
                match pfx {
                    Ok(p) => {
                        if ie.form.addresses.is_empty() {
                            let primary_pfx = if ie.fam == 4 {
                                ipconf::parse_mask(&ie.mask_text).unwrap_or(24)
                            } else {
                                ipconf::parse_prefix6(&ie.mask_text).unwrap_or(64)
                            };
                            ie.form.addresses.push((ie.addr_text.trim().to_string(), primary_pfx));
                        }
                        ie.form.addresses.push((addr_s, p));
                        st.adv_ip_extra_addr.clear();
                        st.adv_ip_extra_mask.clear();
                    }
                    Err(e) => st.adv_ip_err = e,
                }
            }
        }
        HitAction::AdvIpRemoveAddr(idx) => {
            if let Some(ref mut ie) = st.ip_edit {
                if idx > 0 && idx < ie.form.addresses.len() {
                    ie.form.addresses.remove(idx);
                }
            }
        }
        HitAction::AdvIpAddRoute => {
            st.adv_ip_err.clear();
            if let Some(ref mut ie) = st.ip_edit {
                match ipconf::parse_route_line(&st.adv_ip_route_input, ie.fam) {
                    Ok(rt) => {
                        ie.form.routes.push(rt);
                        st.adv_ip_route_input.clear();
                    }
                    Err(e) => st.adv_ip_err = e,
                }
            }
        }
        HitAction::AdvIpRemoveRoute(idx) => {
            if let Some(ref mut ie) = st.ip_edit {
                if idx < ie.form.routes.len() {
                    ie.form.routes.remove(idx);
                }
            }
        }
        HitAction::AdvIpOk => {
            st.adv_ip_err.clear();
            let metric_s = st.adv_ip_metric_text.trim();
            let parsed_metric: i64 = if metric_s.is_empty() || metric_s == "-1" {
                -1
            } else {
                match metric_s.parse::<i64>() {
                    Ok(m) if (0..=4294967295).contains(&m) => m,
                    _ => {
                        st.adv_ip_err =
                            "The interface metric must be 0 to 4294967295 (or blank for automatic)."
                                .to_string();
                        return false;
                    }
                }
            };
            let searches: Vec<String> = st
                .adv_ip_search_text
                .replace([';', ','], " ")
                .split_whitespace()
                .map(|s| s.trim_end_matches('.').to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if let Some(ref mut ie) = st.ip_edit {
                ie.form.search = searches;
                ie.form.metric = parsed_metric;
            }
            st.pop_view();
        }
        HitAction::IpOk => {
            apply_ip_dialog(conn, screen_num, win, surf, text, icons_cache, nm_client, st, pal, scale);
        }
        HitAction::ConfigCycleSpeed => {
            if let Some(ref mut pe) = st.props_edit {
                pe.speed_idx = (pe.speed_idx + 1) % K::LINK_CHOICES.len();
            }
        }
        HitAction::ConfigToggleWol => {
            if let Some(ref mut pe) = st.props_edit {
                pe.wol_magic = !pe.wol_magic;
            }
        }
        HitAction::ConfigOk => {
            if let Some(mut pe) = st.props_edit.clone() {
                pe.config_err.clear();
                let mtu_s = pe.mtu_text.trim();
                let mtu_opt = if mtu_s.is_empty() {
                    None
                } else {
                    match mtu_s.parse::<u32>() {
                        Ok(m) if (68..=65535).contains(&m) => Some(m),
                        _ => {
                            pe.config_err =
                                "The MTU is 68 to 65535 bytes (blank = automatic).".to_string();
                            st.props_edit = Some(pe);
                            return false;
                        }
                    }
                };
                let clean_mac = match ipconf::validate_mac(&pe.mac_text) {
                    Ok(m) => m,
                    Err(e) => {
                        pe.config_err = e;
                        st.props_edit = Some(pe);
                        return false;
                    }
                };
                let speed_key = K::LINK_CHOICES
                    .get(pe.speed_idx)
                    .map(|(k, _)| *k)
                    .unwrap_or("leave");
                match nm_client.get_settings(&pe.profile_path) {
                    Ok(mut raw) => {
                        ipconf::apply_link_config_to_raw(
                            &mut raw,
                            mtu_opt,
                            speed_key,
                            pe.wol_magic,
                            &clean_mac,
                        );
                        match actions::apply_profile(
                            nm_client,
                            &st.snap,
                            &pe.profile_path,
                            &raw,
                            actions::KEEP_SECONDS,
                            "link settings",
                        ) {
                            Ok(pend) => {
                                st.props_edit = Some(pe);
                                st.update_snapshot(model::snapshot(nm_client));
                                if pend.needs_answer() {
                                    st.pending = Some(pend);
                                    st.keep_left_secs = actions::KEEP_SECONDS;
                                    st.view = ViewMode::KeepDialog;
                                } else {
                                    st.pop_view();
                                }
                            }
                            Err(e) => {
                                pe.config_err = e.message;
                                st.props_edit = Some(pe);
                            }
                        }
                    }
                    Err(e) => {
                        pe.config_err = e.message;
                        st.props_edit = Some(pe);
                    }
                }
            }
        }
        HitAction::ResetConfirm => {
            if st.reset_word.trim() == actions::RESET_WORD && st.gate.is_none() {
                match actions::network_reset(nm_client, &st.snap, actions::RESET_SECONDS) {
                    Ok(pend) => {
                        st.reset_word.clear();
                        st.pending = Some(pend);
                        st.keep_left_secs = actions::RESET_SECONDS;
                        st.update_snapshot(model::snapshot(nm_client));
                        st.push_view(ViewMode::KeepDialog);
                    }
                    Err(e) => st.toast_msg = e.message,
                }
            }
        }
        HitAction::KeepChanges => {
            if let Some(mut pend) = st.pending.take() {
                let _ = actions::keep(nm_client, &mut pend);
            }
            st.update_snapshot(model::snapshot(nm_client));
            if !st.pop_view() {
                return true;
            }
        }
        HitAction::RevertChanges => {
            if let Some(mut pend) = st.pending.take() {
                let _ = actions::revert(nm_client, &mut pend);
            }
            st.update_snapshot(model::snapshot(nm_client));
            if !st.pop_view() {
                return true;
            }
        }
    }
    false
}

fn pick_vpn_file() -> Option<String> {
    let dir = nfua_common_rs::paths::home_dir()
        .to_string_lossy()
        .to_string();
    let dlg_title = render::tr_text("Import VPN configuration");
    let f_vpn_lbl = render::tr_text("VPN configurations");
    let f_all_lbl = i18n::tr("All files");
    let nfua_vpn_f = format!("{f_vpn_lbl} (*.conf;*.ovpn)|*.conf;*.ovpn");
    let nfua_all_f = format!("{f_all_lbl}|*");
    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--open",
            "--title",
            &dlg_title,
            "--dir",
            &dir,
            "--filter",
            &nfua_vpn_f,
            "--filter",
            &nfua_all_f,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(p);
            }
        }
        return None;
    }
    let z_title = format!("--title={dlg_title}");
    let z_vpn = format!("--file-filter={f_vpn_lbl} | *.conf *.ovpn");
    let z_all = format!("--file-filter={f_all_lbl} | *");
    if let Ok(out) = Command::new("zenity")
        .args(["--file-selection", &z_title, &z_vpn, &z_all])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(p);
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn apply_ip_dialog(
    conn: &RustConnection,
    screen_num: usize,
    win: &ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    nm_client: &mut NmClient,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let Some(mut ie) = st.ip_edit.clone() else {
        return;
    };
    ie.problems.clear();
    if !ie.form.auto {
        let pfx = if ie.fam == 4 {
            match ipconf::parse_mask(&ie.mask_text) {
                Ok(p) => p,
                Err(e) => {
                    ie.problems.push(ipconf::Problem {
                        field: "prefix0".into(),
                        text: e,
                        level: "error".into(),
                    });
                    st.ip_edit = Some(ie);
                    return;
                }
            }
        } else {
            match ipconf::parse_prefix6(&ie.mask_text) {
                Ok(p) => p,
                Err(e) => {
                    ie.problems.push(ipconf::Problem {
                        field: "prefix0".into(),
                        text: e,
                        level: "error".into(),
                    });
                    st.ip_edit = Some(ie);
                    return;
                }
            }
        };
        let extras: Vec<(String, u32)> = ie.form.addresses.iter().skip(1).cloned().collect();
        ie.form.addresses = vec![(ie.addr_text.trim().to_string(), pfx)];
        ie.form.addresses.extend(extras);
        ie.form.gateway = ie.gw_text.trim().to_string();
    }
    if !ie.form.dns_auto {
        ie.form.dns = vec![ie.dns1_text.trim().to_string(), ie.dns2_text.trim().to_string()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
    } else {
        ie.form.dns.clear();
    }
    let probs = ipconf::check(&ie.form, ie.fam);
    if !ipconf::errors(&probs).is_empty() {
        ie.problems = probs;
        st.ip_edit = Some(ie);
        return;
    }

    let Some(prof) = model::find_profile(&st.snap, &ie.profile_path).cloned() else {
        return;
    };
    let old_ip = if ie.fam == 4 { &prof.ipv4 } else { &prof.ipv6 };
    let dev = model::device_of_profile(&st.snap, &prof.path).cloned();
    let (tier, why, changes) =
        ipconf::ip_change_tier(&prof.id, &prof.path, old_ip, &ie.form, ie.fam, dev.as_ref());
    if changes.is_empty() {
        st.pop_view();
        return;
    }

    let title = if tier == "red" {
        "This can cut the network connection"
    } else {
        "Change the connection in use?"
    };
    if !confirm_if_needed(
        conn, screen_num, win, surf, text, icons_cache, st, pal, scale, tier, title, &why, "Apply",
    ) {
        return;
    }

    let Ok(mut raw) = nm_client.get_settings(&prof.path) else {
        st.toast_msg = "Failed to read profile from NetworkManager.".to_string();
        return;
    };
    if let Err(e) = ipconf::apply_form_to_raw(&mut raw, &ie.form, ie.fam) {
        st.toast_msg = e.message;
        return;
    }
    match actions::apply_profile(
        nm_client,
        &st.snap,
        &prof.path,
        &raw,
        actions::KEEP_SECONDS,
        if ie.fam == 4 { "ipv4" } else { "ipv6" },
    ) {
        Ok(pend) => {
            st.update_snapshot(model::snapshot(nm_client));
            if pend.needs_answer() {
                st.pending = Some(pend);
                st.keep_left_secs = actions::KEEP_SECONDS;
                st.view = ViewMode::KeepDialog;
            } else {
                st.pop_view();
            }
        }
        Err(e) => st.toast_msg = e.message,
    }
}

#[allow(clippy::too_many_arguments)]
fn toggle_device_enabled(
    conn: &RustConnection,
    screen_num: usize,
    win: &ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    nm_client: &mut NmClient,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    iface: &str,
) {
    let Some(d) = model::find_device(&st.snap, iface).cloned() else {
        return;
    };
    if d.disabled {
        match actions::enable_device(nm_client, &st.snap, &d.path) {
            Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
            Err(e) => st.toast_msg = e.message,
        }
        return;
    }
    let (tier, why) = actions::disable_tier(&d);
    let heading = format!("Disable {}?", model::tile_name(&st.snap, &d));
    if !confirm_if_needed(
        conn, screen_num, win, surf, text, icons_cache, st, pal, scale, tier, &heading, &why,
        "Disable",
    ) {
        return;
    }
    match actions::disable_device(nm_client, &st.snap, &d.path, actions::KEEP_SECONDS) {
        Ok(Some(pend)) => {
            st.update_snapshot(model::snapshot(nm_client));
            st.pending = Some(pend);
            st.keep_left_secs = actions::KEEP_SECONDS;
            st.push_view(ViewMode::KeepDialog);
        }
        Ok(None) => st.update_snapshot(model::snapshot(nm_client)),
        Err(e) => st.toast_msg = e.message,
    }
}

#[allow(clippy::too_many_arguments)]
fn confirm_if_needed(
    conn: &RustConnection,
    screen_num: usize,
    win: &ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    _icons_cache: &mut NetIconCache,
    _st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    tier: &str,
    heading: &str,
    body: &str,
    confirm_label: &str,
) -> bool {
    if tier != "red" && tier != "yellow" {
        return true;
    }
    let mut repaint = || {
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };
    let head_tr = render::tr_text(heading);
    let body_tr = render::tr_text(body);
    let conf_tr = render::tr_text(confirm_label);
    let canc_tr = i18n::tr("Cancel");
    dialogs::show_confirm_dialog(
        conn,
        screen_num,
        win.window,
        text,
        scale,
        pal.light,
        &ConfirmOpts {
            title: &head_tr,
            heading: &head_tr,
            body: &body_tr,
            confirm_label: &conf_tr,
            cancel_label: canc_tr,
            danger: tier == "red",
        },
        &mut repaint,
    )
}

#[allow(clippy::too_many_arguments)]
fn open_adapter_context_menu(
    conn: &RustConnection,
    screen_num: usize,
    win: &ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    menu_icons: &mut IconLoader,
    clipboard: &mut ClipboardManager,
    nm_client: &mut NmClient,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    iface: &str,
    root_x: i32,
    root_y: i32,
) {
    let Some(d) = model::find_device(&st.snap, iface).cloned() else {
        return;
    };
    let ro = st.gate.is_some();
    let has_prof = model::profile_for_device(&st.snap, &d).is_some();
    let dis_lbl = if d.disabled {
        i18n::tr("Enable")
    } else {
        i18n::tr("Disable")
    };
    let ip = model::device_ip(&d);

    let mut items = vec![
        MenuItem::action("disable", dis_lbl).with_enabled(!ro && d.managed),
        MenuItem::action("status", i18n::tr("Status")),
    ];
    if !ip.is_empty() {
        items.push(MenuItem::action(
            "copy_ip",
            format!("{} ({ip})", i18n::tr("Copy local IP")),
        ));
    }
    items.push(MenuItem::action("diagnose", i18n::tr("Diagnose")));
    items.push(MenuItem::Separator);
    items.push(
        MenuItem::action("rename", i18n::tr("Rename"))
            .with_shortcut("F2")
            .with_enabled(!ro && has_prof),
    );
    items.push(MenuItem::Separator);
    items.push(MenuItem::action("props", i18n::tr("Properties")).with_enabled(has_prof));

    let mut repaint = || {
        let _ = surf.present(conn, win.window, win.gc, win.depth);
    };
    if let Some(picked) = show_context_menu_with_expose(
        conn,
        screen_num,
        text,
        menu_icons,
        &items,
        root_x,
        root_y,
        scale,
        None,
        Some(pal.light),
        Some(&mut repaint),
    ) {
        match picked.as_str() {
            "disable" => toggle_device_enabled(
                conn, screen_num, win, surf, text, icons_cache, nm_client, st, pal, scale, iface,
            ),
            "status" => {
                st.status_started = Instant::now();
                st.push_view(ViewMode::StatusDialog {
                    iface: iface.to_string(),
                });
            }
            "copy_ip" => {
                clipboard.set_text(conn, win.window, ip);
            }
            "diagnose" => {
                st.run_diagnose_sync(iface);
                st.push_view(ViewMode::DiagnoseDialog {
                    iface: iface.to_string(),
                });
            }
            "rename" => {
                st.adapters_view = "tiles".to_string();
                st.adapter_rename_buf = model::tile_name(&st.snap, &d);
                st.adapter_renaming_iface = Some(iface.to_string());
                st.focused_field = Some(FieldId::AdapterRename);
            }
            "props" => {
                if let Some(pp) = model::profile_for_device(&st.snap, &d) {
                    st.init_props_edit(&pp);
                    st.push_view(ViewMode::PropertiesDialog { profile_path: pp });
                }
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn open_menubar(
    mut active_idx: usize,
    conn: &RustConnection,
    screen_num: usize,
    win: &ZeroFlickerWindow,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    _icons_cache: &mut NetIconCache,
    menu_icons: &mut IconLoader,
    nm_client: &mut NmClient,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    cfg_map: &mut Map<String, Value>,
    cfg_path: &Path,
) {
    let origin = conn
        .translate_coordinates(win.window, win.root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0));

    let root_rects: Vec<(i32, i32, i32, i32)> = st
        .menubar_rects
        .iter()
        .map(|&(x, y, w, h)| (origin.0 + x, origin.1 + y, w, h))
        .collect();

    while let Some(&(rx, ry, _rw, rh)) = root_rects.get(active_idx) {
        let items = if active_idx == 0 {
            let t_lbl = i18n::tr("Tiles");
            let d_lbl = i18n::tr("Details");
            let h_lbl = render::tr_text("Show hidden adapters");
            vec![
                MenuItem::action(
                    "tiles",
                    if st.adapters_view == "tiles" {
                        format!("● {t_lbl}")
                    } else {
                        format!("   {t_lbl}")
                    },
                ),
                MenuItem::action(
                    "details",
                    if st.adapters_view == "details" {
                        format!("● {d_lbl}")
                    } else {
                        format!("   {d_lbl}")
                    },
                ),
                MenuItem::Separator,
                MenuItem::action(
                    "hidden",
                    if st.show_hidden_adapters {
                        format!("✓ {h_lbl}")
                    } else {
                        format!("   {h_lbl}")
                    },
                ),
                MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"),
            ]
        } else {
            vec![
                MenuItem::action("shortcuts", render::tr_text("Keyboard Shortcuts").into_owned()),
                MenuItem::Separator,
                MenuItem::action("about", i18n::tr("About Network Settings")),
            ]
        };

        let mut repaint = || {
            let _ = surf.present(conn, win.window, win.gc, win.depth);
        };
        match show_menubar_menu_with_expose(
            conn,
            screen_num,
            text,
            menu_icons,
            &items,
            rx,
            ry + rh,
            scale,
            None,
            Some(pal.light),
            Some(&mut repaint),
            &root_rects,
            active_idx,
        ) {
            MenuOutcome::SwitchMenu(next) => {
                active_idx = next;
                continue;
            }
            MenuOutcome::Picked(id) => {
                match id.as_str() {
                    "tiles" | "details" => {
                        st.adapters_view = id.clone();
                        cfg_map.insert("adapters_view".into(), json!(id));
                        let _ = config::atomic_write_json(cfg_path, cfg_map);
                    }
                    "hidden" => {
                        st.show_hidden_adapters = !st.show_hidden_adapters;
                        cfg_map.insert(
                            "show_hidden_adapters".into(),
                            json!(st.show_hidden_adapters),
                        );
                        let _ = config::atomic_write_json(cfg_path, cfg_map);
                    }
                    "refresh" => {
                        st.update_snapshot(model::snapshot(nm_client));
                        if st.snap.running {
                            st.kill_switch = actions::kill_switch_state(nm_client);
                        }
                    }
                    "shortcuts" => {
                        let mut rep = || {
                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                        };
                        let sc_title = render::tr_text("Network Settings — Keyboard Shortcuts");
                        let sc_sec = render::tr_text("General");
                        let sc_r1 = render::tr_text("Refresh NetworkManager state");
                        let sc_r2 = render::tr_text("Rename selected connection");
                        let sc_r3 = render::tr_text("Close dialog / Cancel rename");
                        let sc_r4 = render::tr_text("Paste into active field");
                        dialogs::show_shortcuts_dialog(
                            conn,
                            screen_num,
                            win.window,
                            text,
                            scale,
                            pal.light,
                            &sc_title,
                            &[(
                                &sc_sec,
                                &[
                                    ("F5", &sc_r1),
                                    ("F2", &sc_r2),
                                    ("Esc", &sc_r3),
                                    ("Ctrl+V", &sc_r4),
                                ],
                            )],
                            &mut rep,
                        );
                    }
                    "about" => {
                        let mut rep = || {
                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                        };
                        let summary = render::tr_text("Native NFUA OS network manager for Ethernet, Wi-Fi, VPN, proxy, mobile hotspot, and diagnostics.");
                        let b1 = render::tr_text("Native zbus NetworkManager D-Bus client with checkpoint keep-or-revert");
                        let b2 = render::tr_text("Zero-flicker 200% HiDPI MIT-SHM rendering");
                        let b3 = render::tr_text("Interface-bound read-only network troubleshooter");
                        let s_ref = i18n::tr("Refresh");
                        let s_ren = render::tr_text("Rename adapter");
                        let s_esc = render::tr_text("Back / Close");
                        dialogs::show_about_dialog(
                            conn,
                            screen_num,
                            win.window,
                            text,
                            scale,
                            pal.light,
                            &AboutInfo {
                                app_name: i18n::tr(K::NAME),
                                version: K::VERSION,
                                summary: &summary,
                                bullets: &[&b1, &b2, &b3],
                                shortcuts: &[("F5", s_ref), ("F2", &s_ren), ("Esc", &s_esc)],
                                footer: "NFUA OS",
                            },
                            &mut rep,
                        );
                    }
                    _ => {}
                }
                break;
            }
            MenuOutcome::Closed => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_key(
    sym: u32,
    g0: u32,
    typed: Option<char>,
    ctrl: bool,
    conn: &RustConnection,
    win: u32,
    clipboard: &mut ClipboardManager,
    nm_client: &mut NmClient,
    st: &mut UiState,
    scale: f32,
) -> bool {
    if sym == XK_F5 || g0 == XK_F5 {
        st.update_snapshot(model::snapshot(nm_client));
        if st.snap.running {
            st.kill_switch = actions::kill_switch_state(nm_client);
        }
        return false;
    }
    if (sym == XK_F2 || g0 == XK_F2) && st.view == ViewMode::Adapters && st.gate.is_none() {
        if let Some(iface) = st.adapter_selected_iface.clone() {
            if let Some(d) = model::find_device(&st.snap, &iface) {
                st.adapters_view = "tiles".to_string();
                st.adapter_rename_buf = model::tile_name(&st.snap, d);
                st.adapter_renaming_iface = Some(iface);
                st.focused_field = Some(FieldId::AdapterRename);
            }
        }
        return false;
    }
    if sym == XK_ESCAPE || g0 == XK_ESCAPE {
        if st.adapter_renaming_iface.is_some() {
            st.adapter_renaming_iface = None;
            st.focused_field = None;
            return false;
        }
        if st.view == ViewMode::KeepDialog {
            if let Some(mut pend) = st.pending.take() {
                let _ = actions::revert(nm_client, &mut pend);
            }
            st.update_snapshot(model::snapshot(nm_client));
        }
        if !st.pop_view() {
            return true;
        }
        return false;
    }
    if st.view == ViewMode::Adapters && st.adapter_renaming_iface.is_none() {
        let nav = if g0 == XK_UP {
            Some(model::AdapterNav::Prev)
        } else if g0 == XK_DOWN {
            Some(model::AdapterNav::Next)
        } else if g0 == XK_HOME {
            Some(model::AdapterNav::First)
        } else if g0 == XK_END {
            Some(model::AdapterNav::Last)
        } else {
            None
        };
        if let Some(nav) = nav {
            let ifaces: Vec<String> = model::visible_devices(&st.snap, st.show_hidden_adapters)
                .into_iter()
                .map(|d| d.iface.clone())
                .collect();
            if let Some(next) =
                model::adapter_nav_step(&ifaces, st.adapter_selected_iface.as_deref(), nav)
            {
                st.adapter_selected_iface = Some(next);
            }
            return false;
        }
        if sym == XK_RETURN || g0 == XK_RETURN {
            if let Some(iface) = st.adapter_selected_iface.clone() {
                if model::find_device(&st.snap, &iface).is_some() {
                    st.status_started = Instant::now();
                    st.push_view(ViewMode::StatusDialog { iface });
                }
            }
            return false;
        }
    }
    if (sym == XK_RETURN || g0 == XK_RETURN) && st.adapter_renaming_iface.is_some() {
        if let Some(iface) = st.adapter_renaming_iface.take() {
            let new_name = st.adapter_rename_buf.trim().to_string();
            st.focused_field = None;
            if let Some(d) = model::find_device(&st.snap, &iface) {
                if let Some(pp) = model::profile_for_device(&st.snap, d) {
                    if !new_name.is_empty() {
                        match actions::rename(nm_client, &pp, &new_name) {
                            Ok(()) => st.update_snapshot(model::snapshot(nm_client)),
                            Err(e) => st.toast_msg = e.message,
                        }
                    }
                }
            }
        }
        return false;
    }
    if sym == XK_PAGE_UP || g0 == XK_PAGE_UP {
        st.scroll_by(-((220.0 * scale).round() as i32));
        return false;
    }
    if sym == XK_PAGE_DOWN || g0 == XK_PAGE_DOWN {
        st.scroll_by((220.0 * scale).round() as i32);
        return false;
    }

    // Text editing when a field is focused
    if ctrl && (g0 == b'v' as u32 || g0 == b'V' as u32) {
        if let Some(pasted) = clipboard.read_text(conn, win, false, Duration::from_millis(150)) {
            if let Some(buf) = st.active_text_mut() {
                for ch in pasted.chars() {
                    if ch != '\r' && ch != '\n' {
                        buf.push(ch);
                    }
                }
            }
        }
        return false;
    }
    if sym == XK_BACKSPACE || g0 == XK_BACKSPACE {
        if let Some(buf) = st.active_text_mut() {
            buf.pop();
        }
        return false;
    }
    if !ctrl {
        if let Some(ch) = typed {
            if let Some(buf) = st.active_text_mut() {
                buf.push(ch);
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_idle_loop_sleeps_without_timeout() {
        // Nothing timed and inotify available: poll(2) blocks until an event (0 idle wakeups).
        assert_eq!(poll_timeout_ms(false, Duration::ZERO, false, Duration::ZERO), -1);
        assert_eq!(
            poll_timeout_ms(false, Duration::from_secs(99), false, Duration::from_secs(99)),
            -1
        );
    }

    #[test]
    fn test_poll_timeout_tracks_next_tick() {
        assert_eq!(
            poll_timeout_ms(true, Duration::from_millis(300), false, Duration::ZERO),
            700
        );
        // Overdue tick: never 0 (busy loop) and never negative (infinite wait).
        assert_eq!(poll_timeout_ms(true, Duration::from_secs(5), false, Duration::ZERO), 1);
        // No inotify: the 500 ms theme fallback wins when it is sooner.
        assert_eq!(
            poll_timeout_ms(true, Duration::ZERO, true, Duration::from_millis(100)),
            400
        );
        assert_eq!(poll_timeout_ms(false, Duration::ZERO, true, Duration::ZERO), 500);
    }

    #[test]
    fn w4_network_optical_baseline_vscrollbar_and_resize_clamp() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut st = UiState::new(
            crate::model::NetworkSnapshot::default(),
            Some("isolated".into()),
            ViewMode::Main { page: "ethernet".into() },
            "status".into(),
            "tiles".into(),
            false,
        );
        st.scroll_y = 240;
        let pal = NetPalette::resolve(Some("dark"));
        let mut icons = NetIconCache::new();

        // Overflowing viewport produces interactive VScrollbar with hit_w >= 16 and thumb >= 24
        let mut surf_small = ShmSurface::new_offscreen(760, 260);
        render::render_and_clamp(&mut surf_small, &mut text, &mut icons, &mut st, &pal, 1.0);
        if let Some(sb) = st.vscroll {
            assert!(sb.hit_w >= 16, "hit width {} < 16", sb.hit_w);
            assert!(sb.thumb_h >= nfua_common_rs::scrollbar::VScrollbar::min_thumb_px(sb.track_w, sb.track_h));
            let (grab, jumped) = sb.on_press(sb.hit_x + 1, sb.thumb_y + sb.thumb_h / 2).expect("thumb press");
            assert!(jumped.is_none());
            assert_eq!(sb.drag_scroll(sb.track_y + sb.track_h + 300, grab), sb.max_scroll);
        }

        // Tall viewport: resize-grow clamps scroll_y to 0 and re-renders non-stale frame
        let mut surf_tall = ShmSurface::new_offscreen(1000, 2000);
        render::render_and_clamp(&mut surf_tall, &mut text, &mut icons, &mut st, &pal, 1.0);
        assert!(st.vscroll.is_none());
        assert_eq!(st.scroll_y, 0);

        let by = text.optical_baseline_y(20, 30, 12.0, 1.0, nfua_common_rs::text::FontRole::UiRegular);
        assert!(by > 20 && by < 50);
    }

    #[test]
    fn w4_network_narrow_width_renders_cleanly() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut st = UiState::new(
            crate::model::NetworkSnapshot::default(),
            Some("isolated".into()),
            ViewMode::Adapters,
            "status".into(),
            "details".into(),
            false,
        );
        let pal = NetPalette::resolve(Some("dark"));
        let mut icons = NetIconCache::new();
        let mut surf = ShmSurface::new_offscreen(380, 420);
        render::render_and_clamp(&mut surf, &mut text, &mut icons, &mut st, &pal, 1.0);
        assert!(surf.pixels().iter().any(|&b| b != 0));
    }
}
