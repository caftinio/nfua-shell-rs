//! `nfua-latency-probe`: camera-filmable proof of USB report rate, kernel → app input delivery,
//! keyboard poll rate / Rapid Trigger taps / chatter and zero skipped VBlanks, plus where Xorg's
//! `InputThread` runs.
//!
//! Nothing runs while it is closed (no daemon, no autostart). Open with the mouse still, the
//! input thread sleeps in `ppoll` with no timeout and the window repaints only when a new
//! snapshot was published (≤ 10 Hz). The System tab reads `/proc` at 1 Hz only while visible.

pub mod card;
pub mod display_stack;
pub mod evdev;
pub mod glx_be;
pub mod hist;
pub mod hud_feed;
pub mod hwinfo;
pub mod input_thread;
pub mod matcher;
pub mod online;
pub mod present_be;
pub mod proof;
pub mod scene;
pub mod strings;
pub mod ui;
pub mod vblank;
pub mod xi2;
pub mod xorg_sched;

use std::env;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use nfua_common_rs::display_hz::ppoll_ns;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::shm_surface::{self, detect_scale_strict, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::window_geom;
use serde_json::json;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask, Visibility, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use input_thread::{mono_ns, InputThread};
use nfua_probe_core::bench::{BenchCmd, Benchmark};
use nfua_probe_core::wheel::WheelDistance;
use proof::{BackendChoice, BackendKind, ProofConfig, ProofOutcome};
use scene::Sweep;
use ui::{Action, Tab, UiState};

pub const APP_NAME: &str = "nfua-latency-probe";

const HELP: &str = "\
Input polling and frame-skip proof for NFUA OS.

    nfua-latency-probe [--tab TAB]                   open the window (or raise the open one);
                                                     TAB: input, keyboard, frames, system,
                                                     overview (layout b)
    nfua-latency-probe --status                      JSON of the open window's measurements
    nfua-latency-probe --replay FILE.evbin           kernel stream replay: exact Hz and missing
                                                     reports as JSON (cat /dev/input/eventN > FILE)
    nfua-latency-probe --screenshot FILE.png [--tab T | --card] [--replay FILE]
                       [--key-replay FILE]          render a tab (or the 1200×630 proof card)
                                                     to a lossless PNG and exit; --key-replay
                                                     adds a keyboard capture's key stamps
    nfua-latency-probe --validate [--replay FILE] [--handle NAME] [--screenshot FILE.png --card]
                                                     validate the run online at nfuaos.org
                                                     (opt-in; a replay only against a loopback
                                                     --test-api-base http://127.0.0.1:PORT
                                                     server), print the permalink as JSON and
                                                     stamp its id on the card
    nfua-latency-probe --screenshot FILE.png --card --demo x11-direct|x11-composited|xwayland
                                                     the card of a built-in sample run (layout
                                                     checks; never accepted by nfuaos.org)
    nfua-latency-probe --proof-seconds N [--backend auto|present|glx] [--monitor I]
                       [--sweep tile|ghost] [--no-latch] [--hide-cursor] [--hud]
                                                     run the fullscreen VBlank proof, print JSON
    nfua-latency-probe --bench start|cancel|toggle|live
                                                     press the open window's 20s Benchmark
                                                     (or Esc / Space / Live) and print its state
    nfua-latency-probe --quit                        close the open window

In the window: `20s Benchmark` (3-2-1, then 20 s and 20 000 reports, then locked), Space
freezes / resumes the live view, Esc cancels a run, 1–5 pick a tab. On the Keyboard and Overview
tabs every key is measured instead (only while the window has the focus; only timings and a key
class are kept). NFUA_PROBE_LAYOUT=a (default: Mouse Polling · Keyboard / Rapid Trigger ·
Frames & Skips · System) or b (Overview dashboard plus drill-down tabs).
    nfua-latency-probe --standalone                  no single-instance lock or socket";

fn fail(msg: &str, code: u8) -> ExitCode {
    eprintln!("{APP_NAME}: {msg}");
    ExitCode::from(code)
}

fn opt<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>, String> {
    match args.iter().position(|a| a == name) {
        None => Ok(None),
        Some(i) => args.get(i + 1).map(|v| Some(v.as_str())).ok_or_else(|| format!("{name} needs a value")),
    }
}

const VALUE_FLAGS: &[&str] = &["--tab", "--replay", "--key-replay", "--screenshot", "--proof-seconds", "--backend", "--monitor", "--sweep", "--handle", "--demo", "--bench", "--test-api-base"];
const BARE_FLAGS: &[&str] = &["--card", "--status", "--quit", "--standalone", "--no-latch", "--hide-cursor", "--hud", "--validate", "--test-render-badge", "--help", "-h"];

fn check_args(args: &[String]) -> Result<(), String> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if VALUE_FLAGS.contains(&a) {
            i += 2;
        } else if BARE_FLAGS.contains(&a) {
            i += 1;
        } else {
            return Err(format!("unknown argument {a} (see --help)"));
        }
    }
    Ok(())
}

pub fn __nfua_applet_main() -> ExitCode {
    // SAFETY: first thing in the applet's main, before any thread is spawned or libGL is loaded
    // (the multi-call binary dispatches here straight from its own single-threaded `main`).
    unsafe { glx_be::set_driver_env() };
    shm_surface::configure_glibc_allocator();
    let args: Vec<String> = env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    run(&args)
}

fn sock_path() -> PathBuf {
    env::var_os("NFUA_LATENCY_PROBE_SERVER").map_or_else(|| ipc::socket_path(APP_NAME, true), PathBuf::from)
}

fn proof_config(args: &[String], scale: f64) -> Result<ProofConfig, String> {
    let mut c = ProofConfig { scale, ..ProofConfig::default() };
    if let Some(v) = opt(args, "--proof-seconds")? {
        c.seconds = Some(v.parse::<f64>().ok().filter(|s| s.is_finite() && *s > 0.0).ok_or("--proof-seconds needs seconds")?);
    }
    c.backend = match opt(args, "--backend")? {
        None | Some("auto") => BackendChoice::Auto,
        Some("present") => BackendChoice::Present,
        Some("glx") => BackendChoice::Glx,
        Some(o) => return Err(format!("unknown backend {o}")),
    };
    c.sweep = match opt(args, "--sweep")? {
        None | Some("tile") => Sweep::Tile,
        Some("ghost") => Sweep::Ghost,
        Some(o) => return Err(format!("unknown sweep {o}")),
    };
    if let Some(m) = opt(args, "--monitor")? {
        c.monitor = m.parse().map_err(|_| "--monitor needs an index")?;
    }
    c.latch = !args.iter().any(|a| a == "--no-latch");
    c.hide_cursor = args.iter().any(|a| a == "--hide-cursor");
    c.hud = args.iter().any(|a| a == "--hud");
    Ok(c)
}

/// The backend `Auto` resolves to (§4.1).
pub fn resolve_backend(choice: BackendChoice) -> BackendKind {
    match choice {
        BackendChoice::Present => BackendKind::Present,
        BackendChoice::Glx => BackendKind::Glx,
        BackendChoice::Auto => {
            if proof::server_is_nvidia() {
                BackendKind::Glx
            } else {
                BackendKind::Present
            }
        }
    }
}

/// Whether a Present proof outcome should automatically fall back to GLX in `Auto` mode (B06).
fn should_fallback_to_glx(choice: BackendChoice, out: &ProofOutcome) -> bool {
    choice == BackendChoice::Auto
        && out.backend == BackendKind::Present
        && out.stats.flips == 0
        && out.stats.last_ust == 0
        && out.stats.frames > 0
        && !matches!(out.ended, proof::EndReason::Escape | proof::EndReason::Closed | proof::EndReason::Aborted(_))
}

/// Run the proof on its own dedicated X11 connection, feeding the HUD heartbeat if asked.
pub fn run_proof(_conn: &RustConnection, _screen: usize, cfg: &ProofConfig, input: Option<&InputThread>) -> Result<ProofOutcome, String> {
    // B06: Dedicated connection so proof-window events never pollute the main UI queue.
    let (proof_conn, proof_screen) = RustConnection::connect(None).map_err(|e| format!("X11 connection failed: {e}"))?;
    let mut feed = cfg.hud.then(|| hud_feed::feed_dir().and_then(|d| hud_feed::HudFeed::open_in(&d))).flatten();
    let mut progress = |s: &vblank::VblankStats| {
        if let Some(f) = feed.as_mut() {
            let (poll_hz, p99, miss) = input.map_or((0, 0, 0), |t| {
                let g = t.shared.lock();
                let h = g.headline();
                (h.poll.tier().unwrap_or(0), h.intervals.percentile(0.99).unwrap_or(0), h.missing.missing)
            });
            let _ = f.beat(&hud_feed::Beat { poll_hz, p99_us: p99, miss, vbl_miss: s.missed + s.discarded, mono_ns: mono_ns() });
        }
    };
    let mut out = match resolve_backend(cfg.backend) {
        BackendKind::Present => present_be::run(&proof_conn, proof_screen, cfg, &mut progress)?,
        BackendKind::Glx => glx_be::run(&proof_conn, proof_screen, cfg, &mut progress)?,
    };
    if should_fallback_to_glx(cfg.backend, &out) {
        // Present gave no timestamps (`ust == 0`): the GLX path is the one that can time this driver.
        out = glx_be::run(&proof_conn, proof_screen, cfg, &mut progress)?;
    }
    Ok(out)
}

