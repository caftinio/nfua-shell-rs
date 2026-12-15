//! Live hidden `Xvfb :136` (`RLIMIT_CORE=1`) permanent regression gate & 4x lossless proof PNG for:
//! 1. External 4-strip T91 outer shadows (`0` corner seam overlap, `edge_min == 255` on white,
//!    `0` stale-backdrop halos, `4/4 -> 0/4 -> 4/4` minimize/restore, `0/4` fullscreen);
//! 2. Shared `G²` superellipse (`WINDOW_N = 3.10`, `R = 23.6 lpx`) rounding across SSD + CSD
//!    (`_NFUA_CSD_RADIUS`, `0` dark outer wedges, crisp backdrop-blended corners);
//! 3. 144 Hz lockstep atomic drag across dark -> light split gradient (`0 px` detached offset,
//!    `0` trailing ghost pixels).

use std::ffi::OsStr;
use std::fs;
use std::io::BufWriter;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use nfua_ui::math_ui::{t91_apply_shadow_rgb, t91_shadow_pads, MAX_WINDOW_RADIUS_LPX};
use nfua_wm_rs::frame::{g2_corner_patch_side_f, shadow_bbox, shadow_strip_geoms};
use nfua_wm_rs::geom::Rect;
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::shape;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent,
    ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, ImageFormat,
    MapState, PropMode, Rectangle, Window, WindowClass, CLIENT_MESSAGE_EVENT,
};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const DISPLAY: &str = ":136";
const SCREEN_W: u16 = 2400;
const SCREEN_H: u16 = 1350;
const SPLIT_X: i32 = 1200;
const WHITE_X: i32 = 1440;
const PROOF_PNG: &str = "/tmp/t167-wm-polish/wm-shadow-drag-round-4x.png";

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
        // Explicit order: drop WM before Xvfb via guards, and clean temp sandbox dir.
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl XvfbLab {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "nfua-wm-shadow-gate-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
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
                DISPLAY,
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
            if let Ok(pair) = RustConnection::connect(Some(DISPLAY)) {
                break pair;
            }
            assert!(Instant::now() < deadline, "Xvfb {DISPLAY} did not become ready");
            thread::sleep(Duration::from_millis(20));
        };
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let root_depth = screen.root_depth;
        let root_visual = screen.root_visual;

        paint_split_gradient_root(&conn, root, root_depth);

        let wm_bin = env!("CARGO_BIN_EXE_nfua-wm");
        let mut wm_cmd = Command::new(wm_bin);
        wm_cmd
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", DISPLAY)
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

        let lab = Self { _wm: wm, _xvfb: xvfb, dir, conn, root, root_depth, root_visual };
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
            .env("DISPLAY", DISPLAY)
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
        panic!("nfua-wm did not become ready on {DISPLAY}");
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
        let rep = self.conn.get_property(false, win, atom, AtomEnum::CARDINAL, 0, 16).unwrap().reply().unwrap();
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

    /// Inspect live X11 override-redirect viewable shadow strip children of `root` intersecting `region`.
    fn live_shadow_strip_rects_near(&self, region: Rect) -> Vec<Rect> {
        let frames: Vec<Window> = self
            .status()
            .get("clients")
            .and_then(|c| c.as_array())
            .map(|arr| arr.iter().filter_map(|c| c["frame"].as_u64().map(|f| f as Window)).collect())
            .unwrap_or_default();
        let tree = self.conn.query_tree(self.root).unwrap().reply().unwrap();
        let mut out = Vec::new();
        for &child in &tree.children {
            if frames.contains(&child) {
                continue;
            }
            let Ok(attr) = self.conn.get_window_attributes(child).unwrap().reply() else { continue };
            if !attr.override_redirect
                || attr.map_state != MapState::VIEWABLE
                || attr.class != WindowClass::INPUT_OUTPUT
            {
                continue;
            }
            let Ok(geom) = self.conn.get_geometry(child).unwrap().reply() else { continue };
            let r = Rect::new(geom.x as i32, geom.y as i32, geom.width as i32, geom.height as i32);
            if r.intersect(region).is_some() {
                out.push(r);
            }
        }
        out
    }

    fn spawn_window(&self, x: i32, y: i32, w: u16, h: u16, fill_rgb: (u8, u8, u8), csd: bool) -> Window {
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

        // Set PPosition | PSize in WM_NORMAL_HINTS so the WM honours initial (x, y) without cascade.
        let mut hints = [0u32; 18];
        hints[0] = (1 << 2) | (1 << 3);
        hints[1] = x as u32;
        hints[2] = y as u32;
        hints[3] = w as u32;
        hints[4] = h as u32;
        self.conn.change_property32(PropMode::REPLACE, win, AtomEnum::WM_NORMAL_HINTS, AtomEnum::WM_SIZE_HINTS, &hints).unwrap();

        if csd {
            let motif = self.atom(b"_MOTIF_WM_HINTS");
            self.conn.change_property32(PropMode::REPLACE, win, motif, motif, &[2, 0, 0, 0, 0]).unwrap();
        }
        self.conn.map_window(win).unwrap();
        self.conn.flush().unwrap();

        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if self.client_status(win).is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        // Paint interior rectangle so X11 Damage registers and WM treats the client as drawn.
        let gc = self.conn.generate_id().unwrap();
        self.conn.create_gc(gc, win, &CreateGCAux::new().foreground(px_val)).unwrap();
        self.conn.poly_fill_rectangle(win, gc, &[Rectangle { x: 0, y: 0, width: w, height: h }]).unwrap();
        self.conn.free_gc(gc).unwrap();
        self.conn.configure_window(win, &ConfigureWindowAux::new().x(x).y(y)).unwrap();
        self.conn.flush().unwrap();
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

#[inline]
fn wallpaper_rgb(x: i32, y: i32) -> (u8, u8, u8) {
    let x = x.clamp(0, SCREEN_W as i32 - 1);
    let y = y.clamp(0, SCREEN_H as i32 - 1);
    if x < SPLIT_X {
        let r = 14 + (x * 18) / SPLIT_X;
        let g = 20 + (x * 24) / SPLIT_X + (y * 10) / SCREEN_H as i32;
        let b = 32 + (x * 34) / SPLIT_X + (y * 14) / SCREEN_H as i32;
        (r as u8, g as u8, b as u8)
    } else if x < WHITE_X {
        let span = WHITE_X - SPLIT_X;
        let t = x - SPLIT_X;
        let r = 228 + (t * 27) / span;
        let g = 234 + (t * 21) / span;
        let b = 242 + (t * 13) / span;
        (r as u8, g as u8, b as u8)
    } else {
        (255, 255, 255)
    }
}

fn paint_split_gradient_root(conn: &RustConnection, root: Window, depth: u8) {
    let pm = conn.generate_id().unwrap();
    conn.create_pixmap(depth, pm, root, SCREEN_W, SCREEN_H).unwrap();
    let gc = conn.generate_id().unwrap();
    conn.create_gc(gc, pm, &CreateGCAux::default()).unwrap();

    let chunk_h: u16 = 64;
    let mut y0: u16 = 0;
    while y0 < SCREEN_H {
        let rows = chunk_h.min(SCREEN_H - y0);
        let mut buf = vec![0u8; (SCREEN_W as usize) * (rows as usize) * 4];
        for dy in 0..rows {
            let y = (y0 + dy) as i32;
            for x in 0..SCREEN_W as i32 {
                let (r, g, b) = wallpaper_rgb(x, y);
                let o = ((dy as usize) * (SCREEN_W as usize) + (x as usize)) * 4;
                buf[o] = b;
                buf[o + 1] = g;
                buf[o + 2] = r;
                buf[o + 3] = 255;
            }
        }
        conn.put_image(ImageFormat::Z_PIXMAP, pm, gc, SCREEN_W, rows, 0, y0 as i16, 0, depth, &buf).unwrap();
        y0 += rows;
    }
    conn.free_gc(gc).unwrap();
    conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().background_pixmap(pm)).unwrap();
    let xroot = conn.intern_atom(false, b"_XROOTPMAP_ID").unwrap().reply().unwrap().atom;
    conn.change_property32(PropMode::REPLACE, root, xroot, AtomEnum::PIXMAP, &[pm]).unwrap();
    conn.clear_area(false, root, 0, 0, SCREEN_W, SCREEN_H).unwrap();
    conn.flush().unwrap();
}

