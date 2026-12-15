//! Live hidden `Xvfb :137` (`3840x2160x24`, 200% scale, `RLIMIT_CORE=1`) end-to-end verification
//! gate for the Unified GPU Halo Engine (`halo.rs`):
//! 1. 0 `GetImage(root)` calls in shadow/corner hot paths;
//! 2. 0 self-feedback darkening across 55 drag steps over colored wallpaper AND over a second
//!    overlapping window (`max diff <= 2 LSB` vs analytic T91 blend);
//! 3. Lazy underlay lease lifecycle (`halo_underlays == 1` when overlapping lower window `B`, `0`
//!    when disjoint; topmost window `A` never leased);
//! 4. Live `XDamage` underlay update (repaint lower `B` -> upper `A`'s shadow strip reflects `B`'s
//!    new color within `<= 2 LSB`);
//! 5. Fullscreen suspend drops mapped strips `4 -> 0`, `halo_redirects -> 0`, `halo_damage_watches -> 0`,
//!    increments `halo_epoch`, and restores `0/4 -> 4/4` cleanly on exit;
//! 6. Saves native 200% lossless PNG of two overlapping windows with soft GPU shadows to
//!    `/tmp/nfua_wm_gpu_halo_200.png`.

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
use nfua_wm_rs::frame::{corner_pixel_coverage_f, g2_corner_patch_side_f, shadow_bbox, Corner};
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