fn run(args: &[String]) -> ExitCode {
    let _ = i18n::reload_active_locale();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if let Err(e) = check_args(args) {
        return fail(&e, 2);
    }
    let tab = match opt(args, "--tab") {
        Ok(None) => None,
        Ok(Some(t)) => match Tab::parse(t) {
            Some(t) => Some(t),
            None => return fail(&format!("unknown tab {t} (input, keyboard, frames, system, overview)"), 2),
        },
        Err(e) => return fail(&e, 2),
    };
    let replay = match opt(args, "--replay") {
        Ok(r) => r.map(PathBuf::from),
        Err(e) => return fail(&e, 2),
    };
    // nfuaos.org, or a loopback mock named on the command line (never an environment variable).
    let api_base = match nfua_probe_core::validate::api_base_from_args(args) {
        Ok(b) => b,
        Err(e) => return fail(&e, 2),
    };
    let test_badge = args.iter().any(|a| a == "--test-render-badge");
    let sock = sock_path();
    if args.iter().any(|a| a == "--status") {
        return match ipc::ask(&sock, "STATUS", Duration::from_secs(3)) {
            AskResult::Reply(r) => {
                println!("{r}");
                ExitCode::SUCCESS
            }
            _ => {
                println!("{}", json!({ "running": false }));
                ExitCode::SUCCESS
            }
        };
    }
    match opt(args, "--bench") {
        Ok(Some(cmd)) => {
            if !["start", "cancel", "toggle", "live"].contains(&cmd) {
                return fail(&format!("unknown benchmark command {cmd} (start, cancel, toggle, live)"), 2);
            }
            return match ipc::ask(&sock, &format!("BENCH\t{cmd}"), Duration::from_secs(3)) {
                AskResult::Reply(r) if r == "OK" => match ipc::ask(&sock, "STATUS", Duration::from_secs(3)) {
                    AskResult::Reply(st) => {
                        let st: serde_json::Value = serde_json::from_str(&st).unwrap_or_default();
                        println!("{}", st["input"]["bench"]);
                        ExitCode::SUCCESS
                    }
                    _ => fail("the open window did not answer", 1),
                },
                _ => fail("no open window", 1),
            };
        }
        Ok(None) => {}
        Err(e) => return fail(&e, 2),
    }
    if args.iter().any(|a| a == "--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return ExitCode::SUCCESS;
    }
    let mut replay_stats = match &replay {
        Some(p) => match std::fs::read(p) {
            Ok(b) => Some(input_thread::replay(&b)),
            Err(e) => return fail(&format!("cannot read {}: {e}", p.display()), 1),
        },
        None => None,
    };
    match opt(args, "--key-replay") {
        Ok(Some(k)) => match std::fs::read(k) {
            Ok(b) => input_thread::replay_keys(replay_stats.get_or_insert_with(input_thread::InputStats::default), &b),
            Err(e) => return fail(&format!("cannot read {k}: {e}"), 1),
        },
        Ok(None) => {}
        Err(e) => return fail(&e, 2),
    }
    let demo = match opt(args, "--demo") {
        Ok(None) => None,
        Ok(Some(k)) => match [display_stack::DisplayStack::X11Direct, display_stack::DisplayStack::X11Composited, display_stack::DisplayStack::XWayland].into_iter().find(|d| d.key() == k) {
            Some(d) => Some(d),
            None => return fail(&format!("unknown display stack {k} (x11-direct, x11-composited, xwayland)"), 2),
        },
        Err(e) => return fail(&e, 2),
    };
    let shot = match opt(args, "--screenshot") {
        Ok(s) => s.map(PathBuf::from),
        Err(e) => return fail(&e, 2),
    };
    let card = args.iter().any(|a| a == "--card");
    if args.iter().any(|a| a == "--validate") {
        let handle = opt(args, "--handle").ok().flatten().unwrap_or("Anonymous").to_string();
        if replay_stats.is_none() && demo.is_none() {
            if let Some(code) = validate_live(&sock) {
                return code;
            }
        }
        return validate_headless(&handle, &api_base, replay_stats, replay.as_deref(), demo, test_badge, shot.as_deref().filter(|_| card));
    }
    if let Some(shot) = shot {
        return screenshot(&shot, tab.unwrap_or(ui::Layout::from_env().first_tab()), card, replay_stats, replay.as_deref(), demo);
    }
    if let Some(stats) = &replay_stats {
        println!("{}", serde_json::to_string_pretty(&stats.to_json(stats.last_ns)).unwrap_or_default());
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--proof-seconds") {
        let Ok((conn, screen)) = RustConnection::connect(None) else {
            return fail("cannot connect to the X display", 1);
        };
        let scale = f64::from(detect_scale_strict(Some(&conn), screen));
        let cfg = match proof_config(args, scale) {
            Ok(c) => c,
            Err(e) => return fail(&e, 2),
        };
        return match run_proof(&conn, screen, &cfg, None) {
            Ok(o) => {
                println!("{}", serde_json::to_string_pretty(&o.to_json()).unwrap_or_default());
                ExitCode::SUCCESS
            }
            Err(e) => fail(&e, 1),
        };
    }
    let standalone = args.iter().any(|a| a == "--standalone");
    let handle = opt(args, "--handle").ok().flatten().unwrap_or("Anonymous").to_string();
    run_gui(tab, standalone, &sock, &handle, &api_base)
}

/// Remove the user, home and host names (as whole words), paths and private fields from a free
/// text put on a shared card or message (pointer names, file names, errors).
pub fn scrub(text: &str) -> String {
    online::scrubber().scrub(text)
}

/// A hardware or OS identifier for a card: paths and private fields go, the name stays whole
/// (a host called `ryzen` or a user called `ti` never touches `AMD Ryzen 9` or `RTX 4070 Ti`).
fn scrub_hw(text: &str) -> String {
    nfua_probe_core::privacy::scrub_structure(text)
}

fn kernel_release() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease").map(|s| s.trim().to_string()).unwrap_or_default()
}

/// `PRETTY_NAME` of an os-release text, else `NAME VERSION_ID`, unquoted.
pub fn os_pretty_name(text: &str) -> Option<String> {
    let field = |key: &str| {
        text.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('=')).map(|v| {
            let v = v.trim();
            v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).or_else(|| v.strip_prefix('\'').and_then(|v| v.strip_suffix('\''))).unwrap_or(v).trim().to_string()
        })
    };
    if let Some(p) = field("PRETTY_NAME").filter(|p| !p.is_empty()) {
        return Some(p);
    }
    let name = field("NAME").filter(|n| !n.is_empty())?;
    Some(match field("VERSION_ID").filter(|v| !v.is_empty()) {
        Some(v) => format!("{name} {v}"),
        None => name,
    })
}

/// The OS name from `/etc/os-release` (or `/usr/lib/os-release`).
fn os_name(root: &Path) -> String {
    ["etc/os-release", "usr/lib/os-release"]
        .iter()
        .find_map(|f| os_pretty_name(&std::fs::read_to_string(root.join(f)).ok()?))
        .unwrap_or_default()
}

/// What does not change while the probe runs: kernel release and OS name.
fn fill_static(st: &mut UiState) {
    st.system.kernel = kernel_release();
    st.system.os = os_name(Path::new("/"));
    st.system.cpu = hwinfo::cpu_model(Path::new("/"));
    st.system.gpu = hwinfo::gpu_model(Path::new("/"));
}

fn timer_slack_ns() -> u64 {
    // SAFETY: PR_GET_TIMERSLACK has no arguments.
    unsafe { libc::prctl(libc::PR_GET_TIMERSLACK, 0, 0, 0, 0) }.max(0) as u64
}

/// Refresh the System tab.
fn sample_system(st: &mut UiState, sampler: &mut xorg_sched::Sampler, display: &str) {
    let root = Path::new("/");
    if st.system.ccds.is_empty() {
        st.system.ccds = xorg_sched::ccd_map(root);
    }
    let proc_root = Path::new("/proc");
    st.system.xorg_pid = xorg_sched::find_xorg(proc_root, display);
    st.system.rows = st.system.xorg_pid.map_or_else(Vec::new, |pid| sampler.sample(proc_root, pid, &st.system.ccds, mono_ns()));
    st.system.virtual_display = !st.system.rows.iter().any(|r| r.comm == "InputThread");
    st.system.sched = xorg_sched::sched_state(root);
    st.system.kernel = kernel_release();
    if st.system.os.is_empty() {
        st.system.os = os_name(root);
    }
    st.system.slack_ns = timer_slack_ns();
}

fn fill_frames(st: &mut UiState, conn: &RustConnection, screen: usize) {
    st.frames.crtcs = proof::crtc_list(conn, screen);
    let nvidia = proof::server_is_nvidia();
    st.frames.warnings = proof::preflight_warnings(conn, screen, nvidia);
    st.display = Some(display_stack::detect(conn, screen));
    st.frames.backend = if nvidia { "GLX (NVIDIA)" } else if present_be::present_version(conn).is_some() { "XPresent" } else { "—" };
}

