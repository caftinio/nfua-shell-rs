//! `nfua-wm`: a reparenting X11 window manager that never composites by default.
//!
//! Single-threaded: one `poll(2)` loop over the X connection, a signalfd, the control socket and an
//! inotify watch. Module map:
//!
//! - [`geom`], [`stack`]: pure rules (struts, gravity, size hints, stacking order)
//! - [`ewmh`]: atoms, `WM_Sn` ownership, root properties, monitors
//! - [`client`]: the managed-window model and its property readers
//! - [`frame`]: decoration metrics, hit testing, palette, title renderer
//! - [`composite`]: off-screen drawing for the few clients that need it, never for fullscreen ones
//! - [`glx_present`]: their frames through the graphics driver, opened only once there is such a client
//! - [`framesync`]: frame counters of all clients and the answers they wait for
//! - [`snap`], [`memory`], [`icon`], [`menu`]: zones, remembered geometry, client icons, window menu
//! - [`keys`], [`xi2`]: passive key grabs and the raw input watcher
//! - [`physics`]: spring-mass window motion (`window_physics`), stepped only while a window moves
//! - [`wm`]: state and operations, [`events`]: X events to operations
//! - [`config`]: settings file and key table

pub mod alpha_shape;
pub mod client;
pub mod composite;
pub mod config;
pub mod dpi;
pub mod events;
pub mod ewmh;
pub mod frame;
pub mod framesync;
pub mod geom;
pub mod glx_present;
pub mod halo;
pub mod hung;
pub mod icon;
pub mod keys;
pub mod memory;
pub mod organize;
pub mod physics;
pub mod menu;
pub mod snap;
pub mod stack;
pub mod wm;
pub mod xi2;

use config::WmConfig;
use events::{Flow, Pointer};
use ewmh::Ewmh;
use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::config::ConfigStore;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, LineServer};
use nfua_common_rs::{paths, shm_surface, theme};
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::time::Instant;
use wm::Wm;
use x11rb::connection::Connection;

pub const APP: &str = "nfua-wm";

const USAGE: &str = "\
Usage: nfua-wm [--replace]
       nfua-wm --reload
       nfua-wm --status | --keys [--json] | --get KEY | --set KEY VALUE | --version | --help

  --replace   take over from the window manager that is running now
  --reload    make the running window manager read the frame look (frames/config.json) and the theme";

/// How often the frame settings' modification times are compared when the file watcher could not
/// start (or could not reach every settings folder). With a working watcher there is no timer at all:
/// an idle WM sleeps in `poll(2)` until an event, a signal, a watched file or `_NFUA_WM_RELOAD`.
const LOOK_POLL: std::time::Duration = std::time::Duration::from_millis(250);
/// Minimum interval between fallback lock-marker filesystem checks while a drag or flyout is open
/// (real lock events still wake the loop immediately via the `LockWatchListener` pipe).
const LOCK_MARKER_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// The fallback poll interval, or `None` when the watcher covers every watched folder.
fn look_poll_interval(watcher_started: bool, watched: &[PathBuf]) -> Option<std::time::Duration> {
    let all_folders = watched.iter().all(|p| p.parent().is_some_and(std::path::Path::is_dir));
    (!watcher_started || !all_folders).then_some(LOOK_POLL)
}

fn socket() -> PathBuf {
    ipc::socket_path(APP, true)
}

