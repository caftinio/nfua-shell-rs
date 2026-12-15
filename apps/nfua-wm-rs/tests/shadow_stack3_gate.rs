//! Mandatory 3-Window Stack & Unified Halo Verification Suite (`Xvfb >= :140`, `RLIMIT_CORE=1`).
//!
//! Gates:
//! - `g1_stack3_no_stale_bleed`: Dark C -> White B -> White A in multiple map orders; 4/4 strips <= 2 LSB, dumps `/tmp/wm_shadow_stack3_verify.png`.
//! - `g2_dynamic_underlay_repaint`: Mid B repaints white -> cyan -> red while A stays static; strips match `T91(new_B)` <= 2 LSB.
//! - `g3_restack_and_lower_drag`: Raise B/A, move B under A, drag A across C/B boundary -> split shadow <= 2 LSB, 0 corner-epoch seam.
//! - `g4_classic_optin_and_no_wm_shadow`: Classic mode `_NFUA_WINDOW_SHAPE` -> 4/4 strips + 77px G² corners; `_NFUA_NO_WM_SHADOW=1` -> 0/4 strips.
//! - `g5_fullscreen_zero_and_idle_zero`: Fullscreen teardown (`0` redirects/strips/watches) + restore + 2s static idle (`0` compose/flush wakeups).
//! - `g6_bypass_hole_no_deepc_bleed`: Mid B with `_NET_WM_BYPASS_COMPOSITOR=1` over dark C -> A's strip NEVER paints dark C pixels over B.