/// Read the OS acceleration of the measured pointer (or the first libinput one) from the server.
fn refresh_accel(st: &mut UiState, conn: &RustConnection, pointers: &[xi2::XiPointer], measured: Option<u16>) {
    use nfua_probe_core::accel::MouseAccelState;
    st.accel = Some(if st.display == Some(display_stack::DisplayStack::XWayland) {
        // XWayland exposes no libinput properties: the compositor owns acceleration.
        MouseAccelState::wayland()
    } else {
        let atoms = xi2::AccelAtoms::get(conn);
        let listed;
        let list = if pointers.is_empty() {
            listed = xi2::list_pointers(conn);
            &listed[..]
        } else {
            pointers
        };
        match xi2::accel_device(conn, atoms, list, measured) {
            Some(id) => xi2::read_accel(conn, atoms, id),
            None => MouseAccelState::unknown(),
        }
    });
}

fn text_engine() -> Option<TextEngine> {
    let mut t = TextEngine::new(None)?;
    t.set_mode(TextMode::HardPixel);
    Some(t)
}

/// The language the card is drawn in (`uk` or the active locale's code).
fn card_lang() -> &'static str {
    i18n::resolve_locale(i18n::current_locale()).code
}

/// The state of a run without a window: a replay (or nothing), the static facts and, with an X
/// connection, the monitors, display stack and Xorg's input thread.
fn headless_state(tab: Tab, sample_system_tab: bool, replay: Option<input_thread::InputStats>, replay_path: Option<&Path>) -> UiState {
    let conn = RustConnection::connect(None).ok();
    let scale = detect_scale_strict(conn.as_ref().map(|c| &c.0), conn.as_ref().map_or(0, |c| c.1));
    let mut st = UiState::new(scale);
    st.palette = ui::Palette::from_theme();
    st.tab = tab;
    fill_static(&mut st);
    if let Some(r) = replay {
        st.now_ns = r.last_ns;
        st.input = r;
        st.replay_name = replay_path.and_then(|p| p.file_name()).map(|n| scrub(&n.to_string_lossy()));
    }
    if let Some((c, screen)) = &conn {
        fill_frames(&mut st, c, *screen);
        st.input.pointers = xi2::list_pointers(c);
        let pointers = st.input.pointers.clone();
        refresh_accel(&mut st, c, &pointers, None);
        if sample_system_tab {
            let display = env::var("DISPLAY").unwrap_or_default();
            let mut sampler = xorg_sched::Sampler::new();
            sample_system(&mut st, &mut sampler, &display);
        }
    }
    st
}

/// The summary a card shows: the scrubbed live state, or the built-in sample run on `demo`.
fn card_summary(st: &UiState, demo: Option<display_stack::DisplayStack>, test_badge: bool) -> nfua_probe_core::summary::ProbeSummary {
    match demo {
        Some(d) => {
            let mut s = nfua_probe_core::demo::summary(nfua_probe_core::summary::Platform::Linux);
            s.display_stack = Some(card::stack_kind(d));
            // A sample is never a live run: nfuaos.org refuses it, and its card carries no
            // validation badge unless a test render asks for one.
            s.replay = true;
            s.demo_badge = test_badge;
            // Generic sample hardware, units and decimals in the card's language.
            nfua_probe_core::demo::localize(&mut s, card_lang());
            s.monitor = s.monitor.replace(" Hz", &format!(" {}", strings::tr_in(card_lang(), "Hz")));
            s
        }
        None => card::summary(&card_state(st), card_lang()),
    }
}

fn save_card(path: &Path, text: &mut TextEngine, sum: &nfua_probe_core::summary::ProbeSummary, scale: f32) -> Result<(), String> {
    card::render(text, sum, card_lang(), scale).save_png(path)
}

fn screenshot(path: &Path, tab: Tab, card: bool, replay: Option<input_thread::InputStats>, replay_path: Option<&Path>, demo: Option<display_stack::DisplayStack>) -> ExitCode {
    let mut st = headless_state(tab, tab == Tab::System || card, replay, replay_path);
    let Some(mut text) = text_engine() else {
        return fail("no usable font", 1);
    };
    let result = if card {
        save_card(path, &mut text, &card_summary(&st, demo, false), st.scale)
    } else {
        let w = (ui::WIN_W * st.scale).round() as u32;
        let h = (ui::WIN_H * st.scale).round() as u32;
        let mut surf = ShmSurface::new_offscreen(w, h);
        ui::render(&mut surf, &mut text, &mut st);
        surf.save_png(path)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(&format!("cannot write {}: {e}", path.display()), 1),
    }
}

/// `--validate` with the window open: press its `Validate online` and wait for the answer.
/// `None` when no window runs.
fn validate_live(sock: &Path) -> Option<ExitCode> {
    let status = |sock: &Path| match ipc::ask(sock, "STATUS", Duration::from_secs(3)) {
        AskResult::Reply(r) => serde_json::from_str::<serde_json::Value>(&r).ok(),
        _ => None,
    };
    let before = status(sock)?;
    let seq0 = before["validation"]["seq"].as_u64().unwrap_or(0);
    if !matches!(ipc::ask(sock, "VALIDATE", Duration::from_secs(3)), AskResult::Reply(_)) {
        return Some(fail("the open window did not answer", 1));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        let Some(st) = status(sock) else { return Some(fail("the window closed", 1)) };
        let v = &st["validation"];
        if v["seq"].as_u64().unwrap_or(0) > seq0 && v["running"] != true {
            return Some(match (v["id"].as_str(), v["error"].as_str()) {
                (_, Some(e)) => fail(e, 1),
                (Some(id), None) => {
                    println!("{}", json!({ "id": id, "url": v["url"] }));
                    ExitCode::SUCCESS
                }
                _ => fail("no answer", 1),
            });
        }
    }
    Some(fail("validation timed out", 1))
}

/// `--validate`: the opt-in online validation of a replay (or a sample run) without a window.
fn validate_headless(
    handle: &str,
    api_base: &str,
    replay: Option<input_thread::InputStats>,
    replay_path: Option<&Path>,
    demo: Option<display_stack::DisplayStack>,
    test_badge: bool,
    card_png: Option<&Path>,
) -> ExitCode {
    let st = headless_state(Tab::Input, true, replay, replay_path);
    let mut sum = card_summary(&st, demo, test_badge);
    match online::validate(&sum, handle, api_base) {
        Ok(v) => {
            println!("{}", json!({ "id": v.id, "url": v.url }));
            if let Some(png) = card_png {
                sum.validated_id = Some(v.id.clone());
                let Some(mut text) = text_engine() else {
                    return fail("no usable font", 1);
                };
                if let Err(e) = save_card(png, &mut text, &sum, st.scale) {
                    return fail(&format!("cannot write {}: {e}", png.display()), 1);
                }
            }
            ExitCode::SUCCESS
        }
        Err(nfua_probe_core::validate::ValidateError::NotReady(n)) => fail(&n.message(card_lang()), 1),
        Err(e) => fail(&e.to_string(), 1),
    }
}

fn status_json(st: &UiState, input: &InputThread) -> serde_json::Value {
    let snap = input.shared.lock().clone();
    json!({
        "running": true,
        "pid": std::process::id(),
        "tab": st.tab.id(),
        "layout": st.layout.key(),
        "input": snap.to_json(mono_ns()),
        "frame_verdict": ui::frame_verdict(st).map(|v| v.badge("en")),
        "xi2": { "packets": snap.xi2.packets },
        "kernel": { "packets": snap.kernel.packets },
        "proof": st.frames.last.as_ref().map(ProofOutcome::to_json),
        "monitors": st.frames.crtcs.len(),
        "display_stack": st.display.map(display_stack::DisplayStack::key),
        "mouse_accel": st.accel.as_ref().map(|a| json!({ "state": a.key(), "detail": a.detail() })),
        "scroll": {
            "x": st.scroll.x,
            "y": st.scroll.y,
            "max_x": st.scroll.max().0,
            "max_y": st.scroll.max().1,
            "v_bar": st.scroll.v_bar().map(|(track, thumb)| [[track.0, track.1, track.2, track.3], [thumb.0, thumb.1, thumb.2, thumb.3]]),
            "h_bar": st.scroll.h_bar().map(|(track, thumb)| [[track.0, track.1, track.2, track.3], [thumb.0, thumb.1, thumb.2, thumb.3]]),
            "scale": st.scale,
        },
        "system": {
            "sampling_left": st.system.sampling_left,
        },
        "backend": st.frames.backend,
        "validation": {
            "running": st.validating,
            "id": st.validated.as_ref().map(|v| v.id.clone()),
            "url": st.validated.as_ref().map(|v| v.url.clone()),
            "error": st.validation_error,
            "seq": st.validation_seq,
        },
    })
}