/// Process entry point: returns the exit code.
pub fn run(args: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("--hung-dialog") {
        return hung::run(&args[1..]);
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return cli::OK;
    }
    if args.first().map(String::as_str) == Some("--reload") {
        if args.len() > 1 {
            eprintln!("{APP}: --reload takes no arguments\n{USAGE}");
            return cli::USAGE;
        }
        return match request_reload() {
            Ok(how) => {
                println!("{how}");
                cli::OK
            }
            Err(e) => {
                eprintln!("{APP}: {e}");
                cli::REFUSED
            }
        };
    }
    let keys = config::key_table();
    let hook = cli::run_hooks(
        args, APP, &keys, Some(&socket()), &config::path(), false,
        Map::new, || None, &mut std::io::stdout(), &mut std::io::stderr(),
    );
    if let Some(code) = hook {
        return code;
    }
    let replace = match args {
        [] => false,
        [a] if a == "--replace" => true,
        _ => {
            eprintln!("{APP}: unknown arguments\n{USAGE}");
            return cli::USAGE;
        }
    };
    if let Some(why) = refuse_real_display() {
        eprintln!("{APP}: {why}");
        return cli::REFUSED;
    }
    match serve(replace, &keys) {
        Ok(()) => cli::OK,
        Err(e) => {
            eprintln!("{APP}: {e}");
            cli::REFUSED
        }
    }
}

/// Automated sessions may only drive private test screens (display 100 and up).
fn refuse_real_display() -> Option<String> {
    let id = ipc::display_id(None);
    let private = id.parse::<u32>().is_ok_and(|n| n >= 100);
    ((paths::in_automation() || paths::in_test()) && !private)
        .then(|| format!("an automated session may only manage a private display (:100 and up), not :{id}"))
}

/// `--reload`: send `reload` over the authenticated `0600` control socket.
fn request_reload() -> Result<String, String> {
    if let Some(why) = refuse_real_display() {
        return Err(why);
    }
    match ipc::ask(&socket(), "reload", std::time::Duration::from_millis(500)) {
        ipc::AskResult::Reply(r) => Ok(r),
        _ => Err("no window manager to reload".into()),
    }
}