fn assert_shadowed_over_wall(got: (u8, u8, u8), wall: (u8, u8, u8), ctx: &str) {
    assert!(
        got.0 <= wall.0 && got.1 <= wall.1 && got.2 <= wall.2,
        "{ctx}: expected pixel <= wall {wall:?}, got {got:?}"
    );
    // Analytical T91 shadow never produces black/harsh dark outer corner wedges.
    let floor_r = ((wall.0 as i32) * 55 / 100).max(6) as u8;
    let floor_g = ((wall.1 as i32) * 55 / 100).max(8) as u8;
    let floor_b = ((wall.2 as i32) * 55 / 100).max(12) as u8;
    assert!(
        got.0 >= floor_r && got.1 >= floor_g && got.2 >= floor_b,
        "{ctx}: dark outer wedge detected! got={got:?} wall={wall:?}"
    );
}

fn save_4x_quad_proof_png(path: &Path, panels: &[(&[u8], usize, usize); 4], panel_w: usize, panel_h: usize) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    const SCALE: usize = 4;
    const DIV: usize = 4;
    let cell_w = panel_w * SCALE;
    let cell_h = panel_h * SCALE;
    let out_w = cell_w * 2 + DIV;
    let out_h = cell_h * 2 + DIV;
    let mut rgba = vec![0u8; out_w * out_h * 4];
    for p in rgba.as_chunks_mut::<4>().0 {
        p[0] = 0x30;
        p[1] = 0x38;
        p[2] = 0x46;
        p[3] = 255;
    }

    for (idx, &(src, sw, sh)) in panels.iter().enumerate() {
        assert_eq!((sw, sh), (panel_w, panel_h));
        let ox = (idx % 2) * (cell_w + DIV);
        let oy = (idx / 2) * (cell_h + DIV);
        for sy in 0..panel_h {
            for sx in 0..panel_w {
                let si = (sy * panel_w + sx) * 3;
                let (r, g, b) = (src[si], src[si + 1], src[si + 2]);
                for dy in 0..SCALE {
                    let py = oy + sy * SCALE + dy;
                    for dx in 0..SCALE {
                        let px = ox + sx * SCALE + dx;
                        let di = (py * out_w + px) * 4;
                        rgba[di] = r;
                        rgba[di + 1] = g;
                        rgba[di + 2] = b;
                        rgba[di + 3] = 255;
                    }
                }
            }
        }
    }

    let file = fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(BufWriter::new(file), out_w as u32, out_h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().unwrap();
    writer.write_image_data(&rgba).unwrap();
}