fn pictures_dir() -> PathBuf {
    let home = nfua_common_rs::paths::home_dir();
    let dirs = std::fs::read_to_string(nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Config).join("user-dirs.dirs")).unwrap_or_default();
    for l in dirs.lines() {
        if let Some(v) = l.strip_prefix("XDG_PICTURES_DIR=") {
            let v = v.trim_matches('"').replace("$HOME", &home.to_string_lossy());
            return PathBuf::from(v);
        }
    }
    home.join("Pictures")
}

/// What a shared proof card may show, copied field by field from the live state: the numbers,
/// the pointer model (scrubbed, de-duplicated) and fixed labels. Device nodes, error texts, file
/// names, the user, the machine and the time never reach it.
pub fn card_state(st: &UiState) -> UiState {
    use input_thread::{InputStats, KernelState};
    let src = &st.input;
    let mut card = UiState::new(st.scale);
    card.card = true;
    card.tab = st.tab;
    card.log_y = st.log_y;
    card.now_ns = st.now_ns;
    card.configured = src.node.as_deref().and_then(ui::configured_rate);
    card.input = InputStats {
        kernel: src.kernel.clone(),
        xi2: src.xi2.clone(),
        matcher: src.matcher.clone(),
        overflow: src.overflow,
        bursts: src.bursts,
        wakeups: src.wakeups,
        source_id: src.source_id,
        node: None,
        kernel_state: match src.kernel_state {
            KernelState::On => KernelState::On,
            KernelState::NoAccess => KernelState::NoAccess,
            KernelState::NoNode => KernelState::NoNode,
            KernelState::Error(_) => KernelState::Error(String::new()),
        },
        pointers: src
            .pointers
            .iter()
            .map(|p| xi2::XiPointer { id: p.id, name: scrub(&ui::dedupe_name(&p.name)), node: None, enabled: p.enabled })
            .collect(),
        error: None,
        last_ns: src.last_ns,
        bench: src.bench,
        xwayland: src.xwayland,
        // The card carries no keyboard numbers (and never a key log).
        keys: nfua_probe_core::keyboard::KeyStats::default(),
        kbd: src.kbd,
        kbd_node: None,
        kbd_armed: false,
    };
    // A replay is marked as one, without its file name.
    card.replay_name = st.replay_name.as_ref().map(|_| "•••".to_string());
    let f = &st.frames;
    card.frames = ui::FramesState {
        crtcs: f.crtcs.clone(),
        monitor: f.monitor,
        backend: f.backend,
        warnings: f.warnings.clone(),
        sweep: f.sweep,
        latch: f.latch,
        hide_cursor: f.hide_cursor,
        step: f.step,
        shutter: f.shutter,
        hud: f.hud,
        last: f.last.clone(),
    };
    let sys = &st.system;
    card.system = ui::SystemState {
        xorg_pid: sys.xorg_pid,
        rows: sys.rows.clone(),
        ccds: sys.ccds.clone(),
        // The mode only: game names and PIDs never reach a card.
        sched: sys.sched.as_deref().map(|t| format!("nfua-sched · {}", scrub(&xorg_sched::sched_mode(t)))),
        kernel: scrub_hw(&sys.kernel),
        os: scrub_hw(&sys.os),
        cpu: scrub_hw(&sys.cpu),
        gpu: scrub_hw(&sys.gpu),
        slack_ns: sys.slack_ns,
        virtual_display: sys.virtual_display,
        sampling_left: 0,
    };
    card.display = st.display;
    card.validated = st.validated.clone();
    card.accel = st.accel.clone();
    card.api_base = st.api_base.clone();
    card
}

/// Render the 1200×630 proof card PNG: the validated snapshot when this run was validated (so
/// the card shows exactly what the permalink shows), else the scrubbed live state.
fn export_card(st: &UiState, validated: Option<&nfua_probe_core::summary::ProbeSummary>, text: &mut TextEngine) -> Result<PathBuf, String> {
    let sum = validated.cloned().unwrap_or_else(|| card::summary(&card_state(st), card_lang()));
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let dir = pictures_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("nfua-latency-probe-{stamp}.png"));
    save_card(&path, text, &sum, st.scale)?;
    Ok(path)
}

/// Scrubbed JSON snapshot exported from Tab 4 (`Export JSON`), carrying zero private paths or hostnames.
pub fn export_json_value(st: &UiState) -> serde_json::Value {
    let card = card_state(st);
    let now = st.now_ns.max(card.input.last_ns);
    json!({
        "input": card.input.to_json(now),
        "frame_verdict": ui::frame_verdict(&card).map(|v| v.badge("en")),
        "proof": card.frames.last.as_ref().map(ProofOutcome::to_json),
        "monitors": card.frames.crtcs.len(),
        "display_stack": card.display.map(display_stack::DisplayStack::key),
        "mouse_accel": card.accel.as_ref().map(|a| json!({ "state": a.key(), "detail": a.detail() })),
        "system": {
            "os": card.system.os,
            "kernel": card.system.kernel,
            "cpu": card.system.cpu,
            "gpu": card.system.gpu,
            "scheduler": card.system.sched,
            "timer_slack_ns": card.system.slack_ns,
        },
        "backend": card.frames.backend,
    })
}

fn export_json(st: &UiState) -> Result<PathBuf, String> {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let dir = pictures_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("nfua-latency-probe-{stamp}.json"));
    let body = serde_json::to_string_pretty(&export_json_value(st)).map_err(|e| e.to_string())?;
    std::fs::write(&path, body).map_err(|e| e.to_string())?;
    Ok(path)
}

type Outcome = Result<nfua_probe_core::validate::Validated, nfua_probe_core::validate::ValidateError>;

/// The result of a validation thread with the run generation it was started on, handed to the
/// window through an eventfd.
struct Pending {
    result: std::sync::Mutex<Option<(u64, Outcome)>>,
    fd: i32,
}

impl Pending {
    fn new() -> Option<std::sync::Arc<Self>> {
        // SAFETY: plain eventfd creation.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        (fd >= 0).then(|| std::sync::Arc::new(Self { result: std::sync::Mutex::new(None), fd }))
    }
    fn put(&self, run_gen: u64, r: Outcome) {
        *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some((run_gen, r));
        let one: u64 = 1;
        // SAFETY: eventfd write of 8 bytes.
        unsafe { libc::write(self.fd, (&one as *const u64).cast(), 8) };
    }
    fn take(&self) -> Option<(u64, Outcome)> {
        let mut v = 0u64;
        // SAFETY: eventfd read of 8 bytes.
        unsafe { libc::read(self.fd, (&mut v as *mut u64).cast(), 8) };
        self.result.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        // SAFETY: our fd.
        unsafe { libc::close(self.fd) };
    }
}

/// Open `url` in the user's browser without waiting for it: only an exact
/// `https://nfuaos.org/probe/v/<id>` permalink (or one of a loopback test server).
fn open_url(url: &str) {
    if !nfua_probe_core::validate::openable_permalink(url) {
        return;
    }
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(url).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
}

/// How long a button waits for the input thread to apply a benchmark command.
const BENCH_SYNC: Duration = Duration::from_millis(500);

/// `timerfd` armed at 1 Hz only while the System tab actively samples (`Sample 10 s`).
struct Ticker {
    fd: i32,
    armed: bool,
}

impl Ticker {
    fn new() -> Self {
        // SAFETY: plain timerfd creation.
        let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC | libc::TFD_NONBLOCK) };
        Self { fd, armed: false }
    }
    fn set(&mut self, on: bool) {
        if on == self.armed || self.fd < 0 {
            return;
        }
        let ts = |s| libc::timespec { tv_sec: s, tv_nsec: 0 };
        let spec = libc::itimerspec { it_interval: ts(if on { 1 } else { 0 }), it_value: ts(if on { 1 } else { 0 }) };
        // SAFETY: valid timerfd and spec.
        unsafe { libc::timerfd_settime(self.fd, 0, &spec, std::ptr::null_mut()) };
        self.armed = on;
    }
    fn drain(&self) {
        let mut v = 0u64;
        // SAFETY: timerfd read of 8 bytes.
        unsafe { libc::read(self.fd, (&mut v as *mut u64).cast(), 8) };
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: our fd.
            unsafe { libc::close(self.fd) };
        }
    }
}

/// One arrow key, logical px (three lines).
const WHEEL_STEP: f32 = 48.0;

/// One wheel notch as configured in NFUA's wheel settings (`<config>/nfua/scroll/config.json`,
/// `lines` 1–20). While the `nfua-scroll-watch` helper runs it already scales the driver's
/// wheel clicks for every window, so the probe then scrolls the default three lines per click
/// (the configured distance is applied once, by the helper, never twice).
pub fn wheel_from(config: Option<&str>, helper_running: bool) -> WheelDistance {
    if helper_running {
        return WheelDistance::default();
    }
    let Some(v) = config.and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok()) else {
        return WheelDistance::default();
    };
    if v.get("enabled").and_then(serde_json::Value::as_bool) == Some(false) {
        return WheelDistance::default();
    }
    match v.get("lines").and_then(serde_json::Value::as_u64) {
        Some(n) if n >= 1 => WheelDistance::Lines((n as u32).min(nfua_probe_core::wheel::MAX_LINES)),
        _ => WheelDistance::default(),
    }
}