use std::ffi::OsStr;
use std::fs;
use std::io::BufWriter;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nfua_ui::math_ui::{
    t91_apply_shadow_rgb, t91_edge_fade_factor, t91_edge_fade_px, t91_shadow_alpha,
    t91_shadow_pads, MAX_WINDOW_RADIUS_LPX,
};
use nfua_wm_rs::frame::{
    corner_patch_side_for_f, g2_corner_patch_side_f, shadow_bbox,
};
use nfua_wm_rs::geom::Rect;
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent,
    ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, ImageFormat,
    MapState, PropMode, Rectangle, Window, WindowClass, CLIENT_MESSAGE_EVENT,
};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const SCREEN_W: u16 = 3840;
const SCREEN_H: u16 = 2160;
const WALL_RGB: (u8, u8, u8) = (36, 52, 76);
const DARK_C_RGB: (u8, u8, u8) = (10, 12, 16);
const WHITE_RGB: (u8, u8, u8) = (255, 255, 255);
const CYAN_RGB: (u8, u8, u8) = (0, 220, 240);
const RED_RGB: (u8, u8, u8) = (230, 45, 55);
const VERIFY_PNG: &str = "/tmp/wm_shadow_stack3_verify.png";

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn spawn(mut cmd: Command) -> Self {
        // SAFETY: pre_exec sets RLIMIT_CORE=1 and PDEATHSIG before exec in forked child only.
        unsafe {
            cmd.pre_exec(|| {
                let lim = libc::rlimit { rlim_cur: 1, rlim_max: 1 };
                libc::setrlimit(libc::RLIMIT_CORE, &lim);
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn child");
        Self { child }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let pid = self.child.id() as libc::pid_t;
        if let Ok(None) = self.child.try_wait() {
            // SAFETY: signals only our own spawned child PID.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            // SAFETY: kills only our own spawned child PID.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            let _ = self.child.wait();
        }
    }
}

struct XvfbLab {
    display: &'static str,
    _xvfb: ChildGuard,
    _wm: ChildGuard,
    dir: PathBuf,
    conn: RustConnection,
    root: Window,
    root_depth: u8,
    root_visual: u32,
}

impl Drop for XvfbLab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl XvfbLab {
    fn new(display: &'static str, ui_style: &str) -> Self {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nfua-wm-stack3-{}-{id}",
            std::process::id(),
        ));
        let cfg_dir = dir.join("config");
        let cache_dir = dir.join("cache");
        let run_dir = dir.join("run");
        fs::create_dir_all(cfg_dir.join("nfua/shell")).unwrap();
        fs::create_dir_all(cfg_dir.join("nfua/frames")).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();

        fs::write(
            cfg_dir.join("nfua/shell/theme.json"),
            format!(r##"{{"apps":"dark","shell":"dark","ui_style":"{ui_style}","accent":"#38bdf8"}}"##),
        )
        .unwrap();
        fs::write(cfg_dir.join("nfua/shell/scale.json"), r#"{"scale":2.0}"#).unwrap();
        let radius = if ui_style == "classic" { 0.0 } else { MAX_WINDOW_RADIUS_LPX };
        fs::write(
            cfg_dir.join("nfua/frames/config.json"),
            serde_json::json!({
                "corner_radius": radius,
                "button_side": "right"
            })
            .to_string(),
        )
        .unwrap();

        let mut xvfb_cmd = Command::new("Xvfb");
        xvfb_cmd
            .args([
                display,
                "-noreset",
                "-screen",
                "0",
                &format!("{SCREEN_W}x{SCREEN_H}x24"),
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let xvfb = ChildGuard::spawn(xvfb_cmd);

        let deadline = Instant::now() + Duration::from_secs(5);
        let (conn, screen_num) = loop {
            if let Ok(pair) = RustConnection::connect(Some(display)) {
                break pair;
            }
            assert!(Instant::now() < deadline, "Xvfb {display} did not become ready");
            thread::sleep(Duration::from_millis(20));
        };
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let root_depth = screen.root_depth;
        let root_visual = screen.root_visual;

        paint_solid_root(&conn, root, root_depth, WALL_RGB);

        let wm_bin = env!("CARGO_BIN_EXE_nfua-wm");
        let mut wm_cmd = Command::new(wm_bin);
        wm_cmd
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", display)
            .env("HOME", &dir)
            .env("XDG_CONFIG_HOME", &cfg_dir)
            .env("XDG_CACHE_HOME", &cache_dir)
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("NFUA_HARNESS", "1")
            .env("NFUA_WM_SHADOWS", "1");
        nfua_common_rs::test_env::command_with_scale(&mut wm_cmd, "2")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let wm = ChildGuard::spawn(wm_cmd);

        let lab = Self {
            display,
            _wm: wm,
            _xvfb: xvfb,
            dir,
            conn,
            root,
            root_depth,
            root_visual,
        };
        lab.wait_wm_ready();
        lab
    }

    fn atom(&self, name: &[u8]) -> u32 {
        self.conn.intern_atom(false, name).unwrap().reply().unwrap().atom
    }

    fn cli<S: AsRef<OsStr>>(&self, args: &[S]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nfua-wm"));
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", self.display)
            .env("HOME", &self.dir)
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("XDG_RUNTIME_DIR", self.dir.join("run"))
            .env("NFUA_HARNESS", "1");
        nfua_common_rs::test_env::command_with_scale(&mut cmd, "2").args(args);
        cmd.output().expect("run nfua-wm cli")
    }

    fn status(&self) -> Value {
        let out = self.cli(&["--status"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).expect("parse --status json")
    }

    fn wait_wm_ready(&self) {
        let supporting = self.atom(b"_NET_SUPPORTING_WM_CHECK");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(r) = self.conn.get_property(false, self.root, supporting, AtomEnum::WINDOW, 0, 1) {
                if let Ok(rep) = r.reply() {
                    if rep.value_len == 1 && self.cli(&["--status"]).status.success() {
                        return;
                    }
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("nfua-wm did not become ready on {}", self.display);
    }

    fn client_status(&self, win: Window) -> Option<Value> {
        let st = self.status();
        st["clients"].as_array()?.iter().find(|c| c["window"] == win).cloned()
    }

    fn outer_rect(&self, win: Window) -> Rect {
        let c = self.client_status(win).expect("client present in --status");
        let o = c["outer"].as_array().expect("outer array");
        Rect::new(
            o[0].as_i64().unwrap() as i32,
            o[1].as_i64().unwrap() as i32,
            o[2].as_i64().unwrap() as i32,
            o[3].as_i64().unwrap() as i32,
        )
    }

    fn frame_win(&self, win: Window) -> Window {
        self.client_status(win).expect("client")["frame"].as_u64().unwrap() as Window
    }

    fn prop32(&self, win: Window, atom: u32) -> Vec<u32> {
        let rep = self.conn.get_property(false, win, atom, AtomEnum::ANY, 0, 1024).unwrap().reply().unwrap();
        rep.value32().map(|it| it.collect()).unwrap_or_default()
    }

    fn capture_root_rgb(&self, x: i32, y: i32, w: i32, h: i32) -> Vec<u8> {
        let cx = x.clamp(0, SCREEN_W as i32 - 1);
        let cy = y.clamp(0, SCREEN_H as i32 - 1);
        let cw = w.min(SCREEN_W as i32 - cx).max(1) as u16;
        let ch = h.min(SCREEN_H as i32 - cy).max(1) as u16;
        let img = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, self.root, cx as i16, cy as i16, cw, ch, !0)
            .unwrap()
            .reply()
            .unwrap();
        let mut out = Vec::with_capacity((cw as usize) * (ch as usize) * 3);
        for px in img.data.as_chunks::<4>().0 {
            out.push(px[2]);
            out.push(px[1]);
            out.push(px[0]);
        }
        out
    }

    fn root_pixel(&self, x: i32, y: i32) -> (u8, u8, u8) {
        let rgb = self.capture_root_rgb(x, y, 1, 1);
        (rgb[0], rgb[1], rgb[2])
    }

    fn live_shadow_strip_count(&self) -> usize {
        let frames: Vec<Window> = self
            .status()
            .get("clients")
            .and_then(|c| c.as_array())
            .map(|arr| arr.iter().filter_map(|c| c["frame"].as_u64().map(|f| f as Window)).collect())
            .unwrap_or_default();
        let tree = self.conn.query_tree(self.root).unwrap().reply().unwrap();
        let mut count = 0usize;
        for &child in &tree.children {
            if frames.contains(&child) {
                continue;
            }
            let Ok(attr) = self.conn.get_window_attributes(child).unwrap().reply() else { continue };
            if attr.override_redirect
                && attr.map_state == MapState::VIEWABLE
                && attr.class == WindowClass::INPUT_OUTPUT
            {
                count += 1;
            }
        }
        count
    }

    fn paint_window(&self, win: Window, w: u16, h: u16, rgb: (u8, u8, u8)) {
        let px_val = ((rgb.0 as u32) << 16) | ((rgb.1 as u32) << 8) | (rgb.2 as u32);
        let _ = self.conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().background_pixel(px_val));
        let gc = self.conn.generate_id().unwrap();
        self.conn.create_gc(gc, win, &CreateGCAux::new().foreground(px_val)).unwrap();
        self.conn.poly_fill_rectangle(win, gc, &[Rectangle { x: 0, y: 0, width: w, height: h }]).unwrap();
        self.conn.free_gc(gc).unwrap();
        self.conn.flush().unwrap();
    }

    fn spawn_window_opts(
        &self,
        bounds: Rect,
        fill_rgb: (u8, u8, u8),
        csd: bool,
        window_shape: Option<[u32; 3]>,
        no_wm_shadow: bool,
    ) -> Window {
        let (x, y, w, h) = (bounds.x, bounds.y, bounds.w as u16, bounds.h as u16);
        let win = self.conn.generate_id().unwrap();
        let px_val = ((fill_rgb.0 as u32) << 16) | ((fill_rgb.1 as u32) << 8) | (fill_rgb.2 as u32);
        self.conn
            .create_window(
                self.root_depth,
                win,
                self.root,
                x as i16,
                y as i16,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                self.root_visual,
                &CreateWindowAux::new()
                    .background_pixel(px_val)
                    .event_mask(EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY),
            )
            .unwrap();

        if csd {
            let motif = self.atom(b"_MOTIF_WM_HINTS");
            self.conn.change_property32(PropMode::REPLACE, win, motif, motif, &[2, 0, 0, 0, 0]).unwrap();
        }
        if let Some(ws) = window_shape {
            let atom_ws = self.atom(b"_NFUA_WINDOW_SHAPE");
            self.conn.change_property32(PropMode::REPLACE, win, atom_ws, AtomEnum::CARDINAL, &ws).unwrap();
        }
        if no_wm_shadow {
            let atom_no = self.atom(b"_NFUA_NO_WM_SHADOW");
            self.conn.change_property32(PropMode::REPLACE, win, atom_no, AtomEnum::CARDINAL, &[1]).unwrap();
        }
        let mut hints = [0u32; 18];
        hints[0] = (1 << 2) | (1 << 3);
        hints[1] = x as u32;
        hints[2] = y as u32;
        hints[3] = w as u32;
        hints[4] = h as u32;
        self.conn
            .change_property32(PropMode::REPLACE, win, AtomEnum::WM_NORMAL_HINTS, AtomEnum::WM_SIZE_HINTS, &hints)
            .unwrap();
        self.conn.map_window(win).unwrap();
        self.conn.flush().unwrap();

        until("window managed", || self.client_status(win).is_some());
        self.paint_window(win, w, h, fill_rgb);
        self.conn.configure_window(win, &ConfigureWindowAux::new().x(x).y(y)).unwrap();
        self.conn.flush().unwrap();
        win
    }

    fn spawn_window(&self, x: i32, y: i32, w: u16, h: u16, fill_rgb: (u8, u8, u8)) -> Window {
        self.spawn_window_opts(Rect::new(x, y, i32::from(w), i32::from(h)), fill_rgb, false, None, false)
    }

    fn send_client_message(&self, win: Window, msg_type: u32, data: [u32; 5]) {
        let ev = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: win,
            type_: msg_type,
            data: ClientMessageData::from(data),
        };
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        self.conn.send_event(false, self.root, mask, ev).unwrap();
        self.conn.flush().unwrap();
    }

    fn activate(&self, win: Window) {
        let net_active = self.atom(b"_NET_ACTIVE_WINDOW");
        self.send_client_message(win, net_active, [2, 0, 0, 0, 0]);
    }

    fn warp(&self, x: i32, y: i32) {
        xtest::fake_input(&self.conn, x11rb::protocol::xproto::MOTION_NOTIFY_EVENT, 0, x11rb::CURRENT_TIME, self.root, x as i16, y as i16, 0).unwrap();
        self.conn.sync().unwrap();
    }

    fn mouse(&self, down: bool, button: u8) {
        let ty = if down { x11rb::protocol::xproto::BUTTON_PRESS_EVENT } else { x11rb::protocol::xproto::BUTTON_RELEASE_EVENT };
        xtest::fake_input(&self.conn, ty, button, x11rb::CURRENT_TIME, self.root, 0, 0, 0).unwrap();
        self.conn.sync().unwrap();
    }

    fn corner_piece_geoms(&self, win: Window) -> Vec<(i32, i32, u16, u16)> {
        let frame = self.frame_win(win);
        let tree = self.conn.query_tree(frame).unwrap().reply().unwrap();
        let mut out = Vec::new();
        for &child in &tree.children {
            let Ok(attr) = self.conn.get_window_attributes(child).unwrap().reply() else { continue };
            if attr.map_state == MapState::VIEWABLE {
                let Ok(g) = self.conn.get_geometry(child).unwrap().reply() else { continue };
                if g.width == g.height && g.width >= 10 && g.width <= 120 {
                    out.push((i32::from(g.x), i32::from(g.y), g.width, g.height));
                }
            }
        }
        out
    }
}

fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for: {what}");
}

fn paint_solid_root(conn: &RustConnection, root: Window, depth: u8, rgb: (u8, u8, u8)) {
    let pm = conn.generate_id().unwrap();
    conn.create_pixmap(depth, pm, root, 64, 64).unwrap();
    let gc = conn.generate_id().unwrap();
    let px_val = ((rgb.0 as u32) << 16) | ((rgb.1 as u32) << 8) | (rgb.2 as u32);
    conn.create_gc(gc, pm, &CreateGCAux::new().foreground(px_val)).unwrap();
    conn.poly_fill_rectangle(pm, gc, &[Rectangle { x: 0, y: 0, width: 64, height: 64 }]).unwrap();
    conn.free_gc(gc).unwrap();
    conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().background_pixmap(pm)).unwrap();
    let xroot = conn.intern_atom(false, b"_XROOTPMAP_ID").unwrap().reply().unwrap().atom;
    conn.change_property32(PropMode::REPLACE, root, xroot, AtomEnum::PIXMAP, &[pm]).unwrap();
    conn.clear_area(false, root, 0, 0, SCREEN_W, SCREEN_H).unwrap();
    conn.flush().unwrap();
}

fn analytic_strip_t91(
    outer: Rect,
    sx: i32,
    sy: i32,
    bg: (u8, u8, u8),
    active: bool,
    side: usize,
) -> (u8, u8, u8) {
    let scale = 2.0f32;
    let pads = t91_shadow_pads(scale);
    let r_f = MAX_WINDOW_RADIUS_LPX * scale;
    let fade_px = t91_edge_fade_px(scale);
    let dist_outer = match side {
        0 => sy - (outer.y - pads.2),
        1 => (outer.bottom() + pads.3 - 1) - sy,
        2 => sx - (outer.x - pads.0),
        _ => (outer.right() + pads.1 - 1) - sx,
    };
    let fade = t91_edge_fade_factor(dist_outer, fade_px);
    let lx = (sx - outer.x) as f32 + 0.5;
    let ly = (sy - outer.y) as f32 + 0.5;
    let alpha = t91_shadow_alpha(lx, ly, outer.w as f32, outer.h as f32, r_f, scale, active, fade);
    t91_apply_shadow_rgb(bg, alpha, 0, 0)
}

fn max_rgb_diff(a: (u8, u8, u8), b: (u8, u8, u8)) -> i32 {
    (a.0 as i32 - b.0 as i32)
        .abs()
        .max((a.1 as i32 - b.1 as i32).abs())
        .max((a.2 as i32 - b.2 as i32).abs())
}

fn save_lossless_png(path: &Path, rgb: &[u8], w: u32, h: u32) {
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px in rgb.as_chunks::<3>().0 {
        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    let file = fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().unwrap();
    writer.write_image_data(&rgba).unwrap();
}

/// Sample points inside Top[0], Bottom[1], Left[2], Right[3] straight shadow spans of `outer`.
fn four_strip_sample_points(outer: Rect, patch: i32) -> [(i32, i32, usize); 4] {
    let mid_x = outer.x + outer.w / 2;
    let mid_y = (outer.y + outer.h / 2).max(outer.y + patch + 20);
    [
        (mid_x, outer.y - 4, 0),
        (mid_x, outer.bottom() + 6, 1),
        (outer.x - 6, mid_y, 2),
        (outer.right() + 6, mid_y, 3),
    ]
}

#[test]
fn g1_stack3_no_stale_bleed() {
    let lab = XvfbLab::new(":140", "modern");
    let r_f = MAX_WINDOW_RADIUS_LPX * 2.0;
    let patch = g2_corner_patch_side_f(r_f);

    // Order 1: Dark Bot C -> White Mid B -> White Top A (each strictly nested inside the lower one's interior).
    let win_c = lab.spawn_window(260, 180, 1400, 1000, DARK_C_RGB);
    until("C settled", || {
        lab.client_status(win_c).is_some_and(|c| c["corner_phase"] == "modern_settled_aa" && c["shadow_strips"] == 4)
    });
    let win_b = lab.spawn_window(480, 320, 1000, 760, WHITE_RGB);
    until("B settled", || {
        lab.client_status(win_b).is_some_and(|c| c["corner_phase"] == "modern_settled_aa" && c["shadow_strips"] == 4)
    });
    let win_a = lab.spawn_window(700, 460, 620, 480, WHITE_RGB);
    until("A settled", || {
        lab.client_status(win_a).is_some_and(|c| c["corner_phase"] == "modern_settled_aa" && c["shadow_strips"] == 4)
    });

    let c_outer = lab.outer_rect(win_c);
    let b_outer = lab.outer_rect(win_b);
    let a_outer = lab.outer_rect(win_a);
    for (sx, sy, side) in four_strip_sample_points(a_outer, patch) {
        assert!(
            sx >= b_outer.x + 8 && sx < b_outer.right() - 8 && sy >= b_outer.y + 80 && sy < b_outer.bottom() - 8,
            "sample ({sx},{sy}) must lie over B's white interior {b_outer:?}"
        );
        let got = lab.root_pixel(sx, sy);
        let exp = analytic_strip_t91(a_outer, sx, sy, WHITE_RGB, true, side);
        let diff = max_rgb_diff(got, exp);
        assert!(
            diff <= 2,
            "G1 Order1 strip {side} bleed at ({sx},{sy}): got={got:?} exp={exp:?} diff={diff}"
        );
    }

    // Save native 200% lossless verification PNG of the 3-window Dark-C / White-B / White-A stack!
    let pads = t91_shadow_pads(2.0);
    let c_bbox = shadow_bbox(c_outer, pads);
    let shot_x = (c_bbox.x - 24).max(0);
    let shot_y = (c_bbox.y - 24).max(0);
    let shot_w = (c_bbox.w + 48).min(SCREEN_W as i32 - shot_x);
    let shot_h = (c_bbox.h + 48).min(SCREEN_H as i32 - shot_y);
    let shot_rgb = lab.capture_root_rgb(shot_x, shot_y, shot_w, shot_h);
    save_lossless_png(Path::new(VERIFY_PNG), &shot_rgb, shot_w as u32, shot_h as u32);

    // Order 2: Map Dark C -> White A (top) -> then map White B underneath A (occluded lease!).
    lab.conn.destroy_window(win_b).unwrap();
    lab.conn.flush().unwrap();
    until("B destroyed", || lab.client_status(win_b).is_none());

    // Spawn B2 and immediately restack A above B2 so B2 gets leased while occluded by A.
    let win_b2 = lab.spawn_window(480, 320, 1000, 760, WHITE_RGB);
    until("B2 settled", || {
        lab.client_status(win_b2).is_some_and(|c| c["corner_phase"] == "modern_settled_aa")
    });
    lab.activate(win_a);
    until("A raised above B2 and settled", || {
        lab.status()["active"] == win_a
            && lab.client_status(win_a).is_some_and(|c| c["corner_phase"] == "modern_settled_aa" && c["shadow_strips"] == 4)
    });
    let a_outer2 = lab.outer_rect(win_a);
    for (sx, sy, side) in four_strip_sample_points(a_outer2, patch) {
        let got = lab.root_pixel(sx, sy);
        let exp = analytic_strip_t91(a_outer2, sx, sy, WHITE_RGB, true, side);
        let diff = max_rgb_diff(got, exp);
        assert!(
            diff <= 2,
            "G1 Order2 strip {side} bleed at ({sx},{sy}): got={got:?} exp={exp:?} diff={diff}"
        );
    }
}

#[test]
fn g2_dynamic_underlay_repaint() {
    let lab = XvfbLab::new(":141", "modern");
    let r_f = MAX_WINDOW_RADIUS_LPX * 2.0;
    let patch = g2_corner_patch_side_f(r_f);

    let _win_c = lab.spawn_window(260, 180, 1400, 1000, DARK_C_RGB);
    let win_b = lab.spawn_window(480, 320, 1000, 760, WHITE_RGB);
    let win_a = lab.spawn_window(700, 460, 620, 480, WHITE_RGB);
    until("3-stack settled", || {
        lab.client_status(win_a).is_some_and(|c| c["corner_phase"] == "modern_settled_aa" && c["shadow_strips"] == 4)
    });

    let a_outer = lab.outer_rect(win_a);
    let pts = four_strip_sample_points(a_outer, patch);

    for (label, color) in [("cyan", CYAN_RGB), ("red", RED_RGB)] {
        lab.paint_window(win_b, 1000, 760, color);
        let t0 = Instant::now();
        until(&format!("A's 4 strips reflect {label} within <= 2 LSB"), || {
            pts.iter().all(|&(sx, sy, side)| {
                let got = lab.root_pixel(sx, sy);
                let exp = analytic_strip_t91(a_outer, sx, sy, color, true, side);
                max_rgb_diff(got, exp) <= 2
            })
        });
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "G2 {label} repaint took too long: {:?}",
            t0.elapsed()
        );
    }
}

#[test]
fn g3_restack_and_lower_drag() {
    let lab = XvfbLab::new(":142", "modern");
    let r_f = MAX_WINDOW_RADIUS_LPX * 2.0;
    let patch = g2_corner_patch_side_f(r_f);

    let _win_c = lab.spawn_window(240, 160, 1400, 1000, DARK_C_RGB);
    let win_b = lab.spawn_window(420, 300, 900, 700, WHITE_RGB);
    let win_a = lab.spawn_window(660, 420, 560, 420, WHITE_RGB);
    until("stack ready", || {
        lab.client_status(win_a).is_some_and(|c| c["corner_phase"] == "modern_settled_aa")
    });

    // 1. Raise B above A -> B casts shadow on A; raise A back above B -> A casts shadow on B.
    lab.activate(win_b);
    until("B raised and settled above A", || {
        lab.status()["active"] == win_b
            && lab.client_status(win_b).is_some_and(|c| c["corner_phase"] == "modern_settled_aa")
    });
    let a_rect = lab.outer_rect(win_a);
    let b_rect = lab.outer_rect(win_b);
    // Inside A's interior, B is above A so B's white interior shows without A's shadow over it.
    assert_eq!(lab.root_pixel(a_rect.x - 6, a_rect.y + patch + 40), WHITE_RGB);

    lab.activate(win_a);
    until("A raised back above B", || {
        lab.status()["active"] == win_a
            && lab.client_status(win_a).is_some_and(|c| c["corner_phase"] == "modern_settled_aa")
    });
    for (sx, sy, side) in four_strip_sample_points(a_rect, patch) {
        let got = lab.root_pixel(sx, sy);
        let exp = analytic_strip_t91(a_rect, sx, sy, WHITE_RGB, true, side);
        assert!(max_rgb_diff(got, exp) <= 2, "G3 re-raise strip {side}: got={got:?} exp={exp:?}");
    }

    // 2. Move B programmatically underneath A (shift B right so A's left strip crosses from C onto B!).
    let b_new_x = a_rect.x + 180;
    lab.conn
        .configure_window(win_b, &ConfigureWindowAux::new().x(b_new_x).y(b_rect.y))
        .unwrap();
    lab.conn.flush().unwrap();
    until("B moved under A", || lab.outer_rect(win_b).x == b_new_x);
    // A's Left strip now lies over DARK_C, while A's Right strip still lies over WHITE_RGB!
    let sy = a_rect.y + patch + 80;
    let got_left_over_c = lab.root_pixel(a_rect.x - 6, sy);
    let exp_left_over_c = analytic_strip_t91(a_rect, a_rect.x - 6, sy, DARK_C_RGB, true, 2);
    assert!(
        max_rgb_diff(got_left_over_c, exp_left_over_c) <= 2,
        "G3 lower move left-over-C: got={got_left_over_c:?} exp={exp_left_over_c:?}"
    );
    let got_right_over_b = lab.root_pixel(a_rect.right() + 6, sy);
    let exp_right_over_b = analytic_strip_t91(a_rect, a_rect.right() + 6, sy, WHITE_RGB, true, 3);
    assert!(
        max_rgb_diff(got_right_over_b, exp_right_over_b) <= 2,
        "G3 lower move right-over-B: got={got_right_over_b:?} exp={exp_right_over_b:?}"
    );

    // 3. Drag A across C/B boundary so A's Bottom & Top strips span dark C (left) and white B (right)!
    let b_now = lab.outer_rect(win_b);
    let grab_x = a_rect.x + 100;
    let grab_y = a_rect.y + 24;
    let target_a_x = b_now.x - a_rect.w / 2;
    let dx = target_a_x - a_rect.x;
    lab.warp(grab_x, grab_y);
    lab.mouse(true, 1);
    thread::sleep(Duration::from_millis(20));
    for step in 1..=20 {
        lab.warp(grab_x + (dx * step) / 20, grab_y);
        thread::sleep(Duration::from_millis(6));
    }
    lab.mouse(false, 1);

    until("dragged A settled on C/B boundary", || {
        lab.client_status(win_a).is_some_and(|c| c["corner_phase"] == "modern_settled_aa")
    });
    let a_split = lab.outer_rect(win_a);
    // Top & Bottom strips span C (left of b_now.x) and B (right of b_now.x)!
    let left_x = b_now.x - 24;
    let right_x = b_now.x + 24;
    assert!(left_x > a_split.x + patch && right_x < a_split.right() - patch);
    for (label, sx, bg) in [
        ("bot-over-C", left_x, DARK_C_RGB),
        ("bot-over-B", right_x, WHITE_RGB),
    ] {
        let sy_b = a_split.bottom() + 6;
        let got = lab.root_pixel(sx, sy_b);
        let exp = analytic_strip_t91(a_split, sx, sy_b, bg, true, 1);
        assert!(max_rgb_diff(got, exp) <= 2, "G3 split {label}: got={got:?} exp={exp:?}");
    }
    // Verify 0 corner-epoch seam: outer corner vertex pixels match T91(C) on left and T91(B) on right!
    let got_tl = lab.root_pixel(a_split.x, a_split.y);
    let exp_tl = analytic_strip_t91(a_split, a_split.x, a_split.y, DARK_C_RGB, true, 0);
    assert!(max_rgb_diff(got_tl, exp_tl) <= 2, "G3 TL corner seam over C: got={got_tl:?} exp={exp_tl:?}");
    let got_tr = lab.root_pixel(a_split.right() - 1, a_split.y);
    let exp_tr = analytic_strip_t91(a_split, a_split.right() - 1, a_split.y, WHITE_RGB, true, 0);
    assert!(max_rgb_diff(got_tr, exp_tr) <= 2, "G3 TR corner seam over B: got={got_tr:?} exp={exp_tr:?}");
}

#[test]
fn g4_classic_optin_and_no_wm_shadow() {
    let lab = XvfbLab::new(":143", "classic");

    // Verify _NFUA_HALO_SHADOWS is advertised in _NET_SUPPORTED.
    let supported = lab.prop32(lab.root, lab.atom(b"_NET_SUPPORTED"));
    let halo_atom = lab.atom(b"_NFUA_HALO_SHADOWS");
    assert!(supported.contains(&halo_atom), "_NFUA_HALO_SHADOWS must be in _NET_SUPPORTED");

    // 1. Plain window in Classic mode -> 0/4 shadow strips.
    let plain = lab.spawn_window_opts(Rect::new(200, 200, 500, 400), WHITE_RGB, false, None, false);
    until("plain window has 0/4 strips in Classic", || {
        lab.client_status(plain).is_some_and(|c| c["shadow_strips"] == 0 && c["corner_phase"] == "none")
    });

    // 2. CSD window publishing _NFUA_WINDOW_SHAPE = [47200, 1, 1] -> 4/4 strips + 77px G² corners!
    let optin = lab.spawn_window_opts(
        Rect::new(900, 240, 600, 420),
        WHITE_RGB,
        true,
        Some([47_200, 1, 1]),
        false,
    );
    let csd_atom = lab.atom(b"_NFUA_CSD_RADIUS");
    until("Classic opt-in receives 4/4 strips and modern_settled_aa G² corners", || {
        lab.prop32(optin, csd_atom) == vec![47]
            && lab.client_status(optin).is_some_and(|c| {
                c["shadow_strips"] == 4
                    && c["shadows_shown"] == true
                    && c["corner_phase"] == "modern_settled_aa"
                    && c["rounded"] == 47
            })
    });
    let expected_patch = corner_patch_side_for_f(47.2, true);
    assert_eq!(expected_patch, 77);
    let pieces = lab.corner_piece_geoms(optin);
    assert_eq!(pieces.len(), 4, "must map 4 corner pieces");
    for (_, _, pw, ph) in &pieces {
        assert_eq!((*pw, *ph), (77, 77), "G² corner pieces must be 77x77 @ 2x");
    }

    // 3. Window publishing _NFUA_NO_WM_SHADOW = 1 gets 0/4 strips even with _NFUA_WINDOW_SHAPE!
    let suppressed = lab.spawn_window_opts(
        Rect::new(1700, 240, 500, 400),
        WHITE_RGB,
        true,
        Some([47_200, 1, 1]),
        true,
    );
    until("NO_WM_SHADOW=1 suppresses all 4 strips", || {
        lab.client_status(suppressed).is_some_and(|c| {
            c["shadow_strips"] == 0 && c["shadows_shown"] == false
        })
    });

    // 4. Dynamic PropertyNotify: setting _NFUA_NO_WM_SHADOW=1 on optin hides its 4 strips -> 0/4!
    let no_atom = lab.atom(b"_NFUA_NO_WM_SHADOW");
    lab.conn.change_property32(PropMode::REPLACE, optin, no_atom, AtomEnum::CARDINAL, &[1]).unwrap();
    lab.conn.flush().unwrap();
    until("PropertyNotify _NFUA_NO_WM_SHADOW=1 hides optin strips", || {
        lab.client_status(optin).is_some_and(|c| c["shadow_strips"] == 0 && c["shadows_shown"] == false)
    });
    lab.conn.change_property32(PropMode::REPLACE, optin, no_atom, AtomEnum::CARDINAL, &[0]).unwrap();
    lab.conn.flush().unwrap();
    until("PropertyNotify _NFUA_NO_WM_SHADOW=0 restores optin strips", || {
        lab.client_status(optin).is_some_and(|c| c["shadow_strips"] == 4 && c["shadows_shown"] == true)
    });
}

#[test]
fn g5_fullscreen_zero_and_idle_zero() {
    let lab = XvfbLab::new(":144", "modern");
    let r_f = MAX_WINDOW_RADIUS_LPX * 2.0;
    let patch = g2_corner_patch_side_f(r_f);

    let win_c = lab.spawn_window(260, 180, 1400, 1000, DARK_C_RGB);
    let win_b = lab.spawn_window(480, 320, 1000, 760, WHITE_RGB);
    let win_a = lab.spawn_window(700, 460, 620, 480, WHITE_RGB);
    until("3-stack settled", || {
        lab.client_status(win_a).is_some_and(|c| c["corner_phase"] == "modern_settled_aa" && c["shadow_strips"] == 4)
            && lab.client_status(win_b).is_some_and(|c| c["shadow_strips"] == 4)
            && lab.client_status(win_c).is_some_and(|c| c["shadow_strips"] == 4)
    });

    // Hold static 3-window stack for 2s -> 0 idle halo flushes/timers/composes!
    thread::sleep(Duration::from_millis(80));
    let st_idle0 = lab.status();
    let compose0 = st_idle0["halo_compose_count"].as_u64().unwrap();
    assert_eq!(st_idle0["halo_flush_pending"], false);
    thread::sleep(Duration::from_millis(2050));
    let st_idle1 = lab.status();
    assert_eq!(st_idle1["halo_flush_pending"], false, "idle stack must have no pending flush");
    assert_eq!(
        st_idle1["halo_compose_count"].as_u64().unwrap(),
        compose0,
        "2s static idle must perform 0 halo composes"
    );

    // Map fullscreen window -> 0 redirects, 0 mapped strips, 0 damage watches!
    let fs_win = lab.spawn_window(100, 100, 800, 600, (16, 18, 22));
    let net_wm_state = lab.atom(b"_NET_WM_STATE");
    let net_wm_fs = lab.atom(b"_NET_WM_STATE_FULLSCREEN");
    lab.send_client_message(fs_win, net_wm_state, [1, net_wm_fs, 0, 1, 0]);
    until("fullscreen zeroes redirects, strips, and damage watches", || {
        let st = lab.status();
        st["fullscreen_active"] == true
            && st["halo_redirects"] == 0
            && st["halo_underlays"] == 0
            && st["halo_damage_watches"] == 0
            && lab.live_shadow_strip_count() == 0
    });

    // Unmap/destroy fullscreen window -> 3-window stack restores cleanly!
    lab.conn.destroy_window(fs_win).unwrap();
    lab.conn.flush().unwrap();
    until("unmap fullscreen restores 3-stack shadows", || {
        lab.status()["fullscreen_active"] == false
            && lab.client_status(win_a).is_some_and(|c| c["shadow_strips"] == 4 && c["shadows_shown"] == true)
            && lab.client_status(win_b).is_some_and(|c| c["shadow_strips"] == 4 && c["shadows_shown"] == true)
            && lab.client_status(win_c).is_some_and(|c| c["shadow_strips"] == 4 && c["shadows_shown"] == true)
            && lab.live_shadow_strip_count() == 12
    });
    let a_outer = lab.outer_rect(win_a);
    for (sx, sy, side) in four_strip_sample_points(a_outer, patch) {
        let got = lab.root_pixel(sx, sy);
        let exp = analytic_strip_t91(a_outer, sx, sy, WHITE_RGB, true, side);
        assert!(max_rgb_diff(got, exp) <= 2, "G5 restore strip {side}: got={got:?} exp={exp:?}");
    }
}

#[test]
fn g6_bypass_hole_no_deepc_bleed() {
    let lab = XvfbLab::new(":145", "modern");
    let r_f = MAX_WINDOW_RADIUS_LPX * 2.0;
    let patch = g2_corner_patch_side_f(r_f);

    let _win_c = lab.spawn_window(200, 160, 1500, 1050, DARK_C_RGB);
    let win_b = lab.spawn_window(560, 300, 900, 760, WHITE_RGB);
    let bypass_atom = lab.atom(b"_NET_WM_BYPASS_COMPOSITOR");
    lab.conn.change_property32(PropMode::REPLACE, win_b, bypass_atom, AtomEnum::CARDINAL, &[1]).unwrap();
    lab.conn.flush().unwrap();

    // Place A straddling B's left edge so A's Left strip is over dark C, while A's Top/Bottom/Right
    // strips overlap bypass B!
    let win_a = lab.spawn_window(460, 420, 620, 460, WHITE_RGB);
    until("bypass B + A settled", || {
        lab.client_status(win_a).is_some_and(|c| c["shadow_strips"] == 4 && c["corner_phase"] == "modern_settled_aa")
    });

    let b_outer = lab.outer_rect(win_b);
    let a_outer = lab.outer_rect(win_a);

    // Over bypass B (right of b_outer.x): A's Top, Bottom, and Right strips MUST NEVER bleed dark C!
    let over_b_points = [
        (b_outer.x + 120, a_outer.y - 4),
        (b_outer.x + 120, a_outer.bottom() + 6),
        (a_outer.right() + 6, a_outer.y + patch + 60),
    ];
    for (sx, sy) in over_b_points {
        assert!(b_outer.contains(sx, sy), "({sx},{sy}) must lie inside bypass B {b_outer:?}");
        let got = lab.root_pixel(sx, sy);
        assert_eq!(
            got, WHITE_RGB,
            "G6 bypass hole: dark C bled through bypass B at ({sx},{sy}): got={got:?}"
        );
    }

    // Over dark C (left of b_outer.x): A's Left strip still draws T91(DARK_C) cleanly!
    let left_sx = a_outer.x - 6;
    let left_sy = a_outer.y + patch + 60;
    assert!(left_sx < b_outer.x);
    let got_c = lab.root_pixel(left_sx, left_sy);
    let exp_c = analytic_strip_t91(a_outer, left_sx, left_sy, DARK_C_RGB, true, 2);
    assert!(max_rgb_diff(got_c, exp_c) <= 2, "G6 left over C: got={got_c:?} exp={exp_c:?}");

    // Clear _NET_WM_BYPASS_COMPOSITOR=0 on B -> B is leased and A's shadow over B renders T91(WHITE)!
    lab.conn.change_property32(PropMode::REPLACE, win_b, bypass_atom, AtomEnum::CARDINAL, &[0]).unwrap();
    lab.conn.flush().unwrap();
    let probe_x = b_outer.x + 120;
    let probe_y = a_outer.bottom() + 6;
    let exp_b = analytic_strip_t91(a_outer, probe_x, probe_y, WHITE_RGB, true, 1);
    until("clearing BYPASS restores T91(B) over B", || {
        max_rgb_diff(lab.root_pixel(probe_x, probe_y), exp_b) <= 2
    });
}
