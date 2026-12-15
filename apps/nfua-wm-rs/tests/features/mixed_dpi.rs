//! Per-monitor scale, live: two RandR 1.5 monitors of different scale on one private Xvfb.
//!
//! The 3840x2160 screen is split into LEFT (0,0 1920x2160) and RIGHT (1920,0 1920x1080). Nothing
//! here changes a CRTC: the monitors are RandR 1.5 monitor objects, exactly as the WM reads them.

use crate::*;
use x11rb::protocol::randr::{ConnectionExt as _, MonitorInfo};

const LEFT_RECT: (i16, i16, u16, u16) = (0, 0, 1920, 2160);
const RIGHT_RECT: (i16, i16, u16, u16) = (1920, 0, 1920, 1080);

impl Lab {
    fn intern(&self, name: &str) -> u32 {
        self.conn.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom
    }

    /// LEFT (primary, holds the screen's output) and RIGHT.
    fn split_monitors(&self) {
        let outputs = self.conn.randr_get_screen_resources(self.root).unwrap().reply().unwrap().outputs;
        let set = |name: &str, (x, y, w, h): (i16, i16, u16, u16), primary: bool, outputs: Vec<u32>| {
            let m = MonitorInfo {
                name: self.intern(name), primary, automatic: false, x, y, width: w, height: h,
                width_in_millimeters: 500, height_in_millimeters: 300, outputs,
            };
            self.conn.randr_set_monitor(self.root, m).unwrap().check().unwrap();
        };
        set("LEFT", LEFT_RECT, true, outputs);
        set("RIGHT", RIGHT_RECT, false, vec![]);
    }

    fn scales_file(&self, json: &str) {
        let p = self.dir.join("config/nfua/shell/display-scales.json");
        let tmp = p.with_extension("tmp");
        fs::write(&tmp, json).unwrap();
        fs::rename(tmp, p).unwrap();
    }

    /// Start the WM with this session scale (`NFUA_SCALE_FACTOR`).
    fn start_wm_at(&mut self, scale: &str) {
        self.start_wm_with(scale, &[]);
    }

    fn start_wm_with(&mut self, scale: &str, args: &[&str]) {
        let mut cmd = self.command(args);
        nfua_common_rs::test_env::command_with_scale(&mut cmd, scale);
        let child = spawn(&mut cmd);
        let pid = child.id();
        self.wms.push(child);
        until("the WM to answer", || self.status()["pid"] == pid);
    }

    fn root_table(&self) -> String {
        let atom = self.intern("_NFUA_MONITOR_SCALES");
        let r = self.conn.get_property(false, self.root, atom, AtomEnum::ANY, 0, 1024).unwrap().reply().unwrap();
        String::from_utf8(r.value).unwrap()
    }

    fn window_scale(&self, win: Window) -> Vec<u32> {
        self.prop32(win, self.intern("_NFUA_WINDOW_SCALE"))
    }

    /// A per-monitor aware normal window, created at `pct`.
    fn aware(&self, x: i16, y: i16, w: u16, h: u16, pct: u32) -> Window {
        let win = self.raw_window(x, y, w, h);
        let aware = self.intern("_NFUA_DPI_AWARE");
        self.conn.change_property32(PropMode::REPLACE, win, aware, AtomEnum::CARDINAL, &[2, pct]).unwrap();
        self.user_position(win, x.into(), y.into());
        self.title(win, "Aware window");
        self.map_managed(win);
        win
    }

    fn client_size(&self, win: Window) -> (i32, i32) {
        let (_, _, w, h) = self.inner(win);
        (w, h)
    }

    fn move_to(&self, win: Window, x: i32, y: i32) {
        self.conn.configure_window(win, &ConfigureWindowAux::new().x(x).y(y)).unwrap();
        self.settle();
    }

    /// The title window of `win`'s frame (first child that is not the client).
    fn title_window(&self, win: Window) -> Window {
        let frame = self.parent(win);
        let kids = self.conn.query_tree(frame).unwrap().reply().unwrap().children;
        *kids.iter().find(|&&k| k != win).expect("title window")
    }

    fn snapshot(&self, win: Window) -> (u16, u16, Vec<u8>) {
        let g = self.conn.get_geometry(win).unwrap().reply().unwrap();
        let img = self.conn.get_image(ImageFormat::Z_PIXMAP, win, 0, 0, g.width, g.height, !0).unwrap().reply().unwrap();
        (g.width, g.height, img.data)
    }
}