/// The wheel distance of this session, re-read at most once a second (the settings may change
/// while the probe runs).
struct WheelCfg {
    dist: WheelDistance,
    read_at: Option<std::time::Instant>,
}

impl WheelCfg {
    fn new() -> Self {
        Self { dist: WheelDistance::default(), read_at: None }
    }

    fn get(&mut self) -> WheelDistance {
        if self.read_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            self.dist = wheel_from(std::fs::read_to_string(wheel_config_path()).ok().as_deref(), wheel_helper_running());
            self.read_at = Some(std::time::Instant::now());
        }
        self.dist
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// `$NFUA_SCROLL_CONFIG`, else `<config>/nfua/scroll/config.json`.
fn wheel_config_path() -> PathBuf {
    env_path("NFUA_SCROLL_CONFIG").unwrap_or_else(|| {
        nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Config).join(nfua_common_rs::paths::ROOT).join("scroll").join("config.json")
    })
}

/// The wheel helper publishes `nfua-scroll_<display>.status.json` (with its `pid`) while it runs.
fn wheel_helper_running() -> bool {
    let Some(dir) = env_path("NFUA_SCROLL_RUN").or_else(|| env_path("XDG_RUNTIME_DIR")) else { return false };
    let disp = std::env::var("DISPLAY").unwrap_or_default();
    let n = disp.rsplit(':').next().unwrap_or("").split('.').next().unwrap_or("");
    let Ok(text) = std::fs::read_to_string(dir.join(format!("nfua-scroll_{n}.status.json"))) else { return false };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("pid").and_then(serde_json::Value::as_u64))
        .is_some_and(|pid| pid > 0 && Path::new(&format!("/proc/{pid}")).exists())
}

/// `_NET_WORKAREA` of the screen as `(x, y, w, h)`, the whole screen without one.
/// The keyboard focus is on `win`: set on it, or `PointerRoot` with the pointer in it (a bare X
/// server without a window manager).
fn has_focus(conn: &RustConnection, root: Window, win: Window) -> bool {
    let Some(f) = conn.get_input_focus().ok().and_then(|c| c.reply().ok()) else { return false };
    match f.focus {
        w if w == win => true,
        // `PointerRoot`.
        1 => conn.query_pointer(root).ok().and_then(|c| c.reply().ok()).is_some_and(|p| p.child == win),
        _ => false,
    }
}

fn work_area(conn: &RustConnection, screen: usize) -> (i32, i32, i32, i32) {
    let scr = &conn.setup().roots[screen];
    let fallback = nfua_common_rs::x11::Rect { x: 0, y: 0, width: i32::from(scr.width_in_pixels), height: i32::from(scr.height_in_pixels) };
    let wa = nfua_common_rs::x11::workarea(conn, scr.root, fallback);
    (wa.x, wa.y, wa.width, wa.height)
}

fn atom(conn: &RustConnection, name: &[u8]) -> Option<u32> {
    conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom)
}

fn read_extents(conn: &RustConnection, win: Window, prop: u32) -> Option<(i32, i32, i32, i32)> {
    let r = conn.get_property(false, win, prop, AtomEnum::CARDINAL, 0, 4).ok()?.reply().ok()?;
    let v: Vec<u32> = r.value32()?.collect();
    let c = |i: usize| v.get(i).map(|&x| x.min(4096) as i32);
    Some((c(0)?, c(1)?, c(2)?, c(3)?))
}