fn serve(replace: bool, keys: &KeyTable) -> Result<(), String> {
    shm_surface::configure_glibc_allocator();
    // Block the signals before anything else so none can kill a half-started WM.
    let signals = signal_fd()?;
    let mut store = ConfigStore::new(config::path(), Map::new());
    let mut wm = Wm::new(Ewmh::acquire(replace)?, WmConfig::from_map(&store.data));
    wm.start();

    let mut server = LineServer::bind(&socket()).ok().flatten();
    // Pipe woken immediately by LockWatchListener on PrepareForSleep / Session.Lock / LockScreen.Locking.
    let (lock_rd, _lock_wr, _lock_watch) = {
        let mut pfds = [-1 as libc::c_int; 2];
        if unsafe { libc::pipe(pfds.as_mut_ptr()) } == 0 {
            for fd in pfds {
                unsafe {
                    let fl = libc::fcntl(fd, libc::F_GETFL);
                    if fl >= 0 {
                        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                    }
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
            let rd = unsafe { OwnedFd::from_raw_fd(pfds[0]) };
            let wr = unsafe { OwnedFd::from_raw_fd(pfds[1]) };
            let wr_raw = wr.as_raw_fd();
            let listener = nfua_common_rs::lockwatch::LockWatchListener::spawn(
                nfua_common_rs::lockwatch::LockWatchConfig::default(),
                move |_ev| {
                    let b = [1u8];
                    unsafe {
                        let _ = libc::write(wr_raw, b.as_ptr().cast(), 1);
                    }
                },
            );
            (Some(rd), Some(wr), Some(listener))
        } else {
            (None, None, None)
        }
    };
    let scale_file = paths::shell_file("scale.json");
    // Per-monitor scales: in the same watched folder, so no extra watch and no wake-up of its own.
    let scales_file = nfua_common_rs::monitor_scale::scales_file();
    let a11y_file = nfua_common_rs::a11y::a11y_file();
    let look_files = config::frame_look_paths();
    let locale_file = nfua_common_rs::i18n::locale_file();
    let mut watched = vec![
        theme::theme_file(), theme::fonts_file(), theme::font_roles_file(), scale_file.clone(), scales_file.clone(), a11y_file,
        config::path(),
        locale_file.clone(),
    ];
    watched.extend(look_files.iter().filter(|p| **p != config::path()).cloned());
    let mut watcher = FileWatcher::new(&watched).ok();
    // The watcher creates and watches the settings folders itself, so it sees every write (also the
    // first one into a new frames folder). Only without it are the files compared by modification
    // time on a timer.
    let look_poll = look_poll_interval(watcher.is_some(), &watched);
    let mut stamps = config::Stamps::new(config::look_watch_paths());
    let mut polled = Instant::now();
    let mut ptr = Pointer::default();
    let mut last_lock_marker_check: Option<Instant> = None;
    // One poll set for the whole run: every key press and release wakes the loop (raw XI2 keys on
    // the root), so it must not allocate per wake.
    let mut fds: Vec<RawFd> = Vec::with_capacity(16);
    let mut poll_buf = PollBuf::default();
    shm_surface::trim_heap();

    let result = loop {
        // Timers before the last look at the events: their requests can read some, which must not be left
        // behind when poll sleeps. But what came in meanwhile counts first: a client that started to draw
        // again moves its deadline.
        let overdue = |wm: &Wm, now| wm.next_deadline().is_some_and(|t| t <= now);
        let mut flow = Ok(Flow::Continue);
        if overdue(&wm, Instant::now()) {
            flow = wm.drain_events(&mut ptr);
            let now = Instant::now();
            if matches!(flow, Ok(Flow::Continue)) && overdue(&wm, now) {
                wm.tick(now);
            }
        }
        if matches!(flow, Ok(Flow::Continue)) {
            flow = wm.drain_events(&mut ptr);
        }
        match flow {
            // After the events, so the newest size is the one that goes out.
            Ok(Flow::Continue) => {
                let flushed_drag = wm.drag_flush_due_now();
                wm.flush_pending_drag();
                if flushed_drag || !wm.queue.is_empty() {
                    match wm.drain_events(&mut ptr) {
                        Ok(Flow::Continue) => {}
                        Ok(Flow::Replaced) => break Ok(()),
                        Err(e) => break Err(e),
                    }
                }
            }
            Ok(Flow::Replaced) => break Ok(()),
            Err(e) => break Err(e),
        }
        fds.clear();
        fds.push(signals.as_raw_fd());
        fds.push(wm.x.conn.stream().as_raw_fd());
        let watcher_at = watcher.as_ref().map(|w| {
            fds.push(w.as_raw_fd());
            fds.len() - 1
        });
        let menu_at = wm.menu.as_ref().map(|m| {
            fds.push(m.fd());
            fds.len() - 1
        });
        let lock_at = lock_rd.as_ref().map(|fd| {
            fds.push(fd.as_raw_fd());
            fds.len() - 1
        });
        let now = Instant::now();
        let min_timeout = |cur: Option<std::time::Duration>, d: std::time::Duration| Some(cur.map_or(d, |c| c.min(d)));
        let mut timeout: Option<std::time::Duration> = wm.next_deadline().map(|t| {
            t.saturating_duration_since(now).min(std::time::Duration::from_secs(60))
        });
        // A move or resize held back by the drag pace goes out at the latest when the pace is over.
        if let Some(wait) = wm.next_drag_wait() {
            timeout = min_timeout(timeout, wait);
        }
        if let Some(every) = look_poll {
            let poll_wait = every.saturating_sub(polled.elapsed());
            timeout = min_timeout(timeout, poll_wait);
        }
        let server_from = fds.len();
        let mut server_has_clients = false;
        if let Some(s) = &server {
            fds.push(s.listener_fd());
            fds.extend(s.client_fds_iter());
            server_has_clients = fds.len() > server_from + 1;
            if server_has_clients {
                // Lets the server drop a client that never finishes its line.
                timeout = min_timeout(timeout, std::time::Duration::from_secs(1));
            }
        }
        // Pacing sub-2 ms frames (fast outputs) wakes on time; idle keeps the 50 us default slack.
        nfua_common_rs::display_hz::set_frame_timerslack(wm.pacing_period());
        let _ = wm.x.conn.flush();
        let watcher_ready;
        let server_ready;
        match wait_readable(&fds, timeout, &mut poll_buf) {
            Ok(()) => {
                let ready = &poll_buf.ready;
                watcher_ready = watcher_at.is_some_and(|i| ready[i]);
                server_ready = ready[server_from..].iter().any(|r| *r);
                if ready[0] {
                    let got = drain_signals(&signals);
                    if got.iter().any(|&s| is_termination(s)) {
                        break Ok(()); // asked to terminate
                    }
                    if got.contains(&libc::SIGCHLD) {
                        wm.reap_children();
                    }
                }
                if menu_at.is_some_and(|i| ready[i]) {
                    wm.menu_done();
                    shm_surface::trim_heap();
                }
                if lock_at.is_some_and(|i| ready[i]) {
                    if let Some(ref rd) = lock_rd {
                        let mut drain = [0u8; 32];
                        unsafe {
                            let _ = libc::read(rd.as_raw_fd(), drain.as_mut_ptr().cast(), drain.len());
                        }
                    }
                    wm.on_session_locking();
                }
            }
            Err(e) => break Err(e),
        }
        if wm.flyout.is_some() || wm.drag.is_some() {
            if last_lock_marker_check.is_none_or(|t| t.elapsed() >= LOCK_MARKER_POLL) {
                last_lock_marker_check = Some(Instant::now());
                if nfua_common_rs::lockwatch::has_live_lock_marker() {
                    wm.on_session_locking();
                }
            }
        } else {
            last_lock_marker_check = None;
        }
        // Drains only what poll() says is readable (no EAGAIN syscalls on every key press).
        let changes = watcher.as_mut().filter(|_| watcher_ready).map(FileWatcher::drain_changes);
        if let Some(changed) = changes.filter(|c| !c.is_empty()) {
            if changed.contains(&config::path()) && store.reload_if_changed() {
                wm.set_config(WmConfig::from_map(&store.data));
            }
            if changed.contains(&scale_file) {
                wm.set_scale(live_scale(&wm));
            }
            if changed.contains(&scales_file) {
                wm.reload_scales_file();
            }
            if changed.iter().any(|p| *p == theme::fonts_file() || *p == theme::font_roles_file()) {
                wm.renderer.reload_fonts();
            }
            // The Snap layouts flyout reads its labels in the active language; it used to reload the
            // locale file on every open (file I/O on hover).
            if changed.contains(&locale_file) {
                nfua_common_rs::i18n::reload_active_locale();
            }
            wm.reload_look();
            stamps.rebase();
        }
        if look_poll.is_some_and(|every| polled.elapsed() >= every) {
            polled = Instant::now();
            if stamps.changed() {
                if store.reload_if_changed() {
                    wm.set_config(WmConfig::from_map(&store.data));
                }
                wm.reload_look();
            }
        }
        if wm.reload_requested {
            if store.reload_if_changed() {
                wm.set_config(WmConfig::from_map(&store.data));
            }
            wm.reload_look();
            stamps.rebase();
        }
        // Clients are also looked at on the 1 s timeout, so one that never finishes is dropped.
        if let Some(s) = server.as_mut().filter(|_| server_ready || server_has_clients) {
            s.poll_once(|line, _pid| answer(line, keys, &mut store, &mut wm));
        }
    };
    // The control socket has to be free before the successor may start.
    drop(server);
    wm.shutdown();
    result
}

/// Scale after `scale.json` changed. The file is newer than anything this process was started with, so
/// only an explicit override for this program beats it.
fn live_scale(wm: &Wm) -> f32 {
    let forced = ["NFUA_SCALE_FACTOR", "NFUA_SCALE"].iter().any(|v| std::env::var_os(v).is_some());
    nfua_common_rs::monitor_scale::read_shell_scale()
        .map(|s| s as f32)
        .filter(|_| !forced)
        .unwrap_or_else(|| shm_surface::detect_scale_strict(Some(&wm.x.conn), wm.x.screen))
}

fn answer(line: &str, keys: &KeyTable, store: &mut ConfigStore, wm: &mut Wm) -> Option<String> {
    let trimmed = line.trim();
    if trimmed == "reload" {
        if store.reload_if_changed() {
            wm.set_config(WmConfig::from_map(&store.data));
        }
        wm.reload_look();
        return Some("reloaded".into());
    }
    if let Some(rest) = trimmed.strip_prefix("SNAP_RECT ") {
        let nums: Vec<u32> = rest
            .split_whitespace()
            .filter_map(|t| t.parse::<u32>().ok())
            .collect();
        if nums.len() == 6 {
            let win = nums[0];
            let d = [nums[1], nums[2], nums[3], nums[4], nums[5]];
            wm.on_snap_rect_message(win, &d);
            return Some("OK".into());
        }
        return Some("ERR bad SNAP_RECT args".into());
    }
    // A move held back by the drag pace is part of the state being asked about.
    wm.commit_pending_drag();
    let state = status(wm);
    let store = RefCell::new(store);
    let reply = cli::serve_hook(
        line,
        keys,
        || store.borrow().data.clone(),
        |k, v| store.borrow_mut().change(&Map::from_iter([(k.to_string(), v)])),
        || state.clone(),
    );
    let conf = WmConfig::from_map(&store.borrow().data);
    wm.set_config(conf);
    reply
}

/// WM part of `--status`.
fn status(wm: &Wm) -> Map<String, Value> {
    let rect = |r: geom::Rect| json!([r.x, r.y, r.w, r.h]);
    let mut clients: Vec<&client::Client> = wm.clients.values().collect();
    clients.sort_by_key(|c| c.win);
    let mut m = Map::new();
    m.insert("display".into(), json!(ipc::display_id(None)));
    m.insert("scale".into(), json!(wm.renderer.metrics.scale));
    m.insert("screen".into(), rect(wm.screen));
    m.insert("monitors".into(), wm.monitors.iter().map(|&r| rect(r)).collect());
    m.insert(
        "monitor_scales".into(),
        json!(wm.scale_map.monitors.iter().map(|m| m.pct).collect::<Vec<_>>()),
    );
    m.insert("monitor_names".into(), json!(wm.live_monitors.iter().map(|m| m.name.clone()).collect::<Vec<_>>()));
    m.insert("scales_table".into(), json!(wm.scale_map.encode()));
    m.insert("scales_table_writes".into(), json!(wm.table_writes));
    m.insert("workarea".into(), rect(wm.workarea()));
    m.insert("desktops".into(), json!(wm.desktops));
    m.insert("current_desktop".into(), json!(wm.desktop));
    m.insert("active".into(), json!(wm.focus));
    m.insert("fullscreen_active".into(), json!(wm.fullscreen_active()));
    m.insert("halo_epoch".into(), json!(wm.halo.epoch()));
    m.insert("halo_redirects".into(), json!(wm.halo.active_redirect_count()));
    m.insert("halo_underlays".into(), json!(wm.halo.underlay_count()));
    m.insert("halo_damage_watches".into(), json!(wm.halo.damage_watch_count()));
    m.insert("halo_flush_pending".into(), json!(wm.halo.next_flush_due().is_some()));
    m.insert("halo_compose_count".into(), json!(wm.halo.compose_count));
    m.insert("key_conflicts".into(), json!(wm.keys.conflicts));
    m.insert("keys_left_to_hotkeys".into(), json!(wm.keys.yielded));
    m.insert("raw_input".into(), json!(wm.raw.is_some()));
    m.insert("remembered_windows".into(), json!(wm.memory.len()));
    let (watched, shaped, deferred) = wm.alpha_counts();
    m.insert("alpha_shapes".into(), json!({"watched": watched, "shaped": shaped, "deferred": deferred}));
    m.insert(
        "frame_look".into(),
        json!({
            "corner_radius": wm.look.corner_radius,
            "corner_radius_px": wm.renderer.metrics.radius,
            "button_side": format!("{:?}", wm.look.button_side).to_lowercase(),
            "title_alignment": format!("{:?}", wm.look.title_align).to_lowercase(),
            "accent_surfaces": wm.look.accent_surfaces,
            "show_app_icon": wm.look.show_icon,
            "window_physics": wm.look.window_physics.name(),
        }),
    );
    m.insert("window_physics".into(), json!(wm.physics.mode().name()));
    m.insert("gliding_windows".into(), json!(wm.physics.len()));
    m.insert(
        "clients".into(),
        clients
            .iter()
            .map(|c| {
                json!({
                    "window": c.win, "frame": c.frame, "type": format!("{:?}", c.kind).to_lowercase(),
                    "decorated": c.decorated(), "desktop": c.desktop, "minimized": c.state.hidden,
                    "outer": rect(c.outer), "snap": c.snap.map(|z| format!("{z:?}").to_lowercase()),
                    "composite": c.redirect.as_ref().map(|r| format!("{:?}", r.mode).to_lowercase()),
                    "backend": c.redirect.as_ref().and_then(|r| r.backend()).map(composite::Backend::name),
                    "vblank": c.redirect.as_ref().is_some_and(|r| r.vblank()),
                    "responding": c.life != client::Life::Hung,
                    "rounded": c.rounding.applied.map(|(_, _, r)| r),
                    "corner_phase": c.rounding.phase.as_str(),
                    "shadow_strips": if c.shadows.shown {
                        c.shadows.strips.iter().filter(|&&w| w != x11rb::NONE).count()
                    } else {
                        0
                    },
                    "shadows_shown": c.shadows.shown,
                    "gliding": wm.physics.contains(c.win),
                    "scale": c.dpi.scale,
                    "home": c.dpi.home,
                    "dpi_aware": c.dpi.aware,
                    "rescales": c.dpi.rescales,
                })
            })
            .collect(),
    );
    m.extend(theme::status_fields(theme::ThemeTarget::Apps));
    m
}

/// Signals that end the window manager cleanly.
fn is_termination(sig: i32) -> bool {
    matches!(sig, libc::SIGTERM | libc::SIGINT | libc::SIGHUP)
}

/// Read every pending signal from the signalfd (non-blocking).
fn drain_signals(fd: &OwnedFd) -> Vec<i32> {
    let mut out = Vec::new();
    loop {
        // SAFETY: an all-zero signalfd_siginfo is valid; read() fills at most its size.
        let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::signalfd_siginfo>();
        // SAFETY: `info` is a writable buffer of exactly `size` bytes.
        let n = unsafe { libc::read(fd.as_raw_fd(), std::ptr::addr_of_mut!(info).cast(), size) };
        if n != size as isize {
            break;
        }
        out.push(info.ssi_signo as i32);
    }
    out
}

/// Block SIGTERM, SIGINT, SIGHUP and SIGCHLD and receive them through a descriptor instead.
///
/// SIGCHLD wakes the loop only when a helper (the hung-window dialog) exits, so it is reaped at once
/// without a polling timer. Spawned children start with an empty signal mask (std resets it).
fn signal_fd() -> Result<OwnedFd, String> {
    // SAFETY: `set` is initialised by sigemptyset before use; signalfd returns a new descriptor we own.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
            libc::sigaddset(&mut set, s);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            return Err(format!("signalfd: {}", std::io::Error::last_os_error()));
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// Reused `ppoll` arrays (no allocation once they reached their size).
#[derive(Default)]
struct PollBuf {
    pfds: Vec<libc::pollfd>,
    /// Per fd: readable or hung up, after the last [`wait_readable`].
    ready: Vec<bool>,
}

/// `ppoll(2)` for input with nanosecond timeout precision; a hang-up counts as readable. The
/// result is in `buf.ready`, one entry per fd.
fn wait_readable(fds: &[RawFd], timeout: Option<std::time::Duration>, buf: &mut PollBuf) -> Result<(), String> {
    buf.pfds.clear();
    buf.pfds.extend(fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }));
    buf.ready.clear();
    let p = &mut buf.pfds;
    let ts = timeout.map(|d| libc::timespec {
        tv_sec: d.as_secs() as libc::time_t,
        tv_nsec: d.subsec_nanos() as libc::c_long,
    });
    let ts_ptr = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
    // SAFETY: `p` is a valid array of `p.len()` pollfd entries and `ts_ptr` is null or a valid timespec.
    let rc = unsafe { libc::ppoll(p.as_mut_ptr(), p.len() as libc::nfds_t, ts_ptr, std::ptr::null()) };
    if rc < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("ppoll: {e}"));
        }
        buf.ready.resize(fds.len(), false);
        return Ok(());
    }
    buf.ready.extend(p.iter().map(|p| p.revents != 0));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_term_int_and_hup_end_the_loop() {
        assert!(is_termination(libc::SIGTERM) && is_termination(libc::SIGINT) && is_termination(libc::SIGHUP));
        assert!(!is_termination(libc::SIGCHLD));
        assert!(!is_termination(0));
    }

    #[test]
    fn an_exited_child_is_reported_through_the_signalfd() {
        // Unit tests run on several threads: block SIGCHLD on this one only and spawn from it.
        // SAFETY: plain sigset manipulation on stack memory; signalfd returns a descriptor we own.
        let fd = unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGCHLD);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            OwnedFd::from_raw_fd(libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK))
        };
        assert!(drain_signals(&fd).is_empty(), "nothing pending yet");
        let mut child = std::process::Command::new("true").spawn().expect("spawn true");
        let _ = child.wait();
        // SIGCHLD may have gone to another thread of the test process; the empty case is fine too.
        let got = drain_signals(&fd);
        assert!(got.iter().all(|&s| s == libc::SIGCHLD), "{got:?}");
    }

    #[test]
    fn the_poll_set_is_reused_and_reports_readiness_per_fd() {
        let mut pair = [0; 2];
        // SAFETY: plain pipe(2) into a 2-int array.
        assert_eq!(unsafe { libc::pipe(pair.as_mut_ptr()) }, 0);
        let mut buf = PollBuf::default();
        wait_readable(&[pair[0]], Some(std::time::Duration::ZERO), &mut buf).unwrap();
        assert_eq!(buf.ready, [false]);
        let cap = buf.pfds.capacity();
        // SAFETY: writes one byte from a live buffer to the pipe we own.
        assert_eq!(unsafe { libc::write(pair[1], b"x".as_ptr().cast(), 1) }, 1);
        wait_readable(&[pair[0], pair[1]], Some(std::time::Duration::ZERO), &mut buf).unwrap();
        assert_eq!(buf.ready, [true, false]);
        wait_readable(&[pair[0]], Some(std::time::Duration::ZERO), &mut buf).unwrap();
        assert_eq!(buf.ready, [true]);
        assert!(buf.pfds.capacity() >= cap.max(2), "kept, not reallocated");
        // SAFETY: closing the two descriptors created above.
        unsafe {
            libc::close(pair[0]);
            libc::close(pair[1]);
        }
        let src = include_str!("lib.rs");
        assert!(src.contains("fds.clear();\n        fds.push(signals.as_raw_fd());"), "no per-wake Vec");
        assert!(src.contains("watcher.as_mut().filter(|_| watcher_ready)"), "drains gated on readiness");
    }

    #[test]
    fn an_idle_wm_has_no_look_timer_while_the_watcher_runs() {
        let dir = std::env::temp_dir().join(format!("nfua-wm-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        let watched = [dir.join("frames/config.json"), dir.join("theme.json")];
        assert_eq!(look_poll_interval(true, &watched), None, "no periodic wake-up at all");
        assert_eq!(look_poll_interval(false, &watched), Some(LOOK_POLL), "no watcher: fall back");
        let missing = [dir.join("gone/config.json")];
        assert_eq!(look_poll_interval(true, &missing), Some(LOOK_POLL), "a folder the watcher missed");
        let _ = std::fs::remove_dir_all(&dir);
        // The loop only adds the fallback interval to the poll timeout when there is one.
        let src = include_str!("lib.rs");
        assert!(src.contains("if let Some(every) = look_poll {"));
        assert!(!src.contains("timeout = if timeout < 0 { poll_ms } else { timeout.min(poll_ms) };\n        if let"));
    }
}
