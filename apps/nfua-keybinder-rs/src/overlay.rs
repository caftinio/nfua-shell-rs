//! Key overlay (cheat sheet): settings (`overlay.json`), full-screen/game guard,
//! read-only `XQueryKeymap` held-key reader, and input-transparent shaped X11 overlay window.
//! 1:1 port of `nfua_keybinder/overlay.py` + `overlay_app.py`.

use crate::combo::{self, Mods};
use crate::draw::{self, RectF};
use crate::kb_view::KeyboardCanvas;
use crate::model::NAME;
use crate::readers::CollectResult;
use crate::xkb::{Keymap, XkbGroupReader};
use crate::{gate, layouts, look, readers, store};
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::shm_surface::{self, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::x11;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt, SK, SO};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, Rectangle};
use x11rb::rust_connection::RustConnection;

pub const OVERLAY_APP: &str = "nfua-keybinder-overlay";
pub const DEFAULT_MODE: &str = "toggle";
pub const DEFAULT_IDLE_S: u32 = 30;
pub const GAME_CLASSES: [&str; 3] = ["steam_app_", "cs2", "gamescope"];

const TICK_MS: u64 = 60;
const GUARD_EVERY: u32 = 8;

#[derive(Debug, Clone)]
pub struct OverlaySettings {
    pub mode: String,
    pub idle_s: u32,
}

impl Default for OverlaySettings {
    fn default() -> Self {
        Self {
            mode: DEFAULT_MODE.to_string(),
            idle_s: DEFAULT_IDLE_S,
        }
    }
}

pub fn settings_file() -> PathBuf {
    store::folder().join("overlay.json")
}

pub fn settings() -> OverlaySettings {
    let mut s = OverlaySettings::default();
    if let Ok(raw) = fs::read_to_string(settings_file()) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(m) = v.get("mode").and_then(Value::as_str) {
                if m == "toggle" || m == "hold" {
                    s.mode = m.to_string();
                }
            }
            if let Some(id) = v.get("idle_s").and_then(Value::as_u64) {
                if (3..=600).contains(&id) {
                    s.idle_s = id as u32;
                }
            }
        }
    }
    s
}

pub fn save_settings(s: &OverlaySettings) -> Result<OverlaySettings, String> {
    let (ok, why) = gate::writes_allowed(false);
    if !ok {
        return Err(why);
    }
    let clean = OverlaySettings {
        mode: if s.mode == "hold" {
            "hold".into()
        } else {
            "toggle".into()
        },
        idle_s: s.idle_s.clamp(3, 600),
    };
    fs::create_dir_all(store::folder()).map_err(|e| e.to_string())?;
    let dst = settings_file();
    let body = serde_json::to_string_pretty(&json!({
        "mode": clean.mode,
        "idle_s": clean.idle_s,
    }))
    .map_err(|e| e.to_string())?;
    crate::store::durable_write(&dst, &body).map_err(|e| e.to_string())?;
    Ok(clean)
}

pub fn socket_path() -> PathBuf {
    ipc::socket_path(OVERLAY_APP, true)
}