/// The frame `(left, right, top, bottom)` the window manager is going to put around the unmapped
/// `win`: asked with `_NET_REQUEST_FRAME_EXTENTS` when the manager offers it, otherwise a title
/// bar and thin borders at `scale` when some manager runs, nothing on a bare X server.
fn frame_extents(conn: &RustConnection, root: Window, win: Window, scale: f32) -> (i32, i32, i32, i32) {
    let supported: Vec<u32> = atom(conn, b"_NET_SUPPORTED")
        .and_then(|a| conn.get_property(false, root, a, AtomEnum::ATOM, 0, 4096).ok()?.reply().ok())
        .and_then(|r| r.value32().map(|v| v.collect()))
        .unwrap_or_default();
    let (Some(req), Some(prop)) = (atom(conn, b"_NET_REQUEST_FRAME_EXTENTS"), atom(conn, b"_NET_FRAME_EXTENTS")) else {
        return (0, 0, 0, 0);
    };
    if supported.contains(&req) {
        let ev = ClientMessageEvent::new(32, win, req, [0u32; 5]);
        let _ = conn.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ev);
        let _ = conn.flush();
        // The manager answers right away; give it 200 ms.
        for _ in 0..40 {
            if let Some(e) = read_extents(conn, win, prop) {
                return e;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    if supported.is_empty() {
        return (0, 0, 0, 0);
    }
    let b = ui::border(1.0, scale);
    (b, b, (32.0 * scale).round() as i32, b)
}

fn run_gui(tab: Option<Tab>, standalone: bool, sock: &Path, handle: &str, api_base: &str) -> ExitCode {
    let show = format!("SHOW\t{}", tab.map_or("", Tab::id));
    let _lock = if standalone {
        None
    } else {
        match InstanceLock::acquire_app(APP_NAME) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                return if ipc::hand_over(sock, &show, Duration::from_secs(8), Duration::from_secs(3)).is_some() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                };
            }
            Err(_) => None,
        }
    };
    let Ok((conn, screen)) = RustConnection::connect(None) else {
        return fail("cannot connect to the X display", 1);
    };
    let scale = detect_scale_strict(Some(&conn), screen);
    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::BUTTON1_MOTION
        | EventMask::KEY_PRESS
        | EventMask::KEY_RELEASE
        | EventMask::FOCUS_CHANGE
        | EventMask::ENTER_WINDOW
        | EventMask::LEAVE_WINDOW
        | EventMask::VISIBILITY_CHANGE;
    // Never larger than the work area: the window is created at the preferred size, the frame the
    // window manager will add is asked for, and only then the final size is set before mapping.
    let wa = work_area(&conn, screen);
    let (x, y, ww, wh, min_w, min_h) = ui::initial_geometry(wa, (0, 0, 0, 0), scale);
    // Resizable and maximizable: a minimum size and no maximum.
    let Ok(win) = window_geom::create_zero_flicker_window(&conn, screen, x, y, ww, wh, min_w, min_h, None, mask) else {
        return fail("cannot create the window", 1);
    };
    let frame = frame_extents(&conn, win.root, win.window, scale);
    let (x, y, ww, wh, min_w, min_h) = ui::initial_geometry(wa, frame, scale);
    window_geom::apply_normal_hints(&conn, win.window, x, y, ww, wh, min_w, min_h, None);
    let _ = conn.configure_window(
        win.window,
        &ConfigureWindowAux::new().x(x).y(y).width(ww).height(wh),
    );
    window_geom::set_wm_class(&conn, win.window, APP_NAME, APP_NAME);
    window_geom::set_window_title(&conn, win.window, strings::tr("NFUA Latency Probe"));
    let Some(mut text) = text_engine() else {
        return fail("no usable font", 1);
    };
    // A test harness may point device discovery at a fake root, so a hidden test display never
    // opens the host's input nodes.
    let input_root = env::var_os("NFUA_PROBE_INPUT_ROOT").filter(|_| env::var("NFUA_HARNESS").is_ok_and(|v| v == "1")).map_or_else(|| PathBuf::from("/"), PathBuf::from);
    let input = match InputThread::start(input_root) {
        Ok(t) => t,
        Err(e) => return fail(&format!("cannot start the input thread: {e}"), 1),
    };
    let keys = PhysicalKeys::from_connection(&conn);
    let display = env::var("DISPLAY").unwrap_or_default();
    let mut theme_cache = nfua_common_rs::theme::ThemeCache::new();
    let mut st = UiState::new(scale);
    st.palette = ui::Palette::for_mode(theme_cache.snapshot().apps_mode);
    st.api_base = api_base.to_string();
    st.tab = tab.unwrap_or(st.layout.first_tab());
    fill_static(&mut st);
    fill_frames(&mut st, &conn, screen);
    // Acceleration: read now, then again whenever a device property or the device list changes
    // (events, no polling), on tab switches and with the System tab's 1 Hz sample.
    xi2::select_changes(&conn, win.root);
    let accel_now = |st: &mut UiState| {
        let (pointers, measured) = {
            let g = input.shared.lock();
            (g.pointers.clone(), g.source_id)
        };
        refresh_accel(st, &conn, &pointers, measured);
    };
    accel_now(&mut st);
    let mut accel_source = None;
    let mut sampler = xorg_sched::Sampler::new();
    // Online validation: the result comes back through `pending`, the link goes on CLIPBOARD.
    let pending = Pending::new();
    let mut clip = nfua_common_rs::clipboard::ClipboardManager::new(&conn).ok();
    let mut validated_summary: Option<nfua_probe_core::summary::ProbeSummary> = None;
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let mut paint = |st: &mut UiState, surf: &mut ShmSurface, text: &mut TextEngine| {
        if theme_cache.refresh() {
            st.palette = ui::Palette::for_mode(theme_cache.snapshot().apps_mode);
        }
        st.input = input.shared.lock().clone();
        st.now_ns = mono_ns();
        ui::render(surf, text, st);
        let _ = surf.present(&conn, win.window, win.gc, win.depth);
        let _ = conn.flush();
    };
    paint(&mut st, &mut surf, &mut text);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let mut server = if standalone { None } else { LineServer::bind(sock).ok().flatten() };
    let mut ticker = Ticker::new();
    let mut mapped = false;
    let mut visible = true;
    let mut quit = false;
    let mut seen_gen = 0u64;
    let mut seen_bench = Benchmark::new();
    // X auto-repeat sends release + press with one timestamp: holding Space must not flicker.
    let mut space_released_at: Option<u32> = None;
    let mut size = (ww, wh);
    // A scroll bar thumb being dragged: vertical?, grab offset.
    let mut dragging: Option<(bool, i32)> = None;
    let mut wheel = WheelCfg::new();
    // Keys are measured only while this window has the focus and a keyboard tab shows.
    let mut focused = false;
    let arm = |st: &UiState, focused: bool| {
        let on = focused && st.tab.measures_keys();
        if input.shared.control.kbd_armed.swap(on, std::sync::atomic::Ordering::SeqCst) != on {
            input.shared.wake();
        }
    };
    let x_fd = conn.stream().as_raw_fd();
    while !quit {
        // Armed only during an explicit `Sample 10 s` run: an idle System tab never wakes.
        if st.tab != Tab::System || !mapped || !visible {
            st.system.sampling_left = 0;
        }
        ticker.set(st.system.sampling_left > 0);
        let mut fds: Vec<libc::pollfd> = vec![
            libc::pollfd { fd: x_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: input.shared.notify_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: ticker.fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: pending.as_ref().map_or(-1, |p| p.fd), events: libc::POLLIN, revents: 0 },
        ];
        if let Some(s) = &server {
            fds.push(libc::pollfd { fd: s.listener_fd(), events: libc::POLLIN, revents: 0 });
            fds.extend(s.client_fds_iter().map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }));
        }
        let pending_ev = conn.poll_for_event().ok().flatten();
        if pending_ev.is_none() && ppoll_ns(&mut fds, None).is_err() {
            break;
        }
        let mut repaint = false;
        if fds[1].revents != 0 {
            input.shared.take_notify();
            let g = input.generation();
            if g != seen_gen {
                seen_gen = g;
                repaint |= mapped && visible && st.tab.live_input();
                // A run that just ended says so in the message bar too.
                let (bench, packets) = {
                    let s = input.shared.lock();
                    (s.bench, s.headline().packets)
                };
                if bench.frozen() && !seen_bench.frozen() && bench != seen_bench {
                    let lang = card_lang();
                    match bench.state(0) {
                        nfua_probe_core::bench::BenchState::Incomplete { packets } => {
                            st.message = Some((Benchmark::incomplete_message(packets, lang), true));
                        }
                        nfua_probe_core::bench::BenchState::Locked { run: true, .. } => {
                            st.message = Some((bench.view(0, packets, lang).title, false));
                        }
                        _ => {}
                    }
                    repaint = mapped;
                }
                seen_bench = bench;
                // A new measured pointer: its own acceleration.
                let src = input.shared.lock().source_id;
                if src != accel_source {
                    accel_source = src;
                    accel_now(&mut st);
                }
            }
        }
        if fds[2].revents != 0 {
            ticker.drain();
            if st.system.sampling_left > 0 {
                st.system.sampling_left -= 1;
                sample_system(&mut st, &mut sampler, &display);
                st.display = Some(display_stack::detect(&conn, screen));
                accel_now(&mut st);
                repaint = true;
            }
        }
        if fds[3].revents != 0 {
            if let Some((run_gen, r)) = pending.as_ref().and_then(|p| p.take()) {
                st.validating = false;
                repaint = true;
                // The numbers changed while the request was out (Reset, Live, a new run, another
                // pointer): its id describes numbers that are gone.
                let current = input.shared.lock().bench.run_gen();
                let r = if run_gen == current { Some(r) } else { None };
                match r {
                    None => {
                        validated_summary = None;
                        st.validated = None;
                        let why = strings::tr("Validation discarded: the numbers changed").to_string();
                        st.message = Some((why.clone(), true));
                        st.validation_error = Some(why);
                    }
                    Some(Ok(v)) => {
                        if let Some(c) = clip.as_mut() {
                            c.set_text(&conn, win.window, v.url.clone());
                        }
                        open_url(&v.url);
                        st.message = Some((format!("{}: {} ({})", strings::tr("Validated"), v.short_url(), strings::tr("copied")), false));
                        if let Some(sum) = validated_summary.as_mut() {
                            sum.validated_id = Some(v.id.clone());
                        }
                        st.validated = Some(v);
                        st.validation_error = None;
                    }
                    Some(Err(e)) => {
                        validated_summary = None;
                        let why = match e {
                            nfua_probe_core::validate::ValidateError::NotReady(n) => n.message(card_lang()),
                            other => scrub(&other.summary(card_lang())),
                        };
                        st.message = Some((format!("{}: {why}", strings::tr("Validation failed")), true));
                        st.validation_error = Some(why);
                    }
                }
                st.validation_seq += 1;
            }
        }
        let mut actions: Vec<Action> = Vec::new();
        let mut next = pending_ev;
        loop {
            let ev = match next.take() {
                Some(e) => e,
                None => match conn.poll_for_event() {
                    Ok(Some(e)) => e,
                    Ok(None) => break,
                    Err(_) => {
                        quit = true;
                        break;
                    }
                },
            };
            match ev {
                Event::Expose(e) if e.count == 0 => repaint = true,
                // Only this window's own: the proof window shares the connection, and its map,
                // unmap and destroy must neither blank nor close the probe.
                Event::MapNotify(m) if m.window == win.window => {
                    mapped = true;
                    repaint = true;
                }
                Event::UnmapNotify(u) if u.window == win.window => mapped = false,
                Event::VisibilityNotify(v) if v.window == win.window => {
                    visible = v.state != Visibility::FULLY_OBSCURED;
                    repaint |= visible;
                }
                Event::ConfigureNotify(c) if c.window == win.window => {
                    let new = (u32::from(c.width), u32::from(c.height));
                    if new != size && new.0 > 0 && new.1 > 0 {
                        size = new;
                        surf.ensure_size(&conn, new.0, new.1);
                        repaint = true;
                    }
                }
                Event::ButtonPress(b) => {
                    let (bx, by) = (i32::from(b.event_x), i32::from(b.event_y));
                    let shift = u16::from(b.state) & 1 != 0;
                    let step = if (4..=7).contains(&b.detail) { wheel.get().notch_px(scale, st.scroll.page_h()) } else { 0 };
                    match b.detail {
                        1 => match st.scroll.press(bx, by) {
                            ui::BarPress::Miss => {
                                if let Some(a) = st.hit(bx, by) {
                                    actions.push(a);
                                }
                            }
                            ui::BarPress::Paged => repaint = true,
                            ui::BarPress::Thumb { vertical, grab } => dragging = Some((vertical, grab)),
                        },
                        4 | 5 => {
                            let d = if b.detail == 4 { -step } else { step };
                            let (dx, dy) = if shift { (d, 0) } else { (0, d) };
                            repaint |= st.scroll.scroll_by(dx, dy);
                        }
                        6 | 7 => repaint |= st.scroll.scroll_by(if b.detail == 6 { -step } else { step }, 0),
                        _ => {}
                    }
                }
                Event::MotionNotify(m) => {
                    if let Some((vertical, grab)) = dragging {
                        let pos = if vertical { m.event_y } else { m.event_x };
                        repaint |= st.scroll.drag(vertical, i32::from(pos), grab);
                    }
                }
                Event::ButtonRelease(b) if b.detail == 1 => dragging = None,
                Event::KeyRelease(k) if keys.group0_keysym(k.detail) == 0x20 => space_released_at = Some(k.time),
                // Focus moves; on a bare server (`PointerRoot`) it follows the pointer.
                Event::FocusIn(_) | Event::FocusOut(_) | Event::EnterNotify(_) | Event::LeaveNotify(_) => {
                    focused = has_focus(&conn, win.root, win.window);
                    arm(&st, focused);
                }
                // On a keyboard tab every key is a measurement, never a shortcut (Ctrl+Q / W still
                // close the window).
                Event::KeyPress(k) if st.tab.measures_keys() => {
                    let ctrl = u16::from(k.state) & 4 != 0;
                    if ctrl && matches!(keys.group0_keysym(k.detail), 0x71 | 0x77) {
                        quit = true;
                    }
                }
                Event::KeyPress(k) => {
                    let ctrl = u16::from(k.state) & 4 != 0;
                    match keys.group0_keysym(k.detail) {
                        // 1–5: the tabs of this layout in their order.
                        sym @ 0x31..=0x35 if !ctrl => {
                            if let Some((t, _, _)) = st.layout.tabs().get((sym - 0x31) as usize) {
                                actions.push(Action::Tab(*t));
                            }
                        }
                        // Page Up / Down, Home / End, Up / Down.
                        0xff55 => repaint |= st.scroll.scroll_by(0, -st.scroll.page_h()),
                        0xff56 => repaint |= st.scroll.scroll_by(0, st.scroll.page_h()),
                        0xff50 => repaint |= st.scroll.scroll_by(0, i32::MIN / 2),
                        0xff57 => repaint |= st.scroll.scroll_by(0, i32::MAX / 2),
                        0xff52 => repaint |= st.scroll.scroll_by(0, -((WHEEL_STEP * scale).round() as i32)),
                        0xff54 => repaint |= st.scroll.scroll_by(0, (WHEEL_STEP * scale).round() as i32),
                        0x71 | 0x77 if ctrl => quit = true,
                        // Space: freeze / resume (cancels a run); Esc: cancel a run.
                        0x20 if !ctrl && space_released_at != Some(k.time) => actions.push(Action::BenchToggle),
                        0xff1b => actions.push(Action::BenchCancel),
                        _ => {}
                    }
                }
                // Acceleration toggled, a pointer plugged or unplugged.
                Event::XinputProperty(_) | Event::XinputHierarchy(_) => {
                    accel_now(&mut st);
                    repaint = true;
                }
                Event::SelectionRequest(r) => {
                    if let Some(c) = clip.as_ref() {
                        c.handle_selection_request(&conn, &r);
                    }
                }
                Event::SelectionClear(c) => {
                    if let Some(m) = clip.as_mut() {
                        m.handle_selection_clear(&c);
                    }
                }
                Event::ClientMessage(c) if c.window == win.window && c.data.as_data32()[0] == win.wm_delete_window => quit = true,
                Event::DestroyNotify(d) if d.window == win.window => quit = true,
                _ => {}
            }
        }
        if let Some(s) = server.as_mut() {
            let mut show_tab: Option<Option<Tab>> = None;
            let mut validate_now = false;
            let mut bench_actions: Vec<Action> = Vec::new();
            let snapshot = status_json(&st, &input);
            s.poll_once(|line, _pid| {
                if line == "STATUS" {
                    Some(snapshot.to_string())
                } else if line == "QUIT" {
                    quit = true;
                    Some("OK".into())
                } else if line == "VALIDATE" {
                    validate_now = true;
                    Some("OK".into())
                } else if let Some(c) = line.strip_prefix("BENCH\t") {
                    let a = match c {
                        "start" | "primary" => Action::BenchPrimary,
                        "live" => Action::BenchLive,
                        "toggle" => Action::BenchToggle,
                        "cancel" => Action::BenchCancel,
                        _ => return Some("ERR".into()),
                    };
                    bench_actions.push(a);
                    Some("OK".into())
                } else if let Some(t) = line.strip_prefix("SHOW\t") {
                    show_tab = Some(Tab::parse(t));
                    Some("OK".into())
                } else {
                    None
                }
            });
            actions.append(&mut bench_actions);
            if validate_now {
                actions.push(Action::Validate);
            }
            if let Some(t) = show_tab {
                if let Some(t) = t {
                    actions.push(Action::Tab(t));
                }
                window_geom::raise_and_activate(&conn, win.root, win.window);
            }
        }
        for a in actions {
            repaint = true;
            match a {
                Action::Tab(t) => {
                    if t != st.tab && !st.validating {
                        st.message = None;
                    }
                    st.tab = t;
                    arm(&st, focused);
                    // A compositor may have started or stopped since the last look.
                    st.display = Some(display_stack::detect(&conn, screen));
                    accel_now(&mut st);
                    if t == Tab::System {
                        sample_system(&mut st, &mut sampler, &display);
                    }
                    if matches!(t, Tab::Frames | Tab::Overview) {
                        fill_frames(&mut st, &conn, screen);
                    }
                }
                Action::Reset => {
                    // New numbers: the old permalink no longer describes them.
                    st.validated = None;
                    validated_summary = None;
                    if !st.validating {
                        st.message = None;
                    }
                    input.shared.control.reset.store(true, std::sync::atomic::Ordering::SeqCst);
                    input.shared.wake();
                }
                Action::Export => {
                    st.input = input.shared.lock().clone();
                    st.display = Some(display_stack::detect(&conn, screen));
                    // BUG-01: Populate system rows before exporting even if Tab 4 was never opened.
                    if st.system.rows.is_empty() || st.system.slack_ns == 0 {
                        sample_system(&mut st, &mut sampler, &display);
                    }
                    st.message = Some(match export_card(&st, validated_summary.as_ref().filter(|s| s.validated_id.is_some()), &mut text) {
                        Ok(p) => (format!("{} {}", strings::tr("Saved"), scrub(&p.to_string_lossy())), false),
                        Err(e) => (format!("{}: {}", strings::tr("Could not save"), nfua_probe_core::strings::error_summary(card_lang(), &e.to_string())), true),
                    });
                }
                Action::ExportJson => {
                    st.input = input.shared.lock().clone();
                    st.now_ns = mono_ns();
                    st.display = Some(display_stack::detect(&conn, screen));
                    if st.system.rows.is_empty() || st.system.slack_ns == 0 {
                        sample_system(&mut st, &mut sampler, &display);
                    }
                    st.message = Some(match export_json(&st) {
                        Ok(p) => (format!("{} {}", strings::tr("Saved"), scrub(&p.to_string_lossy())), false),
                        Err(e) => (format!("{}: {}", strings::tr("Could not save"), nfua_probe_core::strings::error_summary(card_lang(), &e.to_string())), true),
                    });
                }
                Action::Validate => {
                    if st.validating {
                        continue;
                    }
                    let Some(p) = pending.clone() else { continue };
                    st.input = input.shared.lock().clone();
                    st.now_ns = mono_ns();
                    if st.input.bench.running() {
                        let why = Benchmark::busy_message(card_lang()).to_string();
                        st.message = Some((why.clone(), true));
                        st.validation_error = Some(why);
                        st.validation_seq += 1;
                        continue;
                    }
                    // A live run that passes the gate is frozen first: what is submitted is
                    // exactly what stays on screen, whatever the hand does next.
                    if st.input.bench.live() {
                        let n = card::input_numbers(&st.input);
                        let ready = nfua_probe_core::validate::readiness(&n, st.replay_name.is_some(), &st.api_base);
                        if ready.is_ok() && input.shared.bench_sync(BenchCmd::Freeze, BENCH_SYNC) {
                            st.input = input.shared.lock().clone();
                            seen_bench = st.input.bench;
                        }
                    }
                    st.display = Some(display_stack::detect(&conn, screen));
                    if st.system.rows.is_empty() {
                        sample_system(&mut st, &mut sampler, &display);
                    }
                    let sum = card::summary(&card_state(&st), card_lang());
                    if let Err(n) = nfua_probe_core::validate::gate(&sum, &st.api_base) {
                        st.message = Some((n.message(card_lang()), true));
                        st.validation_error = Some(n.message(card_lang()));
                        st.validation_seq += 1;
                        continue;
                    }
                    st.validating = true;
                    st.message = Some((strings::tr("Validating…").to_string(), false));
                    validated_summary = Some(sum.clone());
                    let handle = handle.to_string();
                    let base = st.api_base.clone();
                    // The answer belongs to exactly these numbers.
                    let run_gen = st.input.bench.run_gen();
                    let spawned = std::thread::Builder::new()
                        .name("nfua-probe-validate".into())
                        .spawn(move || p.put(run_gen, online::validate(&sum, &handle, &base)));
                    if spawned.is_err() {
                        st.validating = false;
                        validated_summary = None;
                    }
                }
                Action::BenchPrimary | Action::BenchLive | Action::BenchToggle | Action::BenchCancel => {
                    let now_bench = input.shared.lock().bench;
                    let cmd = match a {
                        Action::BenchPrimary => now_bench.primary_cmd(),
                        Action::BenchLive => BenchCmd::Live,
                        Action::BenchToggle => BenchCmd::Toggle,
                        _ => BenchCmd::Cancel,
                    };
                    if cmd == BenchCmd::Cancel && !now_bench.running() {
                        continue;
                    }
                    if cmd == BenchCmd::Start || cmd == BenchCmd::Live || (cmd == BenchCmd::Toggle && now_bench.frozen()) {
                        // New numbers: the old permalink no longer describes them.
                        st.validated = None;
                        validated_summary = None;
                        st.message = None;
                    }
                    input.shared.bench_sync(cmd, BENCH_SYNC);
                    seen_bench = input.shared.lock().bench;
                }
                Action::ToggleLog => st.log_y = !st.log_y,
                Action::Pointer(id) => {
                    // Another mouse: new numbers, any run is cancelled, the old permalink is gone.
                    st.validated = None;
                    validated_summary = None;
                    *input.shared.control.choose.lock().unwrap_or_else(|e| e.into_inner()) = Some(id);
                    input.shared.wake();
                }
                Action::Monitor(i) => st.frames.monitor = i,
                Action::Sweep => {
                    st.frames.sweep = match st.frames.sweep {
                        Sweep::Tile => Sweep::Ghost,
                        Sweep::Ghost => Sweep::Tile,
                    }
                }
                Action::Latch => st.frames.latch = !st.frames.latch,
                Action::HideCursor => st.frames.hide_cursor = !st.frames.hide_cursor,
                Action::StepDown => st.frames.step = (st.frames.step - 1).max(1),
                Action::StepUp => st.frames.step = (st.frames.step + 1).min(256),
                Action::Shutter => st.frames.shutter = (st.frames.shutter + 1) % ui::SHUTTERS.len(),
                Action::Hud => st.frames.hud = !st.frames.hud,
                Action::SystemRefresh => {
                    sample_system(&mut st, &mut sampler, &display);
                    st.display = Some(display_stack::detect(&conn, screen));
                    accel_now(&mut st);
                }
                Action::SystemSample => {
                    if st.system.sampling_left > 0 {
                        st.system.sampling_left = 0;
                    } else {
                        // The first sample now, then one a second.
                        sample_system(&mut st, &mut sampler, &display);
                        st.system.sampling_left = ui::SYSTEM_SAMPLE_S;
                    }
                }
                Action::StartProof => {
                    let cfg = ProofConfig {
                        seconds: None,
                        sweep: st.frames.sweep,
                        step: Some(st.frames.step),
                        latch: st.frames.latch,
                        hide_cursor: st.frames.hide_cursor,
                        monitor: st.frames.monitor,
                        backend: BackendChoice::Auto,
                        hud: st.frames.hud,
                        scale: f64::from(scale),
                    };
                    match run_proof(&conn, screen, &cfg, Some(&input)) {
                        Ok(o) => st.frames.last = Some(o),
                        // The reason is the backend's own text: the sentence before it is ours.
                        Err(e) => st.message = Some((format!("{}: {}", strings::tr("The proof could not run"), nfua_probe_core::strings::error_summary(card_lang(), &e)), true)),
                    }
                }
            }
        }
        if repaint && mapped {
            paint(&mut st, &mut surf, &mut text);
            shm_surface::trim_heap();
        }
    }
    drop(input);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wheel_scrolls_the_configured_lines_once() {
        assert_eq!(wheel_from(None, false), WheelDistance::Lines(3));
        assert_eq!(wheel_from(Some(r#"{"lines": 7}"#), false), WheelDistance::Lines(7));
        assert_eq!(wheel_from(Some(r#"{"enabled": true, "lines": 99}"#), false), WheelDistance::Lines(20));
        assert_eq!(wheel_from(Some(r#"{"enabled": false, "lines": 7}"#), false), WheelDistance::Lines(3));
        assert_eq!(wheel_from(Some(r#"{"lines": 0}"#), false), WheelDistance::Lines(3));
        assert_eq!(wheel_from(Some("not json"), false), WheelDistance::Lines(3));
        // The helper already scales the clicks: never twice.
        assert_eq!(wheel_from(Some(r#"{"lines": 7}"#), true), WheelDistance::Lines(3));
        assert_eq!(wheel_from(Some(r#"{"lines": 5}"#), false).notch_px(2.0, 900), 160);
    }

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn arguments_are_checked() {
        assert!(check_args(&a(&["--tab", "frames"])).is_ok());
        assert!(check_args(&a(&["--proof-seconds", "3", "--no-latch", "--sweep", "ghost"])).is_ok());
        assert!(check_args(&a(&["--bogus"])).is_err());
        assert_eq!(opt(&a(&["--tab"]), "--tab"), Err("--tab needs a value".into()));
        let c = proof_config(&a(&["--proof-seconds", "2.5", "--sweep", "ghost", "--no-latch", "--backend", "present", "--monitor", "1"]), 1.5).unwrap();
        assert_eq!(c.seconds, Some(2.5));
        assert_eq!(c.sweep, Sweep::Ghost);
        assert!(!c.latch);
        assert_eq!(c.backend, BackendChoice::Present);
        assert_eq!(c.monitor, 1);
        assert!(proof_config(&a(&["--proof-seconds", "-1"]), 1.0).is_err());
        assert!(proof_config(&a(&["--backend", "vulkan"]), 1.0).is_err());
        assert_eq!(resolve_backend(BackendChoice::Glx), BackendKind::Glx);
    }

    #[test]
    fn the_os_name_comes_from_os_release() {
        assert_eq!(os_pretty_name("NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 26.04.1 LTS\"\n").as_deref(), Some("Ubuntu 26.04.1 LTS"));
        assert_eq!(os_pretty_name("NAME='NFUA OS'\nVERSION_ID=26.04\n").as_deref(), Some("NFUA OS 26.04"));
        assert_eq!(os_pretty_name("PRETTY_NAME=\"\"\nNAME=Arch\n").as_deref(), Some("Arch"));
        assert_eq!(os_pretty_name("ID=x\n"), None);
        assert!(check_args(&a(&["--screenshot", "x.png", "--card"])).is_ok());
    }

    #[test]
    fn scrub_hides_user_and_host() {
        let home = env::var("HOME").unwrap_or_default();
        if home.len() >= 2 {
            assert!(!scrub(&format!("{home}/x.evbin")).contains(&home));
        }
        let user = env::var("USER").unwrap_or_default();
        if user.len() >= 2 {
            assert!(!scrub(&format!("{user}-card.png")).contains(&user));
        }
        assert_eq!(scrub("Logitech G Pro"), "Logitech G Pro");
    }

    #[test]
    fn a_proof_card_carries_only_allowlisted_fields() {
        use input_thread::KernelState;
        let mut st = UiState::new(2.0);
        st.input.node = Some("/dev/input/event7".into());
        st.input.error = Some("cannot read /dev/input/event7: Permission denied".into());
        st.input.kernel_state = KernelState::Error("read /dev/input/event7 failed".into());
        st.input.kernel.packets = 412_816;
        st.input.overflow = 3;
        st.input.pointers = vec![xi2::XiPointer {
            id: 9,
            name: "Endgame Gear Endgame Gear XM2 8k".into(),
            node: Some("/dev/input/event7".into()),
            enabled: true,
        }];
        st.replay_name = Some("private-name.evbin".into());
        st.message = Some(("Saved somewhere".into(), false));
        st.system.kernel = "7.3.8-nfua2".into();
        st.system.sched = Some("mode=esports · games=1 · names=secret-game · game_pids=4242".into());
        st.system.os = "NFUA OS 26.04".into();
        st.display = Some(display_stack::DisplayStack::X11Direct);
        let card = card_state(&st);
        assert_eq!(card.system.sched.as_deref(), Some("nfua-sched · esports"), "no game names or PIDs");
        assert_eq!(card.system.os, "NFUA OS 26.04");
        assert_eq!(card.display, Some(display_stack::DisplayStack::X11Direct));
        assert!(card.card);
        assert_eq!(card.input.node, None);
        assert_eq!(card.input.error, None);
        assert_eq!(card.input.kernel_state, KernelState::Error(String::new()));
        assert!(card.input.pointers.iter().all(|p| p.node.is_none()));
        assert_eq!(card.input.pointers[0].name, "Endgame Gear XM2 8k");
        assert_eq!((card.input.kernel.packets, card.input.overflow), (412_816, 3), "the numbers stay");
        assert_eq!(card.replay_name.as_deref(), Some("•••"));
        let footer = card.message.as_ref().map(|m| m.0.clone()).unwrap_or_default();
        assert!(!footer.chars().any(|c| c.is_ascii_digit()), "no time stamp or kernel release in the footer: {footer}");
        let dump = format!("{:?} {:?} {:?}", card.input, card.message, card.replay_name);
        for leak in ["/dev/input", "event7", "Permission denied", "private-name", "Saved"] {
            assert!(!dump.contains(leak), "{leak} reached the card");
        }
        // BUG-05: Export JSON uses card_state and leaks zero device nodes or private fields.
        let j = export_json_value(&st).to_string();
        for leak in ["/dev/input", "event7", "Permission denied", "private-name", "secret-game", "4242"] {
            assert!(!j.contains(leak), "{leak} leaked into exported JSON");
        }
    }

    #[test]
    fn glx_auto_fallback_skips_escape_closed_and_aborted() {
        // B06: pressing Esc / closing / aborting Present must never auto-relaunch GLX.
        let crtc = nfua_common_rs::display_hz::CrtcRate { x: 0, y: 0, w: 1920, h: 1080, period_ns: 6_944_444 };
        let mut stats = vblank::VblankStats::new(crtc.period_ns);
        stats.frames = 30;
        let mk = |ended| ProofOutcome {
            backend: BackendKind::Present,
            stats: stats.clone(),
            randr_period_ns: Some(crtc.period_ns),
            measured_period_ns: None,
            crtc,
            ended,
            warnings: vec![],
            wall_ns: 500_000_000,
            display_stack: None,
        };
        assert!(should_fallback_to_glx(BackendChoice::Auto, &mk(proof::EndReason::Done)));
        assert!(!should_fallback_to_glx(BackendChoice::Auto, &mk(proof::EndReason::Escape)));
        assert!(!should_fallback_to_glx(BackendChoice::Auto, &mk(proof::EndReason::Closed)));
        assert!(!should_fallback_to_glx(BackendChoice::Auto, &mk(proof::EndReason::Aborted(proof::Abort::Resized))));
        assert!(!should_fallback_to_glx(BackendChoice::Present, &mk(proof::EndReason::Done)));
    }
}