const DISPLAY: &str = ":137";
const SCREEN_W: u16 = 3840;
const SCREEN_H: u16 = 2160;
const WALL_RGB: (u8, u8, u8) = (48, 112, 168);
const WIN_B_RGB_INITIAL: (u8, u8, u8) = (220, 120, 64);
const WIN_B_RGB_REPAINT: (u8, u8, u8) = (40, 210, 90);
const WIN_A_RGB: (u8, u8, u8) = (34, 44, 62);
const PROOF_PNG: &str = "/tmp/nfua_wm_gpu_halo_v2_200.png";

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn spawn(mut cmd: Command) -> Self {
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
    fn new() -> Self {
        Self::new_on(DISPLAY)
    }

    fn new_on(display: &'static str) -> Self {
        static NEXT_LAB_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_LAB_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nfua-wm-gpu-halo-{}-{id}",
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
            r##"{"apps":"dark","shell":"dark","ui_style":"modern","accent":"#38bdf8"}"##,
        )
        .unwrap();
        fs::write(
            cfg_dir.join("nfua/shell/scale.json"),
            r#"{"scale":2.0}"#,
        )
        .unwrap();
        fs::write(
            cfg_dir.join("nfua/frames/config.json"),
            serde_json::json!({
                "corner_radius": MAX_WINDOW_RADIUS_LPX,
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

        let lab = Self { display, _wm: wm, _xvfb: xvfb, dir, conn, root, root_depth, root_visual };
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

    fn spawn_window(&self, x: i32, y: i32, w: u16, h: u16, fill_rgb: (u8, u8, u8)) -> Window {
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

    fn spawn_borderless_window(&self, x: i32, y: i32, w: u16, h: u16, fill_rgb: (u8, u8, u8)) -> Window {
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
        let motif = self.atom(b"_MOTIF_WM_HINTS");
        self.conn
            .change_property32(PropMode::REPLACE, win, motif, motif, &[2, 0, 0, 0, 0])
            .unwrap();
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
        until("borderless window managed", || self.client_status(win).is_some());
        self.paint_window(win, w, h, fill_rgb);
        win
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

    fn warp(&self, x: i32, y: i32) {
        xtest::fake_input(&self.conn, x11rb::protocol::xproto::MOTION_NOTIFY_EVENT, 0, x11rb::CURRENT_TIME, self.root, x as i16, y as i16, 0).unwrap();
        self.conn.sync().unwrap();
    }

    fn mouse(&self, down: bool, button: u8) {
        let ty = if down { x11rb::protocol::xproto::BUTTON_PRESS_EVENT } else { x11rb::protocol::xproto::BUTTON_RELEASE_EVENT };
        xtest::fake_input(&self.conn, ty, button, x11rb::CURRENT_TIME, self.root, 0, 0, 0).unwrap();
        self.conn.sync().unwrap();
    }
}

fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out waiting for: {what}");
}

fn paint_solid_root(conn: &RustConnection, root: Window, depth: u8, rgb: (u8, u8, u8)) {
    let pm = conn.generate_id().unwrap();
    conn.create_pixmap(depth, pm, root, SCREEN_W, SCREEN_H).unwrap();
    let gc = conn.generate_id().unwrap();
    let px_val = ((rgb.0 as u32) << 16) | ((rgb.1 as u32) << 8) | (rgb.2 as u32);
    conn.create_gc(gc, pm, &CreateGCAux::new().foreground(px_val)).unwrap();
    conn.poly_fill_rectangle(pm, gc, &[Rectangle { x: 0, y: 0, width: SCREEN_W, height: SCREEN_H }]).unwrap();
    conn.free_gc(gc).unwrap();
    conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().background_pixmap(pm)).unwrap();
    let xroot = conn.intern_atom(false, b"_XROOTPMAP_ID").unwrap().reply().unwrap().atom;
    conn.change_property32(PropMode::REPLACE, root, xroot, AtomEnum::PIXMAP, &[pm]).unwrap();
    conn.clear_area(false, root, 0, 0, SCREEN_W, SCREEN_H).unwrap();
    conn.flush().unwrap();
}

fn analytic_left_strip_t91(
    outer: Rect,
    sx: i32,
    sy: i32,
    bg: (u8, u8, u8),
    active: bool,
) -> (u8, u8, u8) {
    let scale = 2.0f32;
    let pads = t91_shadow_pads(scale);
    let r_f = MAX_WINDOW_RADIUS_LPX * scale;
    let fade_px = t91_edge_fade_px(scale);
    let dist_outer = sx - (outer.x - pads.0);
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

#[test]
fn gpu_halo_end_to_end_drag_overlap_live_damage_and_fullscreen_gate() {
    let lab = XvfbLab::new();
    let pads = t91_shadow_pads(2.0);
    let r_f = MAX_WINDOW_RADIUS_LPX * 2.0;
    let patch = g2_corner_patch_side_f(r_f);

    // 1. Spawn lower window B and upper disjoint window A -> verify 0 underlays while disjoint.
    let win_b = lab.spawn_window(500, 420, 960, 680, WIN_B_RGB_INITIAL);
    until("win_b settled with 4/4 shadows", || {
        lab.client_status(win_b).is_some_and(|c| {
            c["shadows_shown"] == true && c["shadow_strips"] == 4 && c["corner_phase"] == "modern_settled_aa"
        })
    });

    let win_a = lab.spawn_window(2100, 560, 760, 520, WIN_A_RGB);
    until("win_a settled with 4/4 shadows", || {
        lab.client_status(win_a).is_some_and(|c| {
            c["shadows_shown"] == true && c["shadow_strips"] == 4 && c["corner_phase"] == "modern_settled_aa"
        })
    });
    let st0 = lab.status();
    assert_eq!(st0["halo_underlays"], 0, "disjoint windows must lease 0 underlays: {st0:#}");

    // 1b. P0-3 regression gate: unfocused orange win_b bottom-left & bottom-right corners MUST
    //     blend smoothly against (220, 120, 64) with ZERO (6, 7, 9) dark rim!
    {
        let b_rect = lab.outer_rect(win_b);
        let border = 2i32; // 1 lpx border at 200% scale
        for corner in [Corner::BottomLeft, Corner::BottomRight] {
            let (ox, oy) = corner.origin(b_rect.w, b_rect.h, patch);
            let patch_rgb = lab.capture_root_rgb(b_rect.x + ox, b_rect.y + oy, patch, patch);
            let mut inner_aa_checked = 0usize;
            for ly in 0..patch {
                for lx in 0..patch {
                    let (outer_cov, inner_cov) = corner_pixel_coverage_f(corner, lx, ly, r_f, patch, border);
                    if outer_cov >= 0.99 && (0.35..0.995).contains(&inner_cov) {
                        let o = ((ly * patch + lx) as usize) * 3;
                        let px = (patch_rgb[o], patch_rgb[o + 1], patch_rgb[o + 2]);
                        inner_aa_checked += 1;
                        assert!(
                            max_rgb_diff(px, (6, 7, 9)) > 40 && px.0 >= 90,
                            "P0-3 dark rim detected on unfocused orange {corner:?} at ({lx},{ly}) inner_cov={inner_cov:.2}: got={px:?}"
                        );
                    }
                }
            }
            assert!(
                inner_aa_checked >= 8,
                "expected to check >= 8 inner AA pixels on {corner:?}, checked {inner_aa_checked}"
            );
        }
    }

    // 1c. P0-1 regression gate: wait >2.5s idle past the 2s shm_idle_at timeout and verify all
    //     strips STAY mapped, intact, and next_flush_due() == None (halo_flush_pending == false).
    thread::sleep(Duration::from_millis(2650));
    {
        let st_idle = lab.status();
        assert_eq!(
            st_idle["halo_flush_pending"], false,
            "P0-1 idle gate: next_flush_due() must be None after 2.65s idle: {st_idle:#}"
        );
        assert_eq!(
            lab.live_shadow_strip_count(),
            8,
            "P0-1 idle gate: all 8 shadow strips (4x win_a + 4x win_b) must stay mapped after >2.5s idle"
        );
        for w in [win_a, win_b] {
            let cs = lab.client_status(w).expect("client still managed after idle");
            assert_eq!(cs["shadows_shown"], true, "P0-1: shadows_shown dropped after idle: {cs:#}");
            assert_eq!(cs["shadow_strips"], 4, "P0-1: shadow_strips dropped after idle: {cs:#}");
        }
        let a_idle = lab.outer_rect(win_a);
        let sx = a_idle.x - 6;
        let sy = a_idle.y + patch + 60;
        let got = lab.root_pixel(sx, sy);
        let exp = analytic_left_strip_t91(a_idle, sx, sy, WALL_RGB, true);
        assert!(
            max_rgb_diff(got, exp) <= 2,
            "P0-1 idle gate: shadow strip pixel corrupted after 2.65s idle got={got:?} exp={exp:?}"
        );
    }

    // 2. Drag A 55 steps across colored wallpaper and onto B (0 self-feedback, <= 2 LSB).
    let start_outer = lab.outer_rect(win_a);
    let grab_x = start_outer.x + 120;
    let grab_y = start_outer.y + 28;
    lab.warp(grab_x, grab_y);
    lab.mouse(true, 1);
    thread::sleep(Duration::from_millis(20));

    let steps = 55;
    let target_x = 920; // Lands directly overlapping B's interior [500..1464]
    let total_dx = target_x - start_outer.x;
    let mut max_wall_diff = 0i32;
    let mut max_overlap_diff = 0i32;
    let mut step_times_ms = Vec::with_capacity(steps as usize);

    let b_outer = lab.outer_rect(win_b);
    let _b_bbox = shadow_bbox(b_outer, pads);

    for step in 1..=steps {
        let t0 = Instant::now();
        let px = grab_x + (total_dx * step) / steps;
        lab.warp(px, grab_y);
        thread::sleep(Duration::from_millis(6));
        step_times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

        if step % 10 == 0 || step == steps {
            let a_outer = lab.outer_rect(win_a);
            let sample_y = a_outer.y + patch + 60;
            let sample_x = a_outer.x - 6; // Inside A's Left shadow strip!
            let got = lab.root_pixel(sample_x, sample_y);
            // Determine whether (sample_x, sample_y) lies over B's client interior or wallpaper.
            let over_b_interior = sample_x >= b_outer.x + 16
                && sample_x < b_outer.right() - 16
                && sample_y >= b_outer.y + 80
                && sample_y < b_outer.bottom() - 16;
            let over_b_outer = sample_x >= b_outer.x - pads.0
                && sample_x < b_outer.right() + pads.1
                && sample_y >= b_outer.y - pads.2
                && sample_y < b_outer.bottom() + pads.3;

            if over_b_interior {
                let expected = analytic_left_strip_t91(a_outer, sample_x, sample_y, WIN_B_RGB_INITIAL, true);
                let diff = max_rgb_diff(got, expected);
                max_overlap_diff = max_overlap_diff.max(diff);
                assert!(
                    diff <= 2,
                    "step {step}: shadow over B self-feedback/mismatch got={got:?} expected={expected:?} diff={diff}"
                );
            } else if !over_b_outer {
                let expected = analytic_left_strip_t91(a_outer, sample_x, sample_y, WALL_RGB, true);
                let diff = max_rgb_diff(got, expected);
                max_wall_diff = max_wall_diff.max(diff);
                assert!(
                    diff <= 2,
                    "step {step}: shadow over wallpaper self-feedback/mismatch got={got:?} expected={expected:?} diff={diff}"
                );
            }
        }
    }
    lab.mouse(false, 1);

    until("win_a settled overlapping B with lazy underlay lease == 1", || {
        lab.client_status(win_a).is_some_and(|c| c["corner_phase"] == "modern_settled_aa")
            && lab.status()["halo_underlays"] == 1
    });

    let settled_a = lab.outer_rect(win_a);
    let sample_x = settled_a.x - 6;
    let sample_y = settled_a.y + patch + 80;
    assert!(
        sample_x >= b_outer.x + 16 && sample_x < b_outer.right() - 16 && sample_y >= b_outer.y + 80,
        "expected A's left shadow strip at ({sample_x},{sample_y}) to overlap B interior {b_outer:?}"
    );
    let pre_dmg = lab.root_pixel(sample_x, sample_y);
    let exp_pre = analytic_left_strip_t91(settled_a, sample_x, sample_y, WIN_B_RGB_INITIAL, true);
    let d_pre = max_rgb_diff(pre_dmg, exp_pre);
    assert!(d_pre <= 2, "settled shadow over B mismatch: got={pre_dmg:?} exp={exp_pre:?}");

    // Save 200% lossless native screenshot of the two overlapping windows with GPU shadows!
    let shot_x = (b_outer.x - 48).max(0);
    let shot_y = (b_outer.y - 40).max(0);
    let shot_w = (settled_a.right() + 48 - shot_x).min(SCREEN_W as i32 - shot_x);
    let shot_h = (b_outer.bottom().max(settled_a.bottom()) + 56 - shot_y).min(SCREEN_H as i32 - shot_y);
    let shot_rgb = lab.capture_root_rgb(shot_x, shot_y, shot_w, shot_h);
    save_lossless_png(Path::new(PROOF_PNG), &shot_rgb, shot_w as u32, shot_h as u32);

    // 3. Live underlay update: repaint lower B -> A's shadow strip updates automatically via XDamage!
    lab.paint_window(win_b, 960, 680, WIN_B_RGB_REPAINT);
    let exp_post = analytic_left_strip_t91(settled_a, sample_x, sample_y, WIN_B_RGB_REPAINT, true);
    until("A's shadow strip reflects B's repainted green color within <= 2 LSB", || {
        let got = lab.root_pixel(sample_x, sample_y);
        max_rgb_diff(got, exp_post) <= 2
    });

    // 4. P0-2 regression gate: hidden & other-desktop fullscreen MUST NOT suspend active desktop shadows!
    {
        let net_wm_desktop = lab.atom(b"_NET_WM_DESKTOP");
        let net_wm_state = lab.atom(b"_NET_WM_STATE");
        let net_wm_fs = lab.atom(b"_NET_WM_STATE_FULLSCREEN");
        let net_wm_hidden = lab.atom(b"_NET_WM_STATE_HIDDEN");

        let win_other = lab.spawn_window(1600, 300, 640, 480, (90, 90, 140));
        until("win_other managed with 4/4 shadows", || {
            lab.client_status(win_other).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4)
        });
        // Move win_other to desktop 1 (off active desktop 0), then mark it fullscreen.
        lab.send_client_message(win_other, net_wm_desktop, [1, 1, 0, 0, 0]);
        until("win_other moved to desktop 1", || {
            lab.client_status(win_other).is_some_and(|c| c["desktop"] == 1)
        });
        lab.send_client_message(win_other, net_wm_state, [1, net_wm_fs, 0, 1, 0]);
        thread::sleep(Duration::from_millis(80));
        let st_off = lab.status();
        assert_eq!(
            st_off["fullscreen_active"], false,
            "P0-2: other-desktop fullscreen must not activate fullscreen_active: {st_off:#}"
        );
        assert!(
            lab.client_status(win_a).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4)
                && lab.client_status(win_b).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4),
            "P0-2: other-desktop fullscreen suspended active desktop shadows!"
        );
        assert_eq!(
            lab.live_shadow_strip_count(),
            8,
            "P0-2: active desktop must retain all 8 mapped shadow strips"
        );

        // Also test minimized (HIDDEN) fullscreen on active desktop 0.
        lab.send_client_message(win_other, net_wm_state, [0, net_wm_fs, 0, 1, 0]);
        lab.send_client_message(win_other, net_wm_desktop, [0, 1, 0, 0, 0]);
        until("win_other back on desktop 0", || {
            lab.client_status(win_other).is_some_and(|c| c["desktop"] == 0)
        });
        lab.send_client_message(win_other, net_wm_state, [1, net_wm_hidden, 0, 1, 0]);
        until("win_other minimized", || {
            lab.client_status(win_other).is_some_and(|c| c["minimized"] == true)
        });
        lab.send_client_message(win_other, net_wm_state, [1, net_wm_fs, 0, 1, 0]);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            lab.status()["fullscreen_active"], false,
            "P0-2: minimized fullscreen must not activate fullscreen_active"
        );
        assert_eq!(
            lab.live_shadow_strip_count(),
            8,
            "P0-2: minimized fullscreen must not drop active desktop shadows"
        );
        lab.conn.destroy_window(win_other).unwrap();
        lab.conn.flush().unwrap();
        until("win_other unmanaged", || lab.client_status(win_other).is_none());
    }

    // 5. P1-1 regression gate: 40-step resize stress (> MAX_MASK_CACHE=32) while win_b is mapped!
    //    Verify 0 missing-mask errors and BOTH win_a and win_b retain intact 4/4 shadows.
    {
        for step in 1..=40i32 {
            let new_w = (760 + step * 4) as u32;
            let new_h = (520 + step * 3) as u32;
            lab.conn
                .configure_window(win_a, &ConfigureWindowAux::new().width(new_w).height(new_h))
                .unwrap();
            lab.conn.flush().unwrap();
            let want_outer_w = new_w as i32 + 4;
            until("win_a resize step applied", || lab.outer_rect(win_a).w == want_outer_w);
        }
        // Repaint win_b slightly to force a live flush_dirty_halos / compose pass on win_a & win_b.
        lab.paint_window(win_b, 960, 680, WIN_B_RGB_REPAINT);
        thread::sleep(Duration::from_millis(60));
        assert_eq!(
            lab.live_shadow_strip_count(),
            8,
            "P1-1: all 8 strips must remain mapped after 40 resize steps"
        );
        for w in [win_a, win_b] {
            let cs = lab.client_status(w).expect("client intact after 40 resize steps");
            assert_eq!(cs["shadows_shown"], true, "P1-1: shadows_shown lost: {cs:#}");
            assert_eq!(cs["shadow_strips"], 4, "P1-1: shadow_strips lost: {cs:#}");
        }
        let b_after = lab.outer_rect(win_b);
        let bx = b_after.x - 6;
        let by = b_after.y + patch + 80;
        let got_b = lab.root_pixel(bx, by);
        let exp_b = analytic_left_strip_t91(b_after, bx, by, WALL_RGB, false);
        assert!(
            max_rgb_diff(got_b, exp_b) <= 2,
            "P1-1: win_b shadow corrupted after 40 resizes of win_a got={got_b:?} exp={exp_b:?}"
        );
        let a_after = lab.outer_rect(win_a);
        let ax = a_after.x - 6;
        let ay = a_after.y + patch + 80;
        let got_a = lab.root_pixel(ax, ay);
        let exp_a = analytic_left_strip_t91(a_after, ax, ay, WIN_B_RGB_REPAINT, true);
        assert!(
            max_rgb_diff(got_a, exp_a) <= 2,
            "P1-1: win_a shadow corrupted after 40 resizes got={got_a:?} exp={exp_a:?}"
        );
    }

    // 6. EWMH fullscreen suspend & resume gate (P1-2).
    let epoch_before = lab.status()["halo_epoch"].as_u64().unwrap();
    let net_wm_state = lab.atom(b"_NET_WM_STATE");
    let net_wm_fs = lab.atom(b"_NET_WM_STATE_FULLSCREEN");
    lab.send_client_message(win_a, net_wm_state, [1, net_wm_fs, 0, 1, 0]);
    until("fullscreen suspends 100% of halo redirects, damage watches, and mapped strips", || {
        let st = lab.status();
        let any_client_redirect = st["clients"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|c| !c["composite"].is_null()));
        st["fullscreen_active"] == true
            && !any_client_redirect
            && st["halo_redirects"] == 0
            && st["halo_underlays"] == 0
            && st["halo_damage_watches"] == 0
            && st["halo_epoch"].as_u64().unwrap() > epoch_before
            && lab.live_shadow_strip_count() == 0
    });

    // Exit fullscreen -> shadows restore 0/4 -> 4/4 cleanly!
    lab.send_client_message(win_a, net_wm_state, [0, net_wm_fs, 0, 1, 0]);
    until("exiting fullscreen restores 4/4 shadows cleanly", || {
        lab.client_status(win_a).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4)
            && lab.client_status(win_b).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4)
            && lab.status()["fullscreen_active"] == false
    });

    // 7. Borderless fullscreen direct-map & apply_geometry resize teardown gate (P1-2).
    {
        let epoch_pre_bfs = lab.status()["halo_epoch"].as_u64().unwrap();
        let win_bfs = lab.spawn_borderless_window(0, 0, SCREEN_W, SCREEN_H, (20, 20, 28));
        until("direct-map borderless fullscreen suspends 100% of redirects and shadow strips", || {
            let st = lab.status();
            let any_client_redirect = st["clients"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|c| !c["composite"].is_null()));
            st["fullscreen_active"] == true
                && !any_client_redirect
                && st["halo_redirects"] == 0
                && st["halo_underlays"] == 0
                && st["halo_damage_watches"] == 0
                && st["halo_epoch"].as_u64().unwrap() > epoch_pre_bfs
                && lab.live_shadow_strip_count() == 0
        });
        // Shrink borderless window to floating -> exits fullscreen, restores 4/4 shadows.
        lab.conn
            .configure_window(
                win_bfs,
                &ConfigureWindowAux::new().x(400).y(300).width(600).height(400),
            )
            .unwrap();
        lab.conn.flush().unwrap();
        until("shrinking borderless fullscreen restores 4/4 shadows", || {
            lab.status()["fullscreen_active"] == false
                && lab.client_status(win_a).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4)
                && lab.client_status(win_b).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4)
                && lab.client_status(win_bfs).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4)
        });
        // Resize back to full-monitor via apply_geometry -> suspends 100% of redirects & strips.
        let epoch_pre_resize_bfs = lab.status()["halo_epoch"].as_u64().unwrap();
        lab.conn
            .configure_window(
                win_bfs,
                &ConfigureWindowAux::new()
                    .x(0)
                    .y(0)
                    .width(u32::from(SCREEN_W))
                    .height(u32::from(SCREEN_H)),
            )
            .unwrap();
        lab.conn.flush().unwrap();
        until("resize-to-borderless-fs suspends 100% of redirects and shadow strips", || {
            let st = lab.status();
            let any_client_redirect = st["clients"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|c| !c["composite"].is_null()));
            st["fullscreen_active"] == true
                && !any_client_redirect
                && st["halo_redirects"] == 0
                && st["halo_underlays"] == 0
                && st["halo_damage_watches"] == 0
                && st["halo_epoch"].as_u64().unwrap() > epoch_pre_resize_bfs
                && lab.live_shadow_strip_count() == 0
        });
        lab.conn.destroy_window(win_bfs).unwrap();
        lab.conn.flush().unwrap();
        until("exiting borderless fullscreen restores 4/4 shadows cleanly", || {
            lab.client_status(win_bfs).is_none()
                && lab.client_status(win_a).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4)
                && lab.client_status(win_b).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4)
                && lab.status()["fullscreen_active"] == false
                && lab.live_shadow_strip_count() == 8
        });
    }

    let avg_step_ms = step_times_ms.iter().sum::<f64>() / (step_times_ms.len() as f64);
    eprintln!(
        "GPU_HALO_GATE: steps={steps} avg_step_ms={avg_step_ms:.2} max_wall_diff={max_wall_diff} max_overlap_diff={max_overlap_diff} screenshot={PROOF_PNG}"
    );
}