const NATIVE_200_100: &str =
    r#"{"version":1,"mode":"native","monitors":{"name:LEFT":{"scale":2.0},"name:RIGHT":{"scale":1.0}}}"#;

#[test]
fn mixed_dpi_frames_and_aware_clients_follow_their_monitor() {
    let mut lab = Lab::bare("mixdpi");
    lab.split_monitors();
    lab.scales_file(NATIVE_200_100);
    lab.start_wm_at("2");
    until("the table", || lab.root_table().ends_with("legacy=200;LEFT=0,0,1920,2160,200,p;RIGHT=1920,0,1920,1080,100"));
    assert_eq!(lab.status()["monitor_scales"], serde_json::json!([200, 100]));

    // Aware 801x601 client on LEFT: 200 %, a 200 % frame.
    let w = lab.aware(400, 300, 801, 601, 200);
    assert_eq!(lab.window_scale(w)[0], 200);
    assert_eq!(lab.extents(w), [2, 2, 62, 2]);
    assert_eq!(lab.client_size(w), (801, 601));

    // Moved by the program onto RIGHT: 100 %, half the size, a 100 % frame.
    lab.move_to(w, 2100, 200);
    until("rescaled to 100", || lab.window_scale(w).first() == Some(&100));
    lab.settle();
    assert_eq!(lab.client_size(w), (401, 301));
    assert_eq!(lab.extents(w), [1, 1, 31, 1]);
    assert_eq!(lab.window_scale(w)[2], 1, "monitor index of RIGHT");

    // Ten round trips: the logical size is kept, nothing drifts.
    for _ in 0..10 {
        lab.move_to(w, 400, 300);
        lab.move_to(w, 2100, 200);
    }
    assert_eq!(lab.client_size(w), (401, 301));
    lab.move_to(w, 400, 300);
    assert_eq!(lab.client_size(w), (801, 601));
    assert_eq!(lab.extents(w), [2, 2, 62, 2]);

    // Interactive drag across the seam: exactly one rescale, the grab point stays under the pointer.
    let before = lab.client_status(w)["rescales"].as_u64().unwrap();
    let (fx, fy, _, _) = lab.outer(w);
    lab.drag((fx + 300, fy + 20), (2300, 400));
    lab.settle();
    assert_eq!(lab.window_scale(w)[0], 100);
    assert_eq!(lab.client_status(w)["rescales"].as_u64().unwrap(), before + 1, "no flapping at the seam");
    assert_eq!(lab.client_size(w), (401, 301));
    let (nfx, nfy, _, _) = lab.outer(w);
    assert!((2300 - nfx - 150).abs() <= 1, "grab x kept: 300 px @200 is 150 px @100, frame at {nfx}");
    assert!((400 - nfy - 10).abs() <= 1, "grab y kept: 20 px @200 is 10 px @100, frame at {nfy}");

    // A window that is not per-monitor aware keeps its size; only its frame follows the monitor.
    let l = lab.normal(500, 900, 800, 600);
    assert_eq!(lab.extents(l), [2, 2, 62, 2]);
    lab.move_to(l, 2000, 300);
    lab.settle();
    assert_eq!(lab.client_size(l), (800, 600));
    assert_eq!(lab.extents(l), [1, 1, 31, 1]);
    assert!(lab.window_scale(l).is_empty(), "nothing is pushed to a window that did not ask");

    // RIGHT goes away: the windows come back to LEFT and the aware one gets its 200 % size again,
    // from its logical size (400.5x300.5), not from the rounded 401x301.
    lab.conn.randr_delete_monitor(lab.root, lab.intern("RIGHT")).unwrap().check().unwrap();
    until("back on 200", || lab.window_scale(w).first() == Some(&200));
    lab.settle();
    assert_eq!(lab.client_size(w), (801, 601));
    assert_eq!(lab.extents(l), [2, 2, 62, 2]);
    assert!(!lab.root_table().contains("RIGHT"));
}