#[test]
fn t167_live_xvfb136_shadows_g2_rounding_and_atomic_drag_gate() {
    let lab = XvfbLab::new();
    let pads = t91_shadow_pads(2.0);

    // (a) Settled SSD + CSD floating windows with G² rounding (R = 23.6 lpx @ 200% = 47 px).
    let ssd = lab.spawn_window(200, 140, 440, 300, (32, 42, 60), false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if lab.client_status(ssd).is_some_and(|c| {
            c["rounded"] == 47
                && c["corner_phase"] == "modern_settled_aa"
                && c["shadow_strips"] == 4
                && c["shadows_shown"] == true
        }) {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let st = lab.status();
    let ssd_st = lab.client_status(ssd);
    assert!(
        ssd_st.as_ref().is_some_and(|c| {
            c["rounded"] == 47
                && c["corner_phase"] == "modern_settled_aa"
                && c["shadow_strips"] == 4
                && c["shadows_shown"] == true
        }),
        "ssd did not settle cleanly: status={st:#}"
    );
    let ssd_outer = lab.outer_rect(ssd);
    let ssd_bbox = shadow_bbox(ssd_outer, pads);
    let ssd_strips = lab.live_shadow_strip_rects_near(ssd_bbox);
    assert_eq!(ssd_strips.len(), 4, "SSD must expose 4/4 shadow strips on root: got {ssd_strips:?} (outer={ssd_outer:?}, bbox={ssd_bbox:?})");
    for (vx, vy) in [
        (ssd_outer.x, ssd_outer.y),
        (ssd_outer.right() - 1, ssd_outer.y),
        (ssd_outer.x, ssd_outer.bottom() - 1),
        (ssd_outer.right() - 1, ssd_outer.bottom() - 1),
    ] {
        assert_shadowed_over_wall(lab.root_pixel(vx, vy), wallpaper_rgb(vx, vy), "SSD dark corner");
    }
    assert_eq!(
        lab.root_pixel(ssd_outer.x - pads.0 - 8, ssd_outer.y - pads.2 - 8),
        wallpaper_rgb(ssd_outer.x - pads.0 - 8, ssd_outer.y - pads.2 - 8),
        "outside SSD shadow pad equals exact wallpaper"
    );
    let crop_w = 180i32;
    let crop_h = 150i32;
    let panel_ssd_dark = lab.capture_root_rgb(ssd_outer.x - 40, ssd_outer.y - 36, crop_w, crop_h);

    // CSD floating window over pure #ffffff right half (zero e.top clamp!).
    let csd = lab.spawn_window(1560, 160, 440, 300, (232, 238, 248), true);
    let csd_atom = lab.atom(b"_NFUA_CSD_RADIUS");
    until("csd receives _NFUA_CSD_RADIUS == 47 and 4/4 shadows", || {
        lab.prop32(csd, csd_atom) == vec![47]
            && lab.client_status(csd).is_some_and(|c| {
                c["rounded"] == 47
                    && c["corner_phase"] == "modern_settled_aa"
                    && c["shadow_strips"] == 4
                    && c["shadows_shown"] == true
            })
    });
    let csd_outer = lab.outer_rect(csd);
    let csd_bbox = shadow_bbox(csd_outer, pads);
    let csd_strips = lab.live_shadow_strip_rects_near(csd_bbox);
    assert_eq!(csd_strips.len(), 4, "CSD must expose 4/4 shadow strips on root");
    for (vx, vy) in [
        (csd_outer.x, csd_outer.y),
        (csd_outer.right() - 1, csd_outer.y),
        (csd_outer.x, csd_outer.bottom() - 1),
        (csd_outer.right() - 1, csd_outer.bottom() - 1),
    ] {
        let got = lab.root_pixel(vx, vy);
        assert!(
            got.0 >= 215 && got.1 >= 215 && got.2 >= 215,
            "CSD white outer corner wedge check: got {got:?} at ({vx},{vy})"
        );
    }

    // Verify edge_min == 255 on all 4 outer strip boundaries on pure white (#ffffff).
    let (pl, pr, pt, pb) = pads;
    let edge_points = [
        (csd_outer.x + csd_outer.w / 2, csd_outer.y - pt),
        (csd_outer.x + csd_outer.w / 2, csd_outer.bottom() + pb - 1),
        (csd_outer.x - pl, csd_outer.y + csd_outer.h / 2),
        (csd_outer.right() + pr - 1, csd_outer.y + csd_outer.h / 2),
    ];
    let mut edge_min = 255u8;
    for (ex, ey) in edge_points {
        let (r, g, b) = lab.root_pixel(ex, ey);
        edge_min = edge_min.min(r).min(g).min(b);
    }
    assert_eq!(edge_min, 255, "T91 outer strip edges must fade cleanly to exact 255 on white");

    // Verify zero corner L-seam double-darkening at Top<->Left strip junction on pure white.
    let patch = g2_corner_patch_side_f(47.2).min(csd_outer.w / 2).min(csd_outer.h / 2);
    let inset_t = patch.min((csd_outer.h / 2 - 1).max(1));
    let seam_x = csd_outer.x - pl / 2;
    let seam_above = lab.root_pixel(seam_x, csd_outer.y + inset_t - 1);
    let seam_below = lab.root_pixel(seam_x, csd_outer.y + inset_t);
    let seam_delta = (seam_above.0 as i32 - seam_below.0 as i32)
        .abs()
        .max((seam_above.1 as i32 - seam_below.1 as i32).abs())
        .max((seam_above.2 as i32 - seam_below.2 as i32).abs());
    assert!(
        seam_delta <= 4,
        "corner L-seam jump detected between T and L strips: above={seam_above:?} below={seam_below:?}"
    );
    // Double-check against single-pass analytical T91 shadow on white (never double-darkened!).
    let single_pass = t91_apply_shadow_rgb(
        (255, 255, 255),
        nfua_ui::math_ui::t91_shadow_alpha(
            (seam_x - csd_outer.x) as f32,
            (inset_t - 1) as f32,
            csd_outer.w as f32,
            csd_outer.h as f32,
            47.2,
            2.0,
            true,
            1.0,
        ),
        seam_x - csd_outer.x,
        inset_t - 1,
    );
    assert!(
        (seam_above.0 as i32 - single_pass.0 as i32).abs() <= 2,
        "T strip near seam must match single-pass T91 (got={seam_above:?} single={single_pass:?})"
    );
    let panel_csd_white = lab.capture_root_rgb(csd_outer.x - 40, csd_outer.y - 36, crop_w, crop_h);

    // Unmap CSD cleanly and verify its 4 shadow strips disappear immediately.
    lab.conn.unmap_window(csd).unwrap();
    lab.conn.flush().unwrap();
    until("unmapping CSD removes all 4 shadow strips", || {
        lab.live_shadow_strip_rects_near(csd_bbox).is_empty()
    });

    // (b) Rapid multi-step xtest drag across dark -> light split gradient (lockstep check).
    // Grab clearly on left titlebar text region (`button_side = "right"`, far from buttons).
    let start_ptr_x = ssd_outer.x + 80;
    let start_ptr_y = ssd_outer.y + 28;
    let prev_ssd_bbox = shadow_bbox(ssd_outer, pads);
    lab.warp(start_ptr_x, start_ptr_y);
    lab.mouse(true, 1);
    thread::sleep(Duration::from_millis(40));

    let steps = 12;
    let total_dx = 1320;
    let mut panel_mid_drag: Option<Vec<u8>> = None;
    for step in 1..=steps {
        let px = start_ptr_x + (total_dx * step) / steps;
        lab.warp(px, start_ptr_y);
        thread::sleep(Duration::from_millis(18));

        if step == 9 {
            let mid_outer = lab.outer_rect(ssd);
            let mid_bbox = shadow_bbox(mid_outer, pads);
            let mut actual = lab.live_shadow_strip_rects_near(mid_bbox);
            actual.sort_by_key(|r| (r.y, r.x));
            let mid_patch = g2_corner_patch_side_f(47.2).min(mid_outer.w / 2).min(mid_outer.h / 2);
            let it = mid_patch.min((mid_outer.h / 2 - 1).max(1));
            let ib = mid_patch.min((mid_outer.h / 2 - 1).max(1));
            let mut expected = shadow_strip_geoms(mid_outer, pads, it, ib).to_vec();
            expected.sort_by_key(|r| (r.y, r.x));
            assert_eq!(actual, expected, "mid-drag shadow strips must stay 0px lockstepped to outer frame");
            panel_mid_drag = Some(lab.capture_root_rgb(mid_outer.x - 40, mid_outer.y - 36, crop_w, crop_h));
        }
    }
    lab.mouse(false, 1);

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if lab.client_status(ssd).is_some_and(|c| {
            c["outer"][0].as_i64().unwrap_or(0) > 1300
                && c["corner_phase"] == "modern_settled_aa"
                && c["shadows_shown"] == true
                && c["shadow_strips"] == 4
        }) {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let st = lab.status();
    assert!(
        lab.client_status(ssd).is_some_and(|c| {
            c["outer"][0].as_i64().unwrap_or(0) > 1300
                && c["corner_phase"] == "modern_settled_aa"
                && c["shadows_shown"] == true
                && c["shadow_strips"] == 4
        }),
        "SSD did not settle after drag: status={st:#}"
    );
    let new_outer = lab.outer_rect(ssd);
    assert!(new_outer.x >= WHITE_X - 40, "expected dragged SSD on bright right half, got {new_outer:?}");
    // Verify zero trailing ghost pixels left on the old dark-side footprint.
    for gx in [prev_ssd_bbox.x + 12, ssd_outer.x + 40, ssd_outer.right() - 12] {
        for gy in [prev_ssd_bbox.y + 12, ssd_outer.y + 60, ssd_outer.bottom() + 10] {
            assert_eq!(
                lab.root_pixel(gx, gy),
                wallpaper_rgb(gx, gy),
                "trailing ghost pixel at ({gx},{gy}) on dark side"
            );
        }
    }
    // Settled corner over bright backdrop shows no stale dark halo!
    let settled_light_corner = lab.root_pixel(new_outer.x, new_outer.y);
    assert!(
        settled_light_corner.0 >= 215 && settled_light_corner.1 >= 215 && settled_light_corner.2 >= 215,
        "stale dark halo on settled corner after dark->white drag: got {settled_light_corner:?}"
    );
    let panel_settled_light = lab.capture_root_rgb(new_outer.x - 40, new_outer.y - 36, crop_w, crop_h);

    // (c) Minimize -> Restore (4/4 -> 0/4 -> 4/4) + Fullscreen (0/4 shadows, shape cleared).
    let wm_change_state = lab.atom(b"WM_CHANGE_STATE");
    lab.send_client_message(ssd, wm_change_state, [3, 0, 0, 0, 0]);
    let post_bbox = shadow_bbox(new_outer, pads);
    until("minimize hides all 4 shadows immediately (4/4 -> 0/4)", || {
        lab.client_status(ssd).is_some_and(|c| c["minimized"] == true && c["shadows_shown"] == false)
            && lab.live_shadow_strip_rects_near(post_bbox).is_empty()
    });
    assert_eq!(
        lab.root_pixel(new_outer.x, new_outer.y - 10),
        wallpaper_rgb(new_outer.x, new_outer.y - 10),
        "no orphan shadow remaining after minimize"
    );

    let net_active = lab.atom(b"_NET_ACTIVE_WINDOW");
    lab.send_client_message(ssd, net_active, [1, 0, 0, 0, 0]);
    until("restore brings back 4/4 shadows", || {
        lab.client_status(ssd).is_some_and(|c| {
            c["minimized"] == false && c["shadows_shown"] == true && c["shadow_strips"] == 4
        }) && lab.live_shadow_strip_rects_near(post_bbox).len() == 4
    });

    let net_wm_state = lab.atom(b"_NET_WM_STATE");
    let net_wm_fs = lab.atom(b"_NET_WM_STATE_FULLSCREEN");
    lab.send_client_message(ssd, net_wm_state, [1, net_wm_fs, 0, 1, 0]);
    let frame = lab.frame_win(ssd);
    until("fullscreen clears shadows (0/4) and clears frame XShape", || {
        let shaped = shape::query_extents(&lab.conn, frame)
            .unwrap()
            .reply()
            .is_ok_and(|r| r.bounding_shaped);
        lab.client_status(ssd).is_some_and(|c| c["shadows_shown"] == false)
            && lab.live_shadow_strip_rects_near(post_bbox).is_empty()
            && !shaped
    });

    // (d) Write 4x lossless proof PNG showing all 4 key verification stages.
    let mid_drag = panel_mid_drag.expect("mid-drag capture");
    save_4x_quad_proof_png(
        Path::new(PROOF_PNG),
        &[
            (&panel_ssd_dark, crop_w as usize, crop_h as usize),
            (&panel_csd_white, crop_w as usize, crop_h as usize),
            (&mid_drag, crop_w as usize, crop_h as usize),
            (&panel_settled_light, crop_w as usize, crop_h as usize),
        ],
        crop_w as usize,
        crop_h as usize,
    );
}