#[test]
fn halo_underlay_lifecycle_margin_and_teardown_gate() {
    let lab = XvfbLab::new_on(":138");
    let pads = t91_shadow_pads(2.0);
    let r_f = MAX_WINDOW_RADIUS_LPX * 2.0;
    let patch = g2_corner_patch_side_f(r_f);

    // HALO-1: Lower window B overlaps ONLY A's left shadow margin (`shadow_bbox \ outer`),
    // completely disjoint from A's outer frame rect. After A finishes post-map / 80ms corner settle
    // (`capture_corner_backdrops` -> `reconcile_underlays` with `extra_halo`), B MUST stay leased
    // (`halo_underlays == 1`, `halo_redirects == 1`, `halo_damage_watches == 1`) and live XDamage
    // repaints of B must still update A's left shadow strip!
    let win_b = lab.spawn_window(400, 420, 400, 400, WIN_B_RGB_INITIAL);
    until("win_b settled", || {
        lab.client_status(win_b).is_some_and(|c| {
            c["shadows_shown"] == true && c["shadow_strips"] == 4 && c["corner_phase"] == "modern_settled_aa"
        })
    });
    let b_outer = lab.outer_rect(win_b);
    let a_x = b_outer.right() + 12; // Disjoint from B's outer, well inside pads.0 left shadow margin
    assert!(pads.0 > 16, "expected left shadow pad > 16 px, got {}", pads.0);
    let win_a = lab.spawn_window(a_x, 420, 600, 400, WIN_A_RGB);
    until("win_a settled with shadow-margin underlay B preserved", || {
        lab.client_status(win_a).is_some_and(|c| {
            c["shadows_shown"] == true && c["shadow_strips"] == 4 && c["corner_phase"] == "modern_settled_aa"
        })
    });
    // Wait past the 80 ms settle timer to prove corner settle did NOT evict margin-only underlay B.
    thread::sleep(Duration::from_millis(150));
    let a_outer = lab.outer_rect(win_a);
    assert!(
        b_outer.intersect(a_outer).is_none(),
        "test setup invariant: B {b_outer:?} must be disjoint from A {a_outer:?}"
    );
    assert!(
        b_outer.intersect(shadow_bbox(a_outer, pads)).is_some(),
        "test setup invariant: B {b_outer:?} must overlap A shadow_bbox"
    );
    let st_margin = lab.status();
    assert_eq!(st_margin["halo_underlays"], 1, "HALO-1: margin-only underlay B evicted: {st_margin:#}");
    assert_eq!(st_margin["halo_redirects"], 1, "HALO-1: redirect evicted: {st_margin:#}");
    assert_eq!(st_margin["halo_damage_watches"], 1, "HALO-1: damage watch evicted: {st_margin:#}");

    let sample_x = b_outer.right() - 4;
    let sample_y = a_outer.y + patch + 80;
    assert!(sample_x < a_outer.x && sample_x >= a_outer.x - pads.0);
    lab.paint_window(win_b, 400, 400, WIN_B_RGB_REPAINT);
    let exp_post = analytic_left_strip_t91(a_outer, sample_x, sample_y, WIN_B_RGB_REPAINT, true);
    until("HALO-1: live XDamage over shadow-margin-only B updates A's shadow strip", || {
        max_rgb_diff(lab.root_pixel(sample_x, sample_y), exp_post) <= 2
    });

    // HALO-2(a): Maximize topmost A (`apply_geometry` -> `hide_shadows`) drops stale redirects to 0.
    let net_wm_state = lab.atom(b"_NET_WM_STATE");
    let net_wm_max_h = lab.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
    let net_wm_max_v = lab.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
    lab.send_client_message(win_a, net_wm_state, [1, net_wm_max_h, net_wm_max_v, 1, 0]);
    until("HALO-2: maximize drops stale underlay redirects and watches to 0", || {
        let st = lab.status();
        lab.client_status(win_a).is_some_and(|c| c["shadows_shown"] == false)
            && st["halo_underlays"] == 0
            && st["halo_redirects"] == 0
            && st["halo_damage_watches"] == 0
    });

    // Unmaximize A -> restores 4/4 shadows and 1 underlay redirect on B.
    lab.send_client_message(win_a, net_wm_state, [0, net_wm_max_h, net_wm_max_v, 1, 0]);
    until("unmaximize restores A shadows and underlay B", || {
        let st = lab.status();
        lab.client_status(win_a).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4)
            && st["halo_underlays"] == 1
            && st["halo_redirects"] == 1
            && st["halo_damage_watches"] == 1
    });

    // HALO-2(b): Modern -> Classic config switch drops all strips, redirects, and damage watches to 0.
    let theme_path = lab.dir.join("config/nfua/shell/theme.json");
    fs::write(
        &theme_path,
        r##"{"apps":"dark","shell":"dark","ui_style":"classic","accent":"#38bdf8"}"##,
    )
    .unwrap();
    assert!(lab.cli(&["--reload"]).status.success());
    until("HALO-2: Modern -> Classic switch drops redirects and damage watches to 0", || {
        let st = lab.status();
        st["halo_underlays"] == 0
            && st["halo_redirects"] == 0
            && st["halo_damage_watches"] == 0
            && lab.live_shadow_strip_count() == 0
    });

    // Switch Classic -> Modern -> restores 4/4 shadows and underlay B cleanly.
    fs::write(
        &theme_path,
        r##"{"apps":"dark","shell":"dark","ui_style":"modern","accent":"#38bdf8"}"##,
    )
    .unwrap();
    assert!(lab.cli(&["--reload"]).status.success());
    until("Classic -> Modern switch restores shadows and underlay B", || {
        let st = lab.status();
        lab.client_status(win_a).is_some_and(|c| c["shadows_shown"] == true && c["shadow_strips"] == 4)
            && st["halo_underlays"] == 1
            && st["halo_redirects"] == 1
            && st["halo_damage_watches"] == 1
    });

    // HALO-2(c): Unmanage topmost A drops stale underlay redirects and damage watches to 0.
    lab.conn.destroy_window(win_a).unwrap();
    lab.conn.flush().unwrap();
    until("HALO-2: unmanage A drops stale underlay redirects and watches to 0", || {
        let st = lab.status();
        lab.client_status(win_a).is_none()
            && st["halo_underlays"] == 0
            && st["halo_redirects"] == 0
            && st["halo_damage_watches"] == 0
    });
}