#[test]
fn mixed_dpi_fractional_125_and_200() {
    let mut lab = Lab::bare("mixdpi125");
    lab.split_monitors();
    lab.scales_file(r#"{"mode":"native","monitors":{"name:LEFT":{"scale":1.25},"name:RIGHT":{"scale":2.0}}}"#);
    lab.start_wm_at("1.25");
    until("the table", || lab.root_table().ends_with("legacy=125;LEFT=0,0,1920,2160,125,p;RIGHT=1920,0,1920,1080,200"));
    let w = lab.aware(300, 300, 500, 400, 125);
    assert_eq!(lab.extents(w), [1, 1, 39, 1], "title 31 lpx at 125 % is 39 px, border 1");
    lab.move_to(w, 2000, 100);
    until("200 on RIGHT", || lab.window_scale(w).first() == Some(&200));
    lab.settle();
    assert_eq!(lab.extents(w), [2, 2, 62, 2]);
    // 500 px at 125 % = 400 logical = 800 px at 200 %, edge-snapped by round().
    assert_eq!(lab.client_size(w), (800, 640));
    lab.move_to(w, 300, 300);
    lab.settle();
    assert_eq!(lab.client_size(w), (500, 400));
}

#[test]
fn mixed_dpi_uniform_mode_keeps_one_scale() {
    let mut lab = Lab::bare("mixdpiuni");
    lab.split_monitors();
    lab.scales_file(r#"{"mode":"uniform","monitors":{"name:LEFT":{"scale":2.0},"name:RIGHT":{"scale":1.0}}}"#);
    lab.start_wm_at("2");
    until("flat table", || lab.root_table().ends_with("LEFT=0,0,1920,2160,200,p;RIGHT=1920,0,1920,1080,200"));
    assert!(lab.root_table().contains("mode=uniform"));
    let w = lab.aware(400, 300, 801, 601, 200);
    lab.move_to(w, 2100, 200);
    lab.settle();
    assert_eq!(lab.client_size(w), (801, 601));
    assert_eq!(lab.client_status(w)["rescales"], 0);
}

#[test]
fn mixed_dpi_settings_change_applies_live_and_the_table_stays_still_otherwise() {
    let mut lab = Lab::bare("mixdpilive");
    lab.split_monitors();
    lab.scales_file(NATIVE_200_100);
    lab.start_wm_at("2");
    until("the table", || lab.status()["monitor_scales"] == serde_json::json!([200, 100]));
    let w = lab.aware(2100, 200, 400, 300, 100);
    assert_eq!(lab.window_scale(w)[0], 100);
    let writes = lab.status()["scales_table_writes"].as_u64().unwrap();

    // Moving, focusing, fullscreen and pointer motion never rewrite the table.
    let other = lab.normal(300, 300, 600, 400);
    lab.change_state(other, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    for i in 0..50 {
        lab.pointer(100 + i * 7, 100 + i * 5);
    }
    lab.move_to(w, 2200, 250);
    lab.settle();
    assert_eq!(lab.status()["scales_table_writes"].as_u64().unwrap(), writes);
    assert_eq!(lab.client_status(other)["rescales"], 0, "a fullscreen window never changes scale");

    // A new scale for RIGHT from Settings: published and pushed at once, no sign-out.
    lab.scales_file(r#"{"mode":"native","monitors":{"name:LEFT":{"scale":2.0},"name:RIGHT":{"scale":1.5}}}"#);
    until("150 pushed", || lab.window_scale(w).first() == Some(&150));
    lab.settle();
    assert_eq!(lab.client_size(w), (600, 450));
    assert_eq!(lab.status()["scales_table_writes"].as_u64().unwrap(), writes + 1);
    assert_eq!(lab.extents(w), [2, 2, 47, 2], "title 31 lpx at 150 % is 47 px");
}

/// A frame on the 100 % monitor of a mixed session is pixel-identical to the same frame in a session
/// that is 100 % everywhere: nothing is resampled, it is the same drawing code at the same scale.
#[test]
fn mixed_dpi_title_strip_is_byte_identical_to_a_single_scale_session() {
    let single = {
        let mut lab = Lab::bare("dpione");
        lab.start_wm_at("1");
        let w = lab.normal(2100, 200, 640, 360);
        lab.settle();
        lab.snapshot(lab.title_window(w))
    };
    let mixed = {
        let mut lab = Lab::bare("dpimix");
        lab.split_monitors();
        lab.scales_file(NATIVE_200_100);
        lab.start_wm_at("2");
        until("the table", || lab.status()["monitor_scales"] == serde_json::json!([200, 100]));
        let w = lab.normal(2100, 200, 640, 360);
        lab.settle();
        assert_eq!(lab.extents(w), [1, 1, 31, 1]);
        lab.snapshot(lab.title_window(w))
    };
    assert_eq!((single.0, single.1), (mixed.0, mixed.1), "same strip size");
    assert!(single.2 == mixed.2, "title strip pixels differ between a 100 % session and a 100 % monitor");
}

/// A window that changed scale keeps its size when the WM is replaced or crashes: the next WM
/// adopts it at the scale it is drawn at (its last push, else what the client says now), never at
/// the scale it was created at, which would halve or double it a second time.
#[test]
fn mixed_dpi_wm_restart_never_rescales_a_window_twice() {
    let mut lab = Lab::bare("mixdpirestart");
    lab.split_monitors();
    lab.scales_file(NATIVE_200_100);
    lab.start_wm_at("2");
    until("the table", || lab.status()["monitor_scales"] == serde_json::json!([200, 100]));

    // Created at 200 % on LEFT, moved to RIGHT: 401x301 at 100 %.
    let down = lab.aware(400, 300, 801, 601, 200);
    lab.move_to(down, 2100, 200);
    until("100 on RIGHT", || lab.window_scale(down).first() == Some(&100));
    lab.settle();
    // Created at 100 % on RIGHT, moved to LEFT: 800x600 at 200 %.
    let up = lab.aware(2400, 300, 400, 300, 100);
    lab.move_to(up, 300, 900);
    until("200 on LEFT", || lab.window_scale(up).first() == Some(&200));
    lab.settle();
    let sizes = [(down, (401, 301), 100), (up, (800, 600), 200)];
    let check = |lab: &Lab, when: &str| {
        for &(w, size, pct) in &sizes {
            assert_eq!(lab.client_size(w), size, "{when}: size of {w:#x}");
            assert_eq!(lab.window_scale(w).first(), Some(&pct), "{when}: pushed scale");
            assert_eq!(lab.client_status(w)["rescales"], 0, "{when}: adopted at the scale it is drawn at");
        }
    };

    // 1. A clean `--replace`.
    lab.start_wm_with("2", &["--replace"]);
    until("adoption", || lab.client_list().len() == 2);
    lab.settle();
    check(&lab, "replace");

    // 2. A crash: the root table stays behind, but nobody trusts it while no WM runs.
    let last = lab.wms.len() - 1;
    signal(&lab.wms[last], libc::SIGKILL);
    assert!(wait_exit(&mut lab.wms[last], Duration::from_secs(5)).is_some());
    until("the save-set to rescue both", || lab.parent(down) == lab.root && lab.parent(up) == lab.root);
    assert!(!lab.root_table().is_empty(), "a crashed WM cannot clean up");
    assert_eq!(nfua_common_rs::monitor_scale::ScaleMap::read(&lab.conn, lab.root), None, "stale: no live WM");
    lab.start_wm_at("2");
    until("adoption", || lab.client_list().len() == 2);
    lab.settle();
    check(&lab, "crash");
    assert!(nfua_common_rs::monitor_scale::ScaleMap::read(&lab.conn, lab.root).is_some(), "live again");

    // 3. No push left on the windows, only a client that kept `_NFUA_DPI_AWARE` current.
    let (aware, pushed) = (lab.intern("_NFUA_DPI_AWARE"), lab.intern("_NFUA_WINDOW_SCALE"));
    for &(w, _, pct) in &sizes {
        lab.conn.change_property32(PropMode::REPLACE, w, aware, AtomEnum::CARDINAL, &[2, pct]).unwrap();
    }
    lab.conn.sync().unwrap();
    lab.start_wm_with("2", &["--replace"]);
    until("adoption", || lab.client_list().len() == 2);
    for &(w, _, _) in &sizes {
        lab.conn.delete_property(w, pushed).unwrap();
    }
    lab.conn.sync().unwrap();
    assert!(lab.window_scale(down).is_empty() && lab.window_scale(up).is_empty());
    lab.start_wm_with("2", &["--replace"]);
    until("adoption", || lab.client_list().len() == 2);
    lab.settle();
    check(&lab, "client-kept awareness");
}

/// A fullscreen window stays on its output when its monitor's scale changes, even though its
/// floating (restore) size changes with the scale.
#[test]
fn mixed_dpi_fullscreen_stays_on_its_output_across_a_scale_change() {
    let mut lab = Lab::bare("mixdpifs");
    lab.split_monitors();
    lab.scales_file(r#"{"mode":"native","monitors":{"name:LEFT":{"scale":2.0},"name:RIGHT":{"scale":2.0}}}"#);
    lab.start_wm_at("2");
    until("the table", || lab.status()["monitor_scales"] == serde_json::json!([200, 200]));
    // 600 px wide at x=1700: 220 px on LEFT, 380 on RIGHT, centre on RIGHT.
    let w = lab.aware(1700, 200, 600, 400, 200);
    lab.change_state(w, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    lab.settle();
    assert_eq!(lab.outer(w), (1920, 0, 1920, 1080));
    // RIGHT drops to 100 %: the restore size halves to 300 px, which would overlap LEFT more.
    lab.scales_file(r#"{"mode":"native","monitors":{"name:LEFT":{"scale":2.0},"name:RIGHT":{"scale":1.0}}}"#);
    until("100 pushed", || lab.window_scale(w).first() == Some(&100));
    lab.settle();
    assert_eq!(lab.outer(w), (1920, 0, 1920, 1080), "still fullscreen on RIGHT");
    assert_eq!(lab.window_scale(w)[2], 1);
    // Leaving fullscreen restores it on RIGHT, at its 100 % size.
    lab.change_state(w, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    lab.settle();
    let (x, _, _, _) = lab.outer(w);
    assert!(x >= 1920, "restored on RIGHT, frame at x={x}");
    assert_eq!(lab.client_size(w), (300, 200));
}

/// A pointer wobbling on a seam during a move never resizes the window back and forth.
#[test]
fn mixed_dpi_drag_wobbling_on_the_seam_does_not_flap() {
    let mut lab = Lab::bare("mixdpiwobble");
    lab.split_monitors();
    lab.scales_file(NATIVE_200_100);
    lab.start_wm_at("2");
    until("the table", || lab.status()["monitor_scales"] == serde_json::json!([200, 100]));
    let w = lab.aware(400, 300, 801, 601, 200);
    // Grabbed right of the title's middle (left of its buttons): with the pointer on the seam, the
    // window's centre is well inside LEFT, so the drop keeps it there too.
    let (fx, fy, _, _) = lab.outer(w);
    let grab = (fx + 450, fy + 20);
    lab.pointer(grab.0, grab.1);
    lab.button(1, true);
    lab.settle();
    lab.pointer(1600, 400);
    lab.settle();
    for i in 0..40 {
        lab.pointer(1919 + (i % 2) * 2, 400);
    }
    lab.settle();
    let (nx, _, _, _) = lab.outer(w);
    assert!((1919 - 450..=1921 - 450).contains(&nx), "the drag moved it to the seam: frame at {nx}");
    assert_eq!(lab.client_status(w)["rescales"], 0, "one px either side of the seam is no crossing");
    // Back inside LEFT before the drop (a drop on RIGHT's edge would snap the window onto RIGHT).
    lab.pointer(1700, 400);
    lab.settle();
    lab.button(1, false);
    lab.settle();
    assert_eq!(lab.client_status(w)["rescales"], 0, "and nothing at the drop either");
    assert_eq!(lab.window_scale(w)[0], 200);
}

/// A resize by the right edge that takes the window's centre well over a seam gives it the scale
/// of its new monitor when the drag ends (its origin never moved, so no move ever asked).
#[test]
fn mixed_dpi_right_edge_resize_over_the_seam_rehomes_at_the_end() {
    let mut lab = Lab::bare("mixdpiresize");
    lab.split_monitors();
    lab.scales_file(NATIVE_200_100);
    lab.start_wm_at("2");
    until("the table", || lab.status()["monitor_scales"] == serde_json::json!([200, 100]));
    let w = lab.aware(1500, 300, 300, 200, 200);
    let (fx, fy, fw, fh) = lab.outer(w);
    assert_eq!(lab.window_scale(w)[0], 200);
    // Right edge from 1803 to 3500: 2000 px wide, centre at 2500 on RIGHT; at 100 % it is about
    // 1000 px wide, centre at 2000: still RIGHT, so it settles there.
    lab.drag((fx + fw - 1, fy + fh / 2), (3500, fy + fh / 2));
    until("100 on RIGHT", || lab.window_scale(w).first() == Some(&100));
    lab.settle();
    assert_eq!(lab.window_scale(w)[2], 1);
    assert_eq!(lab.client_status(w)["rescales"], 1);
    // At its new scale it fits RIGHT, so it is shown wholly there (the usual rehome rule: the
    // top-left corner goes into the new home's workarea), never drawn at 100 % over LEFT.
    let (x, _, ow, _) = lab.outer(w);
    assert_eq!(x, 1920, "moved from {fx} onto RIGHT");
    assert!((990..=1010).contains(&ow), "half of about 2000 px: {ow}");
}

/// The client side, live: a `WindowScale` follows the WM's push, rewrites its `_NFUA_DPI_AWARE`
/// with the pct it is drawn at now, and refreshes its table when the WM puts another monitor at the
/// same index at the same scale (generation and monitor stay true without a scale change).
#[test]
fn mixed_dpi_client_keeps_its_awareness_and_generation_current() {
    use nfua_common_rs::monitor_scale::WindowScale;
    let mut lab = Lab::bare("mixdpiclient");
    lab.split_monitors();
    lab.scales_file(
        r#"{"mode":"native","monitors":{"name:LEFT":{"scale":2.0},"name:RIGHT":{"scale":1.0},"name:OTHER":{"scale":1.0}}}"#,
    );
    lab.start_wm_at("2");
    until("the table", || lab.status()["monitor_scales"] == serde_json::json!([200, 100]));
    let gen_of = |lab: &Lab| -> u32 {
        lab.root_table().split(' ').find_map(|p| p.strip_prefix("gen=")).unwrap().parse().unwrap()
    };

    let win = lab.raw_window(400, 300, 801, 601);
    let mut ws = WindowScale::attach(&lab.conn, lab.root, win, 2.0);
    lab.user_position(win, 400, 300);
    lab.map_managed(win);
    let aware = lab.intern("_NFUA_DPI_AWARE");
    assert_eq!(lab.prop32(win, aware), [2, 200]);
    let pump = |lab: &Lab, ws: &mut WindowScale| {
        let mut changes = Vec::new();
        for ev in lab.events() {
            changes.extend(ws.on_event(&lab.conn, &ev));
        }
        changes
    };
    pump(&lab, &mut ws);

    lab.move_to(win, 2100, 200);
    until("100 pushed", || lab.window_scale(win).first() == Some(&100));
    let ch = pump(&lab, &mut ws);
    assert_eq!(ch.iter().map(|c| (c.old, c.new)).collect::<Vec<_>>(), [(2.0, 1.0)]);
    assert_eq!(lab.prop32(win, aware), [2, 100], "the window says the scale it is drawn at now");
    assert_eq!((ws.monitor(), ws.generation()), (1, gen_of(&lab)));

    // Another monitor at RIGHT's place and scale: no relayout, but a new generation and identity.
    let old_gen = gen_of(&lab);
    lab.conn.randr_delete_monitor(lab.root, lab.intern("RIGHT")).unwrap().check().unwrap();
    let m = MonitorInfo {
        name: lab.intern("OTHER"), primary: false, automatic: false, x: RIGHT_RECT.0, y: RIGHT_RECT.1,
        width: RIGHT_RECT.2, height: RIGHT_RECT.3, width_in_millimeters: 500, height_in_millimeters: 300,
        outputs: vec![],
    };
    lab.conn.randr_set_monitor(lab.root, m).unwrap().check().unwrap();
    until("OTHER published", || lab.root_table().contains("OTHER=1920,0,1920,1080,100"));
    let new_gen = gen_of(&lab);
    assert!(new_gen != old_gen);
    until("the new generation pushed", || lab.window_scale(win).get(1) == Some(&new_gen));
    assert!(pump(&lab, &mut ws).is_empty(), "same scale: nothing to relayout");
    assert_eq!((ws.generation(), ws.monitor()), (new_gen, 1));
    assert!(ws.table().is_some_and(|t| t.gen == new_gen && t.monitors[1].name == "OTHER"), "table refreshed");
    assert_eq!(lab.client_status(win)["rescales"], 1);
}