fn read_proc_env(pid: u32) -> Vec<(String, String)> {
    let Ok(raw) = fs::read(format!("/proc/{pid}/environ")) else {
        return Vec::new();
    };
    raw.split(|&b| b == 0)
        .filter_map(|item| {
            let s = String::from_utf8_lossy(item);
            s.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// Returns `Some(reason)` when the overlay must not show (session locked, full-screen, or game).
pub fn guard_reason_conn(conn: &RustConnection, screen_num: usize) -> Option<String> {
    if lockwatch::is_session_locked() {
        return Some("session is locked".into());
    }
    let root = conn.setup().roots[screen_num].root;
    let active_atom = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW").ok()?.reply().ok()?.atom;
    let act_rep = conn
        .get_property(false, root, active_atom, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let win = act_rep.value32()?.next().unwrap_or(0);
    if win == 0 {
        return None;
    }

    let state_atom = conn.intern_atom(false, b"_NET_WM_STATE").ok()?.reply().ok()?.atom;
    let fs_atom = conn
        .intern_atom(false, b"_NET_WM_STATE_FULLSCREEN")
        .ok()?
        .reply()
        .ok()?
        .atom;
    if let Some(st_rep) = conn
        .get_property(false, win, state_atom, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
    {
        if let Some(mut atoms) = st_rep.value32() {
            if atoms.any(|a| a == fs_atom) {
                return Some("a full-screen window is active".into());
            }
        }
    }

    if let Some(cls_rep) = conn
        .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 128)
        .ok()
        .and_then(|c| c.reply().ok())
    {
        let cls = String::from_utf8_lossy(&cls_rep.value)
            .replace('\0', " ")
            .to_ascii_lowercase();
        if GAME_CLASSES.iter().any(|g| cls.contains(g)) {
            return Some(format!("a game window is active ({})", cls.trim()));
        }
    }

    let pid_atom = conn.intern_atom(false, b"_NET_WM_PID").ok()?.reply().ok()?.atom;
    if let Some(pid_rep) = conn
        .get_property(false, win, pid_atom, AtomEnum::CARDINAL, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
    {
        if let Some(pid) = pid_rep.value32().and_then(|mut v| v.next()) {
            let env = read_proc_env(pid);
            for (k, v) in &env {
                if k == "SteamGameId" {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() && trimmed != "0" {
                        return Some("a game is active (a game id in its process)".into());
                    }
                }
                if k == "WINEPREFIX" && !v.is_empty() {
                    return Some("a Wine program is active".into());
                }
            }
        }
    }
    None
}

pub fn guard_reason() -> Option<String> {
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    guard_reason_conn(&conn, screen_num)
}

/// Read currently held X11 keycodes without taking any grab.
/// Never queries keymap while a live lock/locking marker is present.
pub fn held_keycodes(conn: &RustConnection) -> HashSet<u32> {
    let mut out = HashSet::new();
    if lockwatch::has_live_lock_marker() {
        return out;
    }
    if let Some(rep) = conn.query_keymap().ok().and_then(|c| c.reply().ok()) {
        for (i, &byte) in rep.keys.iter().enumerate() {
            for bit in 0..8 {
                if (byte & (1 << bit)) != 0 {
                    out.insert((i * 8 + bit) as u32);
                }
            }
        }
    }
    out
}

pub fn layer_of(held: &HashSet<u32>, keymap: Option<&Keymap>) -> Mods {
    let Some(km) = keymap else {
        return Mods::new();
    };
    let mut out = Mods::new();
    for (m, names) in [
        ("ctrl", &["LCTL", "RCTL"][..]),
        ("shift", &["LFSH", "RTSH"][..]),
        ("alt", &["LALT", "RALT"][..]),
        ("super", &["LWIN", "RWIN"][..]),
    ] {
        if names
            .iter()
            .any(|n| km.codes.get(*n).map(|kc| held.contains(kc)).unwrap_or(false))
        {
            out.insert(m);
        }
    }
    out
}

pub fn bound_keys(result: &CollectResult) -> Vec<String> {
    result
        .active()
        .into_iter()
        .filter(|b| b.action.get("shell").and_then(Value::as_str) == Some("key-overlay"))
        .map(|b| b.combo_text())
        .collect()
}

pub fn layer_text(layer: &Mods) -> String {
    if layer.is_empty() {
        "no modifier".to_string()
    } else {
        combo::layer_name(layer)
    }
}

pub fn ask_toggle() -> bool {
    matches!(
        ipc::ask(&socket_path(), "TOGGLE", Duration::from_millis(500)),
        ipc::AskResult::Reply(_)
    )
}

pub fn ask_status() -> String {
    match ipc::ask(&socket_path(), "STATUS", Duration::from_millis(500)) {
        ipc::AskResult::Reply(s) => s,
        _ => "{\"visible\": false}".to_string(),
    }
}

pub fn run_overlay() -> i32 {
    if lockwatch::is_session_locked() {
        eprintln!("nfua-keybinder: no overlay: session is locked");
        return 3;
    }
    if ask_toggle() {
        return 0;
    }
    if let Some(why) = guard_reason() {
        eprintln!("nfua-keybinder: no overlay: {why}");
        return 3;
    }
    let lock_name = format!("{OVERLAY_APP}-{}", ipc::display_id(None));
    let Ok(Some(_lock)) = InstanceLock::acquire_app(&lock_name) else {
        let _ = ask_toggle();
        return 0;
    };

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("nfua-keybinder: cannot connect to X display");
        return 1;
    };
    let screen = &conn.setup().roots[screen_num];
    let depth = screen.root_depth;
    let fallback_rect = x11::Rect {
        x: 0,
        y: 0,
        width: screen.width_in_pixels as i32,
        height: screen.height_in_pixels as i32,
    };
    let (mon, _) = x11::primary_monitor(&conn, screen.root, fallback_rect);
    let scale = nfua_common_rs::monitor_scale::WindowScale::guess(
        &conn,
        screen_num,
        Some((mon.x + mon.width / 2, mon.y + mon.height / 2)),
    );
    let compositor = x11::compositor_running(&conn, screen_num);

    let win_w = ((mon.width as f32) * 0.72).round().max(480.0) as u32;
    let win_h = ((win_w as f32) * 0.40).round().max(220.0) as u32;
    let win_x = mon.x + (mon.width - win_w as i32) / 2;
    let win_y = mon.y + mon.height - win_h as i32 - ((mon.height as f32) * 0.06).round() as i32;

    let Ok((win, gc)) = shm_surface::create_popup_window(
        &conn,
        screen_num,
        win_x as i16,
        win_y as i16,
        win_w as u16,
        win_h as u16,
        EventMask::EXPOSURE,
    ) else {
        eprintln!("nfua-keybinder: failed to create overlay window");
        return 1;
    };

    // Input-transparent: clicks & keys pass straight through to the window below
    let _ = conn.shape_rectangles(SO::SET, SK::INPUT, x11rb::protocol::xproto::ClipOrdering::UNSORTED, win, 0, 0, &[]);

    let result = readers::collect();
    let cfg = settings();
    let pal = look::effective_palette(None, None);
    let mut canvas = KeyboardCanvas::new();
    canvas.see_through = compositor;
    canvas.sync_keys(&result);
    let group_reader = XkbGroupReader::new(&conn);
    let max_group = result.spec.layouts().len().saturating_sub(1);
    if let Some(gr) = group_reader.and_then(|r| r.current_group(&conn)) {
        canvas.group = gr.min(max_group);
    }
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("nfua-keybinder: FreeType text engine unavailable");
        let _ = conn.destroy_window(win);
        return 1;
    };
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, win_w, win_h);

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_lock = Arc::clone(&stop_flag);
    let _lock_watch = lockwatch::LockWatchListener::spawn(
        lockwatch::LockWatchConfig::default(),
        move |_ev| {
            stop_lock.store(true, Ordering::SeqCst);
        },
    );
    let status_json = Arc::new(Mutex::new(json!({
        "visible": true,
        "painted": false,
        "layer": layer_text(&Mods::new()),
        "mode": cfg.mode,
        "idle_s": cfg.idle_s,
        "compositor": compositor,
        "masked": !compositor,
        "theme": pal.mode_name(),
        "window": win,
        "pid": std::process::id(),
        "geometry": [win_x, win_y, win_w, win_h],
    })));

    let sock_path = socket_path();
    let mut server = LineServer::bind(&sock_path).ok().flatten();

    let render = |surf: &mut ShmSurface,
                  canvas: &mut KeyboardCanvas,
                  text: &mut TextEngine,
                  layer: &Mods,
                  pal: look::Palette| {
        canvas.layer = layer.clone();
        let hr_h = ((win_h as f32) * 0.11).max(28.0 * scale);
        surf.clear(pal.bg);
        if compositor {
            draw::fill_rrect(
                surf,
                RectF::new(0.0, 0.0, win_w as f32, win_h as f32),
                18.0 * scale,
                pal.bg,
                pal.veil_alpha,
            );
        }
        let n_active = result
            .bindings
            .iter()
            .filter(|b| b.state == "active" && &b.mods == layer)
            .count();
        let hint = if cfg.mode == "toggle" {
            "hold Ctrl / Shift / Alt / Super"
        } else {
            "release to close"
        };
        let layouts = result.spec.layouts();
        let cur_badge = layouts
            .get(canvas.group)
            .map(|c| layouts::layout_badge(c))
            .unwrap_or_else(|| "US".into());
        let header = if layouts.len() > 1 {
            format!(
                "{}  ·  {}  ·  {}: {}  ·  {}",
                NAME.to_uppercase(),
                cur_badge,
                layer_text(layer),
                n_active,
                hint
            )
        } else {
            format!(
                "{}  ·  {}: {}  ·  {}",
                NAME.to_uppercase(),
                layer_text(layer),
                n_active,
                hint
            )
        };
        let mut lpx = (hr_h * 0.5 / scale).max(10.0);
        while lpx > 9.0 {
            let tw = text.measure_width(&header, lpx, scale, FontRole::UiBold) as f32;
            if tw <= (win_w as f32) * 0.9 - hr_h {
                break;
            }
            lpx -= 0.5;
        }
        let tw = text.measure_width(&header, lpx, scale, FontRole::UiBold) as f32;
        let pill_w = (tw + hr_h * 1.5).min(win_w as f32);
        let pill_h = (hr_h - 4.0 * scale).max(16.0);
        let pill = RectF::new(((win_w as f32) - pill_w) * 0.5, 2.0 * scale, pill_w, pill_h);
        draw::fill_rrect(surf, pill, pill_h * 0.5, pal.board, 255);
        draw::stroke_rrect(surf, pill, pill_h * 0.5, (1.5 * scale).max(1.0), pal.select, 255);
        let (asc, desc, _) = text.line_metrics(lpx, scale, FontRole::UiBold);
        let baseline = pill.y as i32 + (pill.h as i32 + asc - desc.abs()) / 2;
        surf.draw_text(
            text,
            (pill.x + (pill.w - tw) * 0.5) as i32,
            baseline,
            pill.right() as i32,
            &header,
            lpx,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        let kb_area = RectF::new(0.0, hr_h, win_w as f32, (win_h as f32) - hr_h);
        canvas.paint(surf, text, kb_area, scale, pal, &result);

        if !compositor {
            let mut rects = vec![Rectangle {
                x: pill.x.floor() as i16,
                y: pill.y.floor() as i16,
                width: pill.w.ceil() as u16,
                height: pill.h.ceil() as u16,
            }];
            for r in canvas.rects.values() {
                rects.push(Rectangle {
                    x: r.x.floor() as i16,
                    y: r.y.floor() as i16,
                    width: r.w.ceil() as u16,
                    height: r.h.ceil() as u16,
                });
            }
            let _ = shape::rectangles(
                &conn,
                SO::SET,
                SK::BOUNDING,
                x11rb::protocol::xproto::ClipOrdering::UNSORTED,
                win,
                0,
                0,
                &rects,
            );
        }
        let _ = surf.present(&conn, win, gc, depth);
    };

    let mut cur_layer = layer_of(&held_keycodes(&conn), result.keymap.as_ref());
    if stop_flag.load(Ordering::SeqCst) || lockwatch::is_session_locked() {
        surf.release(&conn);
        let _ = conn.destroy_window(win);
        let _ = conn.flush();
        let _ = fs::remove_file(&sock_path);
        return 3;
    }
    render(&mut surf, &mut canvas, &mut text, &cur_layer, pal);
    let _ = conn.map_window(win);
    let _ = surf.present(&conn, win, gc, depth);
    let _ = conn.flush();

    if let Ok(mut g) = status_json.lock() {
        g["painted"] = json!(true);
        g["layer"] = json!(layer_text(&cur_layer));
    }

    let started = Instant::now();
    let mut last_held = started;
    let mut ticks = 0u32;
    let mut ended_why = "toggle".to_string();

    while !stop_flag.load(Ordering::SeqCst) {
        if let Some(ref mut srv) = server {
            let stop_ref = Arc::clone(&stop_flag);
            let status_ref = Arc::clone(&status_json);
            srv.poll_once(|line, _pid| match line {
                "TOGGLE" | "QUIT" => {
                    stop_ref.store(true, Ordering::SeqCst);
                    Some("OK".to_string())
                }
                "STATUS" => Some(
                    status_ref
                        .lock()
                        .map(|g| g.to_string())
                        .unwrap_or_else(|_| "{\"visible\":false}".into()),
                ),
                _ => None,
            });
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
        }
        let mut lost = false;
        loop {
            match conn.poll_for_event() {
                Ok(Some(x11rb::protocol::Event::Expose(_))) => {
                    let _ = surf.present(&conn, win, gc, depth);
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    lost = true;
                    break;
                }
            }
        }
        if lost {
            // X server gone: do not keep ticking for up to `idle_s` against a dead socket.
            ended_why = "display closed".into();
            break;
        }
        ticks = ticks.wrapping_add(1);
        if stop_flag.load(Ordering::SeqCst)
            || lockwatch::has_live_lock_marker()
            || (ticks.is_multiple_of(GUARD_EVERY) && lockwatch::is_session_locked())
        {
            ended_why = "session locked".into();
            break;
        }
        let held = held_keycodes(&conn);
        let next_layer = layer_of(&held, result.keymap.as_ref());
        let next_group = group_reader
            .and_then(|r| r.current_group(&conn))
            .map(|g| g.min(max_group))
            .unwrap_or(canvas.group);
        if next_layer != cur_layer || next_group != canvas.group {
            cur_layer = next_layer;
            canvas.group = next_group;
            render(&mut surf, &mut canvas, &mut text, &cur_layer, pal);
            if let Ok(mut g) = status_json.lock() {
                g["layer"] = json!(layer_text(&cur_layer));
            }
        }
        let now = Instant::now();
        if !held.is_empty() {
            last_held = now;
        }
        if cfg.mode == "hold" && held.is_empty() && now.duration_since(started) > Duration::from_millis(150) {
            ended_why = "released".into();
            break;
        }
        if cfg.mode == "toggle" && now.duration_since(last_held) > Duration::from_secs(cfg.idle_s as u64) {
            ended_why = "idle".into();
            break;
        }
        if ticks.is_multiple_of(GUARD_EVERY) {
            if let Some(why) = guard_reason_conn(&conn, screen_num) {
                ended_why = format!("guard: {why}");
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(TICK_MS));
    }

    stop_flag.store(true, Ordering::SeqCst);
    let _ = conn.unmap_window(win);
    surf.release(&conn);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    let _ = fs::remove_file(&sock_path);
    println!("overlay closed: {ended_why}");
    0
}
