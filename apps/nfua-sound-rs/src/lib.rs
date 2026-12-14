//! `nfua-sound-rs`: Modern native Rust Audio Center for NFUA OS (PipeWire / PulseAudio).
//!
//! Features:
//! - Modern Audio Center layout with top segmented pill navigation (`Output`, `Input`,
//!   `Apps & Mixer`, `Profiles & Cards`, `Sounds`), inline device volume sliders + peak VU meters,
//!   1-click Default / Test / Listen / Profile switching, per-app stream mixer & routing, and a
//!   full multi-tab `Properties` sub-dialog (`General`, `Levels` + `Balance`, `Advanced`, `Listen`)
//!   at 100%-200%+ HiDPI (Dark + Light themes, crisp vector device icons).
//! - Real `pactl -f json`, `pactl subscribe`, passive `parec` live meters, and `paplay`
//!   with `NFUA_SOUND_PACTL` & sandbox isolation so tests NEVER mutate live audio.
//! - Zero-flicker 160 Hz uncomposited X11 (`BackPixmap::NONE`, `NorthWestGravity`,
//!   `graphics_exposures(0)`, atomic `ShmSurface::present()`, `show_context_menu_with_expose`).
//! - `WHEEL_BURST_MS = 45 ms` 1x wheel burst coalescing, HiDPI themed Xcursors, exact window
//!   geometry save/restore (`windows.json`, zero drift, zero flash), and `F1` Help/About modal.

pub mod bt_stereo;
mod icons;
pub mod micfx;
mod pa;
mod routing;
mod sounds;
mod theme;
mod ui;
mod x11_util;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::RawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_SPACE,
    XK_TAB, XK_UP,
};
use nfua_common_rs::text::{TextEngine, TextMode};
use nfua_common_rs::theme::{self as shell_theme, FontSmoothing, ThemeCache, UiStyle};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, KeyButMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icons::SoundIconCache;
use crate::pa::{Direction, Snapshot};
use crate::sounds::{SchemeModel, SoundSettings};
use crate::theme::{resolve_light, Palette};
use crate::ui::{
    effective_selected_device, render_main_dialog, render_props_dialog, shown_devices,
    slider_value_from_x, tr_action_err, tr_props_title, tr_sound, HitRect, MainHit, MainLayout,
    MainTab, MainViewState, PropsHit, PropsLayout, PropsState, PropsTab, MAIN_DEFAULT_H,
    MAIN_DEFAULT_W, MAIN_MIN_H, MAIN_MIN_W, PROPS_DEFAULT_H, PROPS_DEFAULT_W, PROPS_MIN_H,
    PROPS_MIN_W,
};
use crate::x11_util::{
    create_managed_window, is_window_iconic, load_saved_geom, query_outer_geom, raise_window,
    save_geom, set_window_title, window_root_origin, CursorKind, ThemedCursors, X11Atoms,
};

const APP: &str = "nfua-sound";
const TITLE: &str = "Sound — Audio Center";
const MAX_IPC_LINE_BYTES: u64 = 64 * 1024;
const MAX_IPC_ACCEPTS_PER_TICK: usize = 32;

fn bind_private_unix_listener(path: &Path) -> Option<UnixListener> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return None;
        }
        let _ = fs::remove_file(path);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            paths::create_dir_0700(parent).ok()?;
        }
    }
    let path_bytes = path.as_os_str().as_bytes();
    let max_sun =
        std::mem::size_of_val(&unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path) - 1;
    if path_bytes.is_empty() || path_bytes.len() > max_sun || path_bytes.contains(&0) {
        return None;
    }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return None;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::fchmod(owned.as_raw_fd(), 0o600) } != 0 {
        return None;
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (i, &b) in path_bytes.iter().enumerate() {
        addr.sun_path[i] = b as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1)
        as libc::socklen_t;
    if unsafe {
        libc::bind(
            owned.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            addr_len,
        )
    } != 0
    {
        return None;
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    if unsafe { libc::listen(owned.as_raw_fd(), 32) } != 0 {
        let _ = fs::remove_file(path);
        return None;
    }
    let listener = unsafe { UnixListener::from_raw_fd(owned.into_raw_fd()) };
    let _ = listener.set_nonblocking(true);
    Some(listener)
}

fn ipc_peer_uid_ok(stream: &UnixStream) -> bool {
    ipc::peer_cred(stream).is_ok_and(|c| c.uid == paths::effective_uid())
}
const WHEEL_BURST_MS: u128 = 45;
const XK_BACKSPACE: u32 = 0xff08;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_KP_ENTER: u32 = 0xff8d;
const GONE_MSG: &str = "This device is gone (unplugged or switched off elsewhere): nothing here can be changed until it is back.";

static STOP: AtomicBool = AtomicBool::new(false);
/// Write end of the main loop's wake pipe, so SIGTERM / SIGINT wake an idle `poll(-1)` at once.
static SIG_WAKE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    let fd = SIG_WAKE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        // write(2) is async-signal-safe; the pipe is non-blocking, so a full pipe just drops the byte.
        unsafe {
            libc::write(fd, [1u8].as_ptr().cast(), 1);
        }
    }
}

// ---------------------------------------------------------------------------
// Self-pipe wake helper (instantaneous poll wakeup at 0% idle CPU)
// ---------------------------------------------------------------------------

struct WakePipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl WakePipe {
    fn new() -> Result<Self, String> {
        let mut fds = [0 as RawFd; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err("pipe() failed".to_string());
        }
        for &fd in &fds {
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                let cflags = libc::fcntl(fd, libc::F_GETFD);
                libc::fcntl(fd, libc::F_SETFD, cflags | libc::FD_CLOEXEC);
            }
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn waker(&self) -> Waker {
        Waker { fd: self.write_fd }
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

/// Points the signal handler at the wake pipe for its lifetime; disarms it on drop.
struct SigWakeGuard;

impl SigWakeGuard {
    fn arm(fd: RawFd) -> Self {
        SIG_WAKE_FD.store(fd, Ordering::SeqCst);
        Self
    }
}

impl Drop for SigWakeGuard {
    fn drop(&mut self) {
        SIG_WAKE_FD.store(-1, Ordering::SeqCst);
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

#[derive(Clone, Copy)]
struct Waker {
    fd: RawFd,
}

impl Waker {
    fn wake(&self) {
        let b = 1u8;
        unsafe {
            let _ = libc::write(self.fd, (&b as *const u8).cast(), 1);
        }
    }
}

// ---------------------------------------------------------------------------
// Async worker queue + subscribe + passive parec meters
// ---------------------------------------------------------------------------

#[allow(clippy::large_enum_variant)]
enum BgEvent {
    ReadDone(Result<Snapshot, String>),
    ActionDone {
        props_key: Option<String>,
        what: String,
        res: Result<(), String>,
    },
    SubscribeEvent,
    SubscribeEnded,
    MeterLevel {
        key: String,
        level: f32,
    },
    /// The Browse file picker closed: the chosen file for event `eid` (None = cancelled).
    SoundPicked {
        eid: String,
        path: Option<String>,
    },
}

struct JobRequest {
    tag: Option<String>,
    task: Box<dyn FnOnce() -> BgEvent + Send>,
}

struct JobWorker {
    queue: Arc<Mutex<Vec<JobRequest>>>,
    busy: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    cond: Arc<std::sync::Condvar>,
    handle: Option<JoinHandle<()>>,
}

impl JobWorker {
    fn new(tx: Sender<BgEvent>, waker: Waker) -> Self {
        let queue: Arc<Mutex<Vec<JobRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let busy = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let cond = Arc::new(std::sync::Condvar::new());

        let q2 = Arc::clone(&queue);
        let b2 = Arc::clone(&busy);
        let s2 = Arc::clone(&stop);
        let c2 = Arc::clone(&cond);
        let handle = thread::Builder::new()
            .name("nfua-sound-job".to_string())
            .spawn(move || {
                loop {
                    let job = {
                        let mut guard = q2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        while guard.is_empty() && !s2.load(Ordering::SeqCst) {
                            guard = c2.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        if s2.load(Ordering::SeqCst) {
                            return;
                        }
                        b2.store(true, Ordering::SeqCst);
                        guard.remove(0)
                    };
                    let ev = (job.task)();
                    {
                        let guard = q2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        if guard.is_empty() {
                            b2.store(false, Ordering::SeqCst);
                        }
                    }
                    let _ = tx.send(ev);
                    waker.wake();
                }
            })
            .ok();

        Self {
            queue,
            busy,
            stop,
            cond,
            handle,
        }
    }

    fn add<F>(&self, tag: Option<String>, task: F)
    where
        F: FnOnce() -> BgEvent + Send + 'static,
    {
        let mut guard = self.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref t) = tag {
            guard.retain(|j| j.tag.as_deref() != Some(t.as_str()));
        }
        guard.push(JobRequest {
            tag,
            task: Box::new(task),
        });
        self.busy.store(true, Ordering::SeqCst);
        self.cond.notify_one();
    }

    fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.cond.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for JobWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ChildWatcher {
    stop: Arc<AtomicBool>,
    child_pid: Arc<Mutex<Option<u32>>>,
    handle: Option<JoinHandle<()>>,
}

impl ChildWatcher {
    fn kill_and_join(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(pid) = *self.child_pid.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ChildWatcher {
    fn drop(&mut self) {
        self.kill_and_join();
    }
}

fn spawn_subscribe(tx: Sender<BgEvent>, waker: Waker) -> Option<ChildWatcher> {
    let (exe, args) = pa::subscribe_cmd()?;
    let stop = Arc::new(AtomicBool::new(false));
    let child_pid = Arc::new(Mutex::new(None));
    let s2 = Arc::clone(&stop);
    let p2 = Arc::clone(&child_pid);

    let handle = thread::Builder::new()
        .name("nfua-sound-sub".to_string())
        .spawn(move || {
            let Ok(mut ch) = Command::new(&exe)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                let _ = tx.send(BgEvent::SubscribeEnded);
                waker.wake();
                return;
            };
            *p2.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ch.id());
            if let Some(out) = ch.stdout.take() {
                let reader = BufReader::new(out);
                for line in reader.lines() {
                    if s2.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(l) = line else {
                        break;
                    };
                    if pa::concerns(&l) {
                        let _ = tx.send(BgEvent::SubscribeEvent);
                        waker.wake();
                    }
                }
            }
            let _ = ch.kill();
            let _ = ch.wait();
            *p2.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            if !s2.load(Ordering::SeqCst) {
                let _ = tx.send(BgEvent::SubscribeEnded);
                waker.wake();
            }
        })
        .ok()?;

    Some(ChildWatcher {
        stop,
        child_pid,
        handle: Some(handle),
    })
}

struct MeterHandle {
    args: Vec<String>,
    watcher: ChildWatcher,
}

fn spawn_meter(key: String, exe: PathBuf, args: Vec<String>, tx: Sender<BgEvent>, waker: Waker) -> Option<MeterHandle> {
    let stop = Arc::new(AtomicBool::new(false));
    let child_pid = Arc::new(Mutex::new(None));
    let s2 = Arc::clone(&stop);
    let p2 = Arc::clone(&child_pid);
    let args_clone = args.clone();

    let handle = thread::Builder::new()
        .name("nfua-sound-meter".to_string())
        .spawn(move || {
            let Ok(mut ch) = Command::new(&exe)
                .args(&args_clone)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                return;
            };
            *p2.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ch.id());
            if let Some(mut out) = ch.stdout.take() {
                let mut buf = [0u8; 800];
                // A pipe read may end mid-sample: keep the odd byte for the next read so the
                // 16-bit samples never go out of step (that would show bogus peaks).
                let mut have = 0usize;
                let mut old = 0.0f32;
                loop {
                    if s2.load(Ordering::SeqCst) {
                        break;
                    }
                    match out.read(&mut buf[have..]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let total = have + n;
                            let even = total & !1;
                            let v_raw = pa::peak_s16le(&buf[..even]);
                            have = total - even;
                            if have == 1 {
                                buf[0] = buf[even];
                            }
                            let v = v_raw.max(old * 0.6);
                            if (v - old).abs() >= 0.02 || (v > 0.0) != (old > 0.0) {
                                old = v;
                                let _ = tx.send(BgEvent::MeterLevel {
                                    key: key.clone(),
                                    level: v,
                                });
                                waker.wake();
                            }
                        }
                    }
                }
            }
            let _ = ch.kill();
            let _ = ch.wait();
            *p2.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        })
        .ok()?;

    Some(MeterHandle {
        args,
        watcher: ChildWatcher {
            stop,
            child_pid,
            handle: Some(handle),
        },
    })
}

// ---------------------------------------------------------------------------
// Properties sub-window record
// ---------------------------------------------------------------------------

struct PropsWin {
    win: Window,
    gc: u32,
    surf: ShmSurface,
    cursors: ThemedCursors,
    scale: f32,
    win_scale: WindowScale,
    state: PropsState,
    layout: PropsLayout,
    vol_debounce: Option<Instant>,
    dirty_paint: bool,
    w: u32,
    h: u32,
}

// ---------------------------------------------------------------------------
// Launch options & CLI contract
// ---------------------------------------------------------------------------

fn build_keys() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "look: follow the shell's app mode, or pin dark / light",
        ),
    );
    keys.insert(
        "show_disabled",
        KeySpec::bool(true, "list disabled devices (Show Disabled Devices)"),
    );
    keys.insert(
        "show_disconnected",
        KeySpec::bool(
            true,
            "list devices whose jacks are unplugged (Show Disconnected Devices)",
        ),
    );
    keys.insert(
        "enable_event_sounds",
        KeySpec::bool(true, "play desktop event sounds (Enable event sounds)"),
    );
    keys.insert(
        "sound_scheme",
        KeySpec::text(sounds::DEFAULT_SCHEME, 128, false, "event sound scheme"),
    );
    keys
}

fn socket_path() -> PathBuf {
    if let Some(ov) = env::var_os("NFUA_SOUND_SERVER").filter(|v| !v.is_empty()) {
        return PathBuf::from(ov);
    }
    ipc::socket_path(APP, false)
}

fn ask_open_instance(line: &str, timeout: Duration) -> Option<String> {
    match ipc::ask(&socket_path(), line, timeout) {
        ipc::AskResult::Reply(s) => Some(s),
        _ => None,
    }
}

fn stopped_status_extra() -> Map<String, Value> {
    let mut extra = Map::new();
    let cfg = config::read(&sounds::cfg_path());
    let theme_set = cfg
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("follow");
    extra.insert("visible".to_string(), json!(false));
    let st = shell_theme::current_theme();
    let light = resolve_light(theme_set, &st);
    let style = shell_theme::effective_ui_style("sound");
    extra.insert("theme_setting".to_string(), json!(theme_set));
    extra.insert("theme".to_string(), json!(if light { "light" } else { "dark" }));
    extra.insert("ui_style".to_string(), json!(style.as_str()));
    extra.insert("has_light".to_string(), json!(true));
    extra.insert("accent".to_string(), json!(st.accent));
    match pa::read() {
        Ok(snap) => {
            for (k, v) in snap.counts_json() {
                extra.insert(k, v);
            }
            extra.insert("default_playback".to_string(), json!(snap.default_playback));
            extra.insert("default_recording".to_string(), json!(snap.default_recording));
            extra.insert("server".to_string(), json!(snap.server));
        }
        Err(e) => {
            extra.insert("error".to_string(), json!(e));
        }
    }
    extra
}

fn run_list(as_json: bool) -> i32 {
    let snap = match pa::read() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{APP}: {e}");
            return 1;
        }
    };
    if as_json {
        let map_dir = |dir: Direction| -> Vec<Value> {
            snap.devices(dir)
                .iter()
                .map(|d| {
                    json!({
                        "name": d.name,
                        "key": d.key(),
                        "direction": dir.as_str(),
                        "title": d.title(&snap.cards),
                        "controller": d.controller(&snap.cards),
                        "status": d.status(),
                        "default": d.default,
                        "disabled": d.disabled,
                        "unplugged": d.unplugged(),
                        "volume": d.volume(),
                        "mute": d.mute,
                        "port": d.active_port,
                        "card": d.card_name,
                        "profile": d.card_name.as_ref().and_then(|c| snap.cards.get(c)).map(|c| c.active_profile.clone()),
                    })
                })
                .collect()
        };
        println!(
            "{}",
            json!({
                "server": snap.server,
                "default_playback": snap.default_playback,
                "default_recording": snap.default_recording,
                "playback": map_dir(Direction::Playback),
                "recording": map_dir(Direction::Recording),
            })
        );
        return 0;
    }
    println!("{}", snap.server);
    for (label, dir) in [("Playback", Direction::Playback), ("Recording", Direction::Recording)] {
        println!("  {label}");
        for d in snap.devices(dir) {
            let id = if d.name.is_empty() { d.key() } else { d.name.clone() };
            println!(
                "    {:<24} {:<40} {:<15} {}",
                d.title(&snap.cards),
                d.controller(&snap.cards),
                d.status(),
                id
            );
        }
    }
    0
}

fn find_devmgr_bin() -> Option<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from)?;
    let cand = home.join(".local/bin/nfua-devmgr");
    if cand.is_file() {
        return Some(cand);
    }
    None
}

struct LaunchOpts {
    tab: Option<MainTab>,
    device: Option<String>,
    standalone: bool,
    theme_override: Option<String>,
    style_override: Option<UiStyle>,
    shot: Option<PathBuf>,
    props_tab: Option<PropsTab>,
    balance: bool,
    ready_file: Option<PathBuf>,
}

fn parse_launch_opts(args: &[String]) -> Result<LaunchOpts, (String, i32)> {
    let mut opts = LaunchOpts {
        tab: None,
        device: None,
        standalone: false,
        theme_override: None,
        style_override: None,
        shot: None,
        props_tab: None,
        balance: false,
        ready_file: env::var_os("NFUA_SOUND_READY_FILE").map(PathBuf::from),
    };
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--standalone" => opts.standalone = true,
            "--balance" => opts.balance = true,
            "--tab" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((
                        format!("{APP}: --tab needs one of playback, recording, mixer, profiles, sounds, communications"),
                        2,
                    ));
                };
                let Some(t) = MainTab::from_str_opt(val) else {
                    return Err((
                        format!("{APP}: --tab needs one of playback, recording, mixer, profiles, sounds, communications"),
                        2,
                    ));
                };
                opts.tab = Some(t);
                i += 1;
            }
            "--device" => {
                if i + 1 >= args.len() {
                    return Err((format!("{APP}: --device needs a device name"), 2));
                }
                // Consume remaining non-flag tokens (or next token) matching run.py
                let mut parts = Vec::new();
                i += 1;
                while i < args.len() && !args[i].starts_with("--") {
                    parts.push(args[i].as_str());
                    i += 1;
                }
                opts.device = Some(parts.join(" "));
                continue;
            }
            "--theme" => {
                if let Some(v) = args.get(i + 1) {
                    opts.theme_override = Some(v.to_ascii_lowercase());
                    i += 1;
                }
            }
            "--style" => {
                if let Some(v) = args.get(i + 1) {
                    let Some(st) = UiStyle::from_str_opt(v) else {
                        return Err((format!("{APP}: --style needs classic or modern"), 2));
                    };
                    opts.style_override = Some(st);
                    i += 1;
                }
            }
            "--shot" => {
                if let Some(v) = args.get(i + 1) {
                    opts.shot = Some(PathBuf::from(v));
                    i += 1;
                }
            }
            "--props-tab" => {
                if let Some(v) = args.get(i + 1) {
                    opts.props_tab = match v.to_ascii_lowercase().as_str() {
                        "general" => Some(PropsTab::General),
                        "levels" => Some(PropsTab::Levels),
                        "advanced" => Some(PropsTab::Advanced),
                        "listen" => Some(PropsTab::Listen),
                        _ => None,
                    };
                    i += 1;
                }
            }
            "--ready-file" => {
                if let Some(v) = args.get(i + 1) {
                    opts.ready_file = Some(PathBuf::from(v));
                    i += 1;
                }
            }
            _ => match a.to_ascii_lowercase().as_str() {
                "sound" => {}
                "playback" | "output" => opts.tab = Some(MainTab::Playback),
                "recording" | "input" => opts.tab = Some(MainTab::Recording),
                "mixer" | "apps" => opts.tab = Some(MainTab::Mixer),
                "profiles" | "cards" => opts.tab = Some(MainTab::Profiles),
                "sounds" => opts.tab = Some(MainTab::Sounds),
                "communications" => opts.tab = Some(MainTab::Communications),
                _ => {
                    return Err((format!("{APP}: unknown argument {a} (see --help)"), 2));
                }
            },
        }
        i += 1;
    }
    Ok(opts)
}

// ---------------------------------------------------------------------------
// Main GUI application
// ---------------------------------------------------------------------------

enum MainVolTarget {
    Device(String, i32),
    Stream(i64, i32),
}

struct AppRuntime {
    conn: RustConnection,
    screen_num: usize,
    root: Window,
    root_depth: u8,
    atoms: X11Atoms,
    scale: f32,
    main_win_scale: WindowScale,
    pkeys: PhysicalKeys,
    text: TextEngine,
    icons: SoundIconCache,
    ctx_icons: IconLoader,
    settings: SoundSettings,
    theme_override: Option<String>,
    style_override: Option<UiStyle>,
    pal: Palette,
    scheme_model: SchemeModel,
    snap: Option<Snapshot>,
    /// Streams whose remembered output was already applied.
    routed_streams: HashSet<i64>,
    reads: usize,
    reading: bool,
    want_read: bool,
    main_win: Window,
    main_gc: u32,
    main_surf: ShmSurface,
    main_cursors: ThemedCursors,
    main_state: MainViewState,
    main_layout: MainLayout,
    main_w: u32,
    main_h: u32,
    main_dirty: bool,
    props_wins: Vec<PropsWin>,
    waiting_devices: Vec<String>,
    worker: JobWorker,
    bg_rx: Receiver<BgEvent>,
    bg_tx: Sender<BgEvent>,
    waker: Waker,
    sub: Option<ChildWatcher>,
    meters: HashMap<String, MeterHandle>,
    players: Vec<Child>,
    debounce_at: Option<Instant>,
    retry_at: Option<Instant>,
    main_vol_debounce: Option<(Instant, MainVolTarget)>,
    debounce_ms: u64,
    retry_ms: u64,
    last_click_time: Instant,
    last_click_row: Option<(Direction, usize)>,
    last_ev_click_time: Instant,
    last_ev_click_row: Option<usize>,
    /// A Browse file picker is open (it runs off the UI thread; one at a time).
    picking_sound: bool,
    last_wheel_time: Instant,
    last_wheel_dir: i32,
    drag_dev_scroll: Option<(Direction, i32)>,
    drag_mixer_scroll: Option<i32>,
    drag_profiles_scroll: Option<i32>,
    drag_ev_scroll: Option<i32>,
    devmgr_bin: Option<PathBuf>,
    running: bool,
    painted_once: bool,
}

impl AppRuntime {
    fn refresh_palette(&mut self) {
        let st = shell_theme::current_theme();
        let setting = self
            .theme_override
            .as_deref()
            .unwrap_or(&self.settings.theme);
        let light = resolve_light(setting, &st);
        let style = self
            .style_override
            .unwrap_or_else(|| shell_theme::effective_ui_style("sound"));
        self.pal = Palette::for_mode_style(light, &st.accent, style);
        self.text.set_mode(match shell_theme::font_smoothing() {
            FontSmoothing::Off => TextMode::HardPixel,
            FontSmoothing::On => TextMode::Smooth,
        });
        for pw in &mut self.props_wins {
            pw.dirty_paint = true;
        }
        self.main_dirty = true;
    }

    fn refresh_locale(&mut self) {
        let title = tr_sound(TITLE);
        set_window_title(&self.conn, self.main_win, &self.atoms, &title);
        for pw in &mut self.props_wins {
            let ptitle = tr_props_title(&pw.state.title);
            set_window_title(&self.conn, pw.win, &self.atoms, &ptitle);
            if pw.state.gone {
                pw.state.message = tr_sound(GONE_MSG).into_owned();
            }
            pw.dirty_paint = true;
        }
        self.main_dirty = true;
    }

    fn open_configure_menu(&mut self, dir: Direction, anchor: HitRect) {
        let Some(sn) = self.snap.as_ref().cloned() else {
            return;
        };
        let Some((_, dev_ref)) = effective_selected_device(&self.main_state, &sn, dir, &self.settings) else {
            return;
        };
        let dev = dev_ref.clone();
        let dev_key = dev.key();
        self.main_state.set_selected_key(dir, Some(dev_key.clone()));

        let mut items = Vec::new();
        if !dev.disabled && !dev.unplugged() {
            if dir == Direction::Playback {
                items.push(MenuItem::action("test", tr_sound("Test Speaker / Output")));
            } else {
                let listening = sn.loopback(&dev.name).is_some();
                items.push(MenuItem::action(
                    "listen",
                    tr_sound(if listening { "Stop Listening" } else { "Listen to This Device" }),
                ));
            }
        }
        if !dev.disabled && dev.ports.len() > 1 {
            let port_items: Vec<MenuItem> = dev
                .ports
                .iter()
                .map(|p| {
                    let lbl = if p.availability == "not available" {
                        format!("{} ({})", p.description, tr_sound("unplugged"))
                    } else {
                        p.description.clone()
                    };
                    MenuItem::action(format!("port:{}", p.name), lbl).with_mark(
                        if p.name == dev.active_port {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        },
                    )
                })
                .collect();
            items.push(MenuItem::submenu(tr_sound("Connector / Port"), port_items));
        }
        if let Some(ref cn) = dev.card_name {
            if let Some(card) = sn.cards.get(cn) {
                let prof_items: Vec<MenuItem> = card
                    .profiles
                    .iter()
                    .map(|p| {
                        MenuItem::action(format!("prof:{}", p.name), p.description.clone())
                            .with_enabled(p.available)
                            .with_mark(if p.name == card.active_profile {
                                MenuMark::Radio
                            } else {
                                MenuMark::None
                            })
                    })
                    .collect();
                items.push(MenuItem::submenu(tr_sound("Card Profile"), prof_items));
                if self.devmgr_bin.is_some() && card.sysfs_path.is_some() {
                    items.push(MenuItem::action("devmgr", tr_sound("Open in Device Manager...")));
                }
            }
        }
        if !items.is_empty() {
            items.push(MenuItem::Separator);
        }
        items.push(MenuItem::action("profiles_tab", tr_sound("Open Profiles Tab...")));

        let Some(picked) = self.show_dropdown_at(self.main_win, anchor, items) else {
            return;
        };
        if picked == "test" {
            let sig = self.scheme_model.test_signal.clone();
            self.play_sound(sig.as_deref(), Some(&dev.name));
        } else if picked == "listen" {
            self.toggle_listen_by_key(&dev_key);
        } else if let Some(pname) = picked.strip_prefix("port:") {
            let pname = pname.to_string();
            let d2 = dev.clone();
            self.worker.add(None, move || BgEvent::ActionDone {
                props_key: None,
                what: "change connector".to_string(),
                res: pa::set_port(&d2, &pname),
            });
        } else if let Some(prof_name) = picked.strip_prefix("prof:") {
            if let Some(ref cn) = dev.card_name {
                if let Some(card) = sn.cards.get(cn).cloned() {
                    let pr = prof_name.to_string();
                    self.worker.add(None, move || BgEvent::ActionDone {
                        props_key: None,
                        what: "switch profile".to_string(),
                        res: pa::set_profile(&card, &pr),
                    });
                }
            }
        } else if picked == "devmgr" {
            if let (Some(exe), Some(cn)) = (self.devmgr_bin.as_ref(), dev.card_name.as_deref()) {
                if let Some(sysfs) = sn.cards.get(cn).and_then(|c| c.sysfs_path.as_ref()) {
                    launch_devmgr(exe, sysfs);
                }
            }
        } else if picked == "profiles_tab" {
            self.main_state.tab = MainTab::Profiles;
            self.sync_meters();
            self.main_dirty = true;
        }
    }

    fn request_read(&mut self) {
        if self.reading {
            self.want_read = true;
            return;
        }
        self.reading = true;
        self.worker.add(Some("read".to_string()), || BgEvent::ReadDone(pa::read()));
    }

    fn sync_meters(&mut self) {
        let mut want: HashMap<String, (PathBuf, Vec<String>)> = HashMap::new();
        let iconic = is_window_iconic(&self.conn, self.main_win, &self.atoms);
        if !iconic && self.running {
            if let (Some(sn), Some(dir)) = (self.snap.as_ref(), self.main_state.tab.direction()) {
                for d in shown_devices(sn, dir, &self.settings) {
                    if let Some((exe, args)) = pa::meter_cmd(d) {
                        want.insert(d.key(), (exe, args));
                    }
                }
            }
        }
        let existing: Vec<String> = self.meters.keys().cloned().collect();
        for k in existing {
            let keep = want
                .get(&k)
                .is_some_and(|(_, a)| self.meters.get(&k).is_some_and(|m| m.args == *a));
            if !keep {
                if let Some(mut mh) = self.meters.remove(&k) {
                    mh.watcher.kill_and_join();
                }
                self.main_state.levels.remove(&k);
            }
        }
        for (k, (exe, args)) in want {
            if self.meters.contains_key(&k) {
                continue;
            }
            if let Some(mh) = spawn_meter(k.clone(), exe, args, self.bg_tx.clone(), self.waker) {
                self.meters.insert(k, mh);
            }
        }
    }

    fn stop_all_children(&mut self) {
        self.debounce_at = None;
        self.retry_at = None;
        if let Some(mut s) = self.sub.take() {
            s.kill_and_join();
        }
        for (_, mut mh) in self.meters.drain() {
            mh.watcher.kill_and_join();
        }
        for ch in &mut self.players {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        self.players.clear();
    }

    fn reap_finished_players(&mut self) {
        self.players.retain_mut(|ch| ch.try_wait().ok().flatten().is_none());
    }

    fn play_sound(&mut self, path: Option<&str>, sink: Option<&str>) {
        let Some(p) = path.filter(|s| !s.is_empty()) else {
            return;
        };
        let Some((exe, args)) = pa::play_cmd(p, sink, None) else {
            self.main_state.message = "Cannot play: paplay is not installed.".to_string();
            self.main_dirty = true;
            return;
        };
        if let Ok(ch) = Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            self.players.push(ch);
        }
    }

    fn apply_setting(&mut self, key: &str, val: Value) -> Result<(), String> {
        let mut patch = Map::new();
        match key {
            "theme" => {
                let s = val
                    .as_str()
                    .ok_or_else(|| "theme must be follow, dark, or light".to_string())?;
                if !matches!(s, "follow" | "dark" | "light") {
                    return Err("theme must be follow, dark, or light".to_string());
                }
                self.settings.theme = s.to_string();
                self.theme_override = None;
                patch.insert("theme".to_string(), json!(s));
                sounds::save_setting_patch(&patch);
                self.refresh_palette();
                self.main_dirty = true;
                for pw in &mut self.props_wins {
                    pw.dirty_paint = true;
                }
            }
            "show_disabled" => {
                let b = val.as_bool().ok_or_else(|| "bool required".to_string())?;
                self.settings.show_disabled = b;
                patch.insert("show_disabled".to_string(), json!(b));
                sounds::save_setting_patch(&patch);
                self.sync_meters();
                self.main_dirty = true;
            }
            "show_disconnected" => {
                let b = val.as_bool().ok_or_else(|| "bool required".to_string())?;
                self.settings.show_disconnected = b;
                patch.insert("show_disconnected".to_string(), json!(b));
                sounds::save_setting_patch(&patch);
                self.sync_meters();
                self.main_dirty = true;
            }
            "enable_event_sounds" => {
                let b = val.as_bool().ok_or_else(|| "bool required".to_string())?;
                self.settings.enable_event_sounds = b;
                patch.insert("enable_event_sounds".to_string(), json!(b));
                sounds::save_setting_patch(&patch);
                sounds::sync_session(Some(b), None);
                self.reload_scheme();
                self.main_dirty = true;
            }
            "sound_scheme" => {
                let raw = val.as_str().ok_or_else(|| "string required".to_string())?;
                let parsed = sounds::parse_scheme(raw)?;
                if parsed != "none" && parsed != "custom" {
                    self.settings.sound_base = parsed.clone();
                    self.settings.sound_overrides.clear();
                    patch.insert("sound_base".to_string(), json!(parsed));
                    patch.insert("sound_overrides".to_string(), json!({}));
                }
                self.settings.sound_scheme = parsed.clone();
                patch.insert("sound_scheme".to_string(), json!(parsed));
                sounds::save_setting_patch(&patch);
                sounds::sync_session(None, Some(&self.settings.sound_scheme));
                self.reload_scheme();
                self.main_dirty = true;
            }
            _ => return Err(format!("unknown key {key}")),
        }
        Ok(())
    }

    fn set_event_override(&mut self, eid: &str, path: &str) {
        if self.settings.sound_scheme != "custom" {
            self.settings.sound_base = self.settings.sound_scheme.clone();
        }
        self.settings
            .sound_overrides
            .insert(eid.to_string(), path.to_string());
        self.settings.sound_scheme = "custom".to_string();
        let mut patch = Map::new();
        patch.insert("sound_base".to_string(), json!(self.settings.sound_base));
        patch.insert(
            "sound_overrides".to_string(),
            json!(self.settings.sound_overrides),
        );
        patch.insert("sound_scheme".to_string(), json!("custom"));
        sounds::save_setting_patch(&patch);
        self.reload_scheme();
        self.main_dirty = true;
    }

    /// Re-read the event list; the selected row follows its event, not its old position.
    fn reload_scheme(&mut self) {
        let was = self
            .main_state
            .selected_event
            .and_then(|i| self.scheme_model.events.get(i))
            .map(|e| e.id.clone());
        self.scheme_model = sounds::read_scheme(&self.settings);
        self.main_state.selected_event =
            was.and_then(|id| self.scheme_model.events.iter().position(|e| e.id == id));
    }

    fn render_main(&mut self) {
        self.main_surf
            .ensure_size(&self.conn, self.main_w, self.main_h);
        self.main_layout = render_main_dialog(
            &mut self.main_surf,
            &mut self.text,
            &mut self.icons,
            &self.main_state,
            self.snap.as_ref(),
            &self.settings,
            &self.scheme_model,
            self.devmgr_bin.is_some(),
            &self.pal,
            self.scale,
        );
        let _ = self
            .main_surf
            .present(&self.conn, self.main_win, self.main_gc, self.root_depth);
        let _ = self.conn.flush();
        self.main_dirty = false;
        self.painted_once = true;
    }

    fn render_props_at(&mut self, idx: usize) {
        if idx >= self.props_wins.len() {
            return;
        }
        let dev = self
            .snap
            .as_ref()
            .and_then(|sn| sn.device_by_key(&self.props_wins[idx].state.device_key));
        let dm_ok = self.devmgr_bin.is_some();
        let pw = &mut self.props_wins[idx];
        pw.surf.ensure_size(&self.conn, pw.w, pw.h);
        pw.layout = render_props_dialog(
            &mut pw.surf,
            &mut self.text,
            &mut self.icons,
            &pw.state,
            dev,
            self.snap.as_ref(),
            dm_ok,
            &self.pal,
            pw.scale,
        );
        let _ = pw.surf.present(&self.conn, pw.win, pw.gc, self.root_depth);
        let _ = self.conn.flush();
        pw.dirty_paint = false;
    }

    fn repaint_host_for_menu(&mut self, host_win: Window) {
        if host_win == self.main_win {
            self.render_main();
        } else if let Some(idx) = self.props_wins.iter().position(|p| p.win == host_win) {
            self.render_props_at(idx);
        }
    }

    fn open_props_by_key(&mut self, key: &str, init_tab: Option<PropsTab>, open_balance: bool) -> bool {
        if let Some(idx) = self.props_wins.iter().position(|p| p.state.device_key == key) {
            if let Some(t) = init_tab {
                self.props_wins[idx].state.tab = t;
            }
            if open_balance {
                self.props_wins[idx].state.balance_open = true;
            }
            self.props_wins[idx].dirty_paint = true;
            let w = self.props_wins[idx].win;
            raise_window(&self.conn, self.root, w, &self.atoms);
            return true;
        }
        let Some(sn) = self.snap.as_ref() else {
            return false;
        };
        let Some(dev) = sn.device_by_key(key) else {
            return false;
        };
        let mut ps = PropsState::from_device(dev, sn);
        if let Some(t) = init_tab {
            let vis = ps.visible_tabs(Some(dev));
            if vis.contains(&t) {
                ps.tab = t;
            }
        }
        if open_balance {
            ps.balance_open = true;
        }
        let title = tr_props_title(&ps.title);
        let fallback_def_w = ((PROPS_DEFAULT_W as f32) * self.scale).round() as u32;
        let fallback_def_h = ((PROPS_DEFAULT_H as f32) * self.scale).round() as u32;
        let fallback_min_w = ((PROPS_MIN_W as f32) * self.scale).round() as u32;
        let fallback_min_h = ((PROPS_MIN_H as f32) * self.scale).round() as u32;
        let saved_hint = load_saved_geom(
            &self.conn,
            self.screen_num,
            "properties",
            fallback_def_w,
            fallback_def_h,
            fallback_min_w,
            fallback_min_h,
        );
        let pscale = WindowScale::guess(
            &self.conn,
            self.screen_num,
            Some((
                saved_hint.x + saved_hint.w as i32 / 2,
                saved_hint.y + saved_hint.h as i32 / 2,
            )),
        );
        let def_w = ((PROPS_DEFAULT_W as f32) * pscale).round() as u32;
        let def_h = ((PROPS_DEFAULT_H as f32) * pscale).round() as u32;
        let min_w = ((PROPS_MIN_W as f32) * pscale).round() as u32;
        let min_h = ((PROPS_MIN_H as f32) * pscale).round() as u32;
        let geom = load_saved_geom(&self.conn, self.screen_num, "properties", def_w, def_h, min_w, min_h);
        let Ok((win, gc)) = create_managed_window(
            &self.conn,
            self.screen_num,
            &self.atoms,
            geom,
            min_w,
            min_h,
            &title,
            Some(self.main_win),
        ) else {
            return false;
        };
        let win_scale = WindowScale::attach(&self.conn, self.root, win, pscale);
        let mut surf = ShmSurface::new(&self.conn);
        surf.ensure_size(&self.conn, geom.w, geom.h);
        let dm_ok = self.devmgr_bin.is_some();
        let layout = render_props_dialog(
            &mut surf,
            &mut self.text,
            &mut self.icons,
            &ps,
            Some(dev),
            self.snap.as_ref(),
            dm_ok,
            &self.pal,
            pscale,
        );
        // Zero-flash: present initial pixels BEFORE map_window!
        let _ = surf.present(&self.conn, win, gc, self.root_depth);
        let _ = self.conn.map_window(win);
        let _ = surf.present(&self.conn, win, gc, self.root_depth);
        let _ = self.conn.flush();
        raise_window(&self.conn, self.root, win, &self.atoms);

        let cursors = ThemedCursors::load(&self.conn, self.screen_num, pscale);
        self.props_wins.push(PropsWin {
            win,
            gc,
            surf,
            cursors,
            scale: pscale,
            win_scale,
            state: ps,
            layout,
            vol_debounce: None,
            dirty_paint: false,
            w: geom.w,
            h: geom.h,
        });
        true
    }

    fn close_props_at(&mut self, idx: usize) {
        if idx >= self.props_wins.len() {
            return;
        }
        let mut pw = self.props_wins.remove(idx);
        if let Some(g) = query_outer_geom(&self.conn, pw.win, self.root, &self.atoms, pw.w, pw.h) {
            save_geom("properties", g);
        }
        pw.cursors.release(&self.conn);
        pw.surf.release(&self.conn);
        let _ = self.conn.free_gc(pw.gc);
        let _ = self.conn.destroy_window(pw.win);
        let _ = self.conn.flush();
        self.main_dirty = true;
    }

    fn open_device_by_name(&mut self, name: &str, init_tab: Option<PropsTab>, open_balance: bool) -> Result<(), String> {
        let Some(sn) = self.snap.as_ref() else {
            return Err("the devices are not read yet".to_string());
        };
        let Some(dev) = sn.find(name) else {
            return Err(format!("no sound device matches {name:?}"));
        };
        let key = dev.key();
        let dir = dev.direction;
        let is_dis = dev.disabled;
        let is_unp = dev.unplugged();
        if is_dis && !self.settings.show_disabled {
            let _ = self.apply_setting("show_disabled", json!(true));
        }
        if is_unp && !self.settings.show_disconnected {
            let _ = self.apply_setting("show_disconnected", json!(true));
        }
        self.main_state.tab = match dir {
            Direction::Playback => MainTab::Playback,
            Direction::Recording => MainTab::Recording,
        };
        self.main_state.set_selected_key(dir, Some(key.clone()));
        self.sync_meters();
        self.main_dirty = true;
        self.open_props_by_key(&key, init_tab, open_balance);
        Ok(())
    }

    fn update_props_from_snap(&mut self) {
        let Some(sn) = self.snap.as_ref() else {
            for pw in &mut self.props_wins {
                pw.state.gone = true;
                pw.state.dirty.clear();
                pw.state.dragging_master = false;
                pw.state.dragging_chan = None;
                pw.vol_debounce = None;
                pw.state.message = tr_sound(GONE_MSG).into_owned();
                pw.dirty_paint = true;
            }
            return;
        };
        for pw in &mut self.props_wins {
            let mut found = sn.device_by_key(&pw.state.device_key);
            if found.is_none() {
                if let Some(ref cn) = pw.state.card_name {
                    found = sn
                        .devices(pw.state.direction)
                        .iter()
                        .find(|d| d.card_name.as_deref() == Some(cn.as_str()));
                }
            }
            let Some(dev) = found else {
                pw.state.gone = true;
                pw.state.dirty.clear();
                pw.state.dragging_master = false;
                pw.state.dragging_chan = None;
                pw.vol_debounce = None;
                pw.state.message = tr_sound(GONE_MSG).into_owned();
                pw.dirty_paint = true;
                continue;
            };
            if pw.state.gone {
                pw.state.gone = false;
                if pw.state.message == GONE_MSG || pw.state.message == tr_sound(GONE_MSG).as_ref() {
                    pw.state.message.clear();
                }
            }
            pw.state.device_key = dev.key();
            pw.state.title = dev.title(&sn.cards);
            set_window_title(
                &self.conn,
                pw.win,
                &self.atoms,
                &tr_props_title(&pw.state.title),
            );
            if !pw.state.dirty.contains("port") {
                pw.state.selected_port = dev.active_port.clone();
            }
            if !pw.state.dirty.contains("profile") {
                if let Some(ref cn) = dev.card_name {
                    if let Some(c) = sn.cards.get(cn) {
                        pw.state.selected_profile = c.active_profile.clone();
                        pw.state.usage_enabled = c.has(dev.direction, Some(&c.active_profile));
                    }
                }
            }
            if !pw.state.dragging_master
                && pw.state.dragging_chan.is_none()
                && pw.vol_debounce.is_none()
            {
                let v = dev.volume();
                pw.state.slider_val = v.clamp(0, 100);
                if !pw.state.vol_focused {
                    pw.state.vol_text = v.to_string();
                }
                pw.state.real_levels = if dev.channels.is_empty() {
                    vec![v]
                } else {
                    dev.channels.iter().map(|(_, val)| *val).collect()
                };
            }
            pw.state.muted = dev.mute;
            if dev.direction == Direction::Recording && !pw.state.dirty.contains("listen") {
                let lb = sn.loopback(&dev.name);
                pw.state.listen_checked = lb.is_some();
                pw.state.through_sink = lb
                    .and_then(|m| pa::arg_value(&m.argument, "sink"))
                    .unwrap_or_default();
            }
            pw.dirty_paint = true;
        }
    }

    fn set_default_by_key(&mut self, dir: Direction, key: &str) {
        let Some(sn) = self.snap.as_ref() else {
            return;
        };
        let Some(dev) = sn.device_by_key(key).cloned() else {
            return;
        };
        if dev.disabled || dev.default || dev.unplugged() {
            return;
        }
        let old = sn.default_name(dir).to_string();
        self.worker.add(None, move || BgEvent::ActionDone {
            props_key: None,
            what: "set the default device".to_string(),
            res: pa::set_default(&dev, &old),
        });
    }

    fn set_default_selected(&mut self, dir: Direction) {
        if let Some(key) = self.main_state.selected_key(dir).map(ToString::to_string) {
            self.set_default_by_key(dir, &key);
        }
    }

    fn send_device_volume_by_key(&mut self, key: &str, master: i32) {
        let Some(dev) = self.snap.as_ref().and_then(|s| s.device_by_key(key)).cloned() else {
            return;
        };
        if dev.disabled {
            return;
        }
        let levels: Vec<i32> = if dev.channels.is_empty() {
            vec![master]
        } else {
            let top = dev.volume();
            if top <= 0 {
                vec![master; dev.channels.len()]
            } else {
                dev.channels
                    .iter()
                    .map(|(_, x)| ((*x as f64) * (master as f64) / (top as f64)).round() as i32)
                    .collect()
            }
        };
        let tag = format!("vol:{}", dev.name);
        self.worker.add(Some(tag), move || BgEvent::ActionDone {
            props_key: None,
            what: "change volume".to_string(),
            res: pa::set_volume(&dev, &levels).map(|_| ()),
        });
    }

    fn toggle_device_mute_by_key(&mut self, key: &str) {
        let Some(dev) = self.snap.as_ref().and_then(|s| s.device_by_key(key)).cloned() else {
            return;
        };
        if dev.disabled {
            return;
        }
        let new_mute = !dev.mute;
        self.worker.add(None, move || BgEvent::ActionDone {
            props_key: None,
            what: "toggle mute".to_string(),
            res: pa::set_mute(&dev, new_mute),
        });
    }

    fn toggle_listen_by_key(&mut self, key: &str) {
        let Some(sn) = self.snap.as_ref().cloned() else {
            return;
        };
        let Some(dev) = sn.device_by_key(key).cloned() else {
            return;
        };
        if dev.direction != Direction::Recording || dev.disabled || dev.unplugged() {
            return;
        }
        if sn.loopback(&dev.name).is_some() {
            self.worker.add(None, move || BgEvent::ActionDone {
                props_key: None,
                what: "stop listening".to_string(),
                res: pa::listen_off(&sn, &dev).map(|_| ()),
            });
        } else {
            self.worker.add(None, move || BgEvent::ActionDone {
                props_key: None,
                what: "listen to device".to_string(),
                res: pa::listen_on(&dev, None).map(|_| ()),
            });
        }
    }

    fn send_stream_volume(&mut self, idx: i64, val: i32) {
        let Some(si) = self.snap.as_ref().and_then(|s| s.sink_input_by_index(idx)).cloned() else {
            return;
        };
        let tag = format!("svol:{idx}");
        self.worker.add(Some(tag), move || BgEvent::ActionDone {
            props_key: None,
            what: "change app volume".to_string(),
            res: pa::set_sink_input_volume(&si, val).map(|_| ()),
        });
    }

    fn toggle_stream_mute(&mut self, idx: i64) {
        let Some(si) = self.snap.as_ref().and_then(|s| s.sink_input_by_index(idx)).cloned() else {
            return;
        };
        let next = !si.mute;
        self.worker.add(None, move || BgEvent::ActionDone {
            props_key: None,
            what: "toggle app mute".to_string(),
            res: pa::set_sink_input_mute(&si, next),
        });
    }

    /// Apply remembered outputs to streams seen for the first time (all of them at the start).
    fn route_new_streams(&mut self, sn: &Snapshot) {
        let live: HashSet<i64> = sn.sink_inputs.iter().map(|si| si.index).collect();
        for si in &sn.sink_inputs {
            let Some(sink) = sn.routes.get(&si.route_key) else {
                continue;
            };
            let there = si.sink_index.and_then(|i| sn.sink_by_index(i)).is_some_and(|d| d.name == *sink);
            if self.routed_streams.contains(&si.index) || there || sn.sink_title(sink).is_none() {
                continue;
            }
            let (routes, index) = (sn.routes.clone(), si.index);
            self.worker.add(None, move || {
                pa::reapply_routes(&routes, Some(index));
                BgEvent::SubscribeEvent
            });
        }
        self.routed_streams = live;
    }

    /// Output menu of an app: the default output (forgets the route), then every usable device.
    fn pick_app_output(&mut self, key: String, anchor: HitRect, current: Option<String>) {
        let Some(sn) = self.snap.as_ref() else {
            return;
        };
        let remembered = sn.routes.get(&key);
        let mark = |on: bool| if on { MenuMark::Check } else { MenuMark::None };
        let mut items = vec![
            MenuItem::action(routing::DEFAULT_SINK, tr_sound("Default output (do not remember)"))
                .with_mark(mark(remembered.is_none())),
            MenuItem::Separator,
        ];
        for d in sn.playback.iter().filter(|d| !d.disabled) {
            let lbl = format!("{} ({})", tr_sound(&d.title(&sn.cards)), d.controller(&sn.cards));
            let on = remembered.is_some() && current.as_deref() == Some(d.name.as_str());
            items.push(MenuItem::action(d.name.clone(), lbl).with_mark(mark(on)));
        }
        if let Some(gone) = remembered.filter(|r| sn.sink_title(r).is_none()) {
            let nc_lbl = tr_sound("Not connected");
            items.push(
                MenuItem::action(gone.clone(), format!("{gone} ({nc_lbl})"))
                    .with_mark(MenuMark::Check)
                    .with_enabled(false),
            );
        }
        if let Some(picked) = self.show_dropdown_at(self.main_win, anchor, items) {
            self.route_app(key, (picked != routing::DEFAULT_SINK).then_some(picked));
        }
    }

    fn idle_route(&self, i: usize) -> Option<(String, String)> {
        let sn = self.snap.as_ref()?;
        sn.idle_routes().get(i).map(|(k, s)| ((*k).clone(), (*s).clone()))
    }

    fn route_app(&mut self, key: String, sink: Option<String>) {
        self.worker.add(None, move || BgEvent::ActionDone {
            props_key: None,
            what: "change the output of the app".to_string(),
            res: pa::route_app(&key, sink.as_deref()),
        });
    }

    fn switch_card_profile(&mut self, card_idx: usize, prof_idx: usize) {
        let Some(sn) = self.snap.as_ref() else {
            return;
        };
        let Some(cname) = sn.card_order.get(card_idx) else {
            return;
        };
        let Some(card) = sn.cards.get(cname).cloned() else {
            return;
        };
        let Some(prof) = card.profiles.get(prof_idx).cloned() else {
            return;
        };
        if !prof.available || prof.name == card.active_profile {
            return;
        }
        for dir in [Direction::Playback, Direction::Recording] {
            if card.has(dir, None) && !card.has(dir, Some(&prof.name)) {
                pa::remember_before_disable(&card.name, dir, &card.active_profile);
            }
        }
        let target = prof.name;
        self.worker.add(None, move || BgEvent::ActionDone {
            props_key: None,
            what: "change card profile".to_string(),
            res: pa::set_profile(&card, &target),
        });
    }

    fn set_device_enabled(&mut self, key: &str, enable: bool) {
        let Some(sn) = self.snap.as_ref() else {
            return;
        };
        let Some(dev) = sn.device_by_key(key).cloned() else {
            return;
        };
        let Some(ref cname) = dev.card_name else {
            return;
        };
        let Some(card) = sn.cards.get(cname).cloned() else {
            return;
        };
        let target = if enable {
            let mem = pa::remembered_profile(&card.name, dev.direction);
            match pa::enable_profile(&card, dev.direction, mem.as_deref()) {
                Some(t) => t,
                None => {
                    let dt = dev.title(&sn.cards);
                    let dt_tr = tr_sound(&dt);
                    self.main_state.message = crate::ui::tr_tpl(
                        "Could not enable {0}: no available profile of {1} has it.",
                        "Не вдалося увімкнути {0}: немає доступного профілю в {1}.",
                    )
                    .replace("{0}", &dt_tr)
                    .replace("{1}", &card.description);
                    self.main_dirty = true;
                    return;
                }
            }
        } else {
            pa::remember_before_disable(&card.name, dev.direction, &card.active_profile);
            pa::disable_profile(&card, dev.direction)
        };
        let what = if enable {
            "enable the device"
        } else {
            "disable the device"
        }
        .to_string();
        self.worker.add(None, move || BgEvent::ActionDone {
            props_key: None,
            what,
            res: pa::set_profile(&card, &target),
        });
    }

    fn send_props_volume(&mut self, idx: usize, values: Vec<i32>) {
        if idx >= self.props_wins.len() {
            return;
        }
        let pkey = self.props_wins[idx].state.device_key.clone();
        if self.props_wins[idx].state.gone {
            return;
        }
        let Some(dev) = self.snap.as_ref().and_then(|s| s.device_by_key(&pkey)).cloned() else {
            return;
        };
        if dev.disabled {
            return;
        }
        let tag = format!("vol:{}", dev.name);
        self.worker.add(Some(tag), move || BgEvent::ActionDone {
            props_key: Some(pkey),
            what: "change volume".to_string(),
            res: pa::set_volume(&dev, &values).map(|_| ()),
        });
    }

    fn apply_props(&mut self, idx: usize) -> usize {
        if idx >= self.props_wins.len() {
            return 0;
        }
        if self.props_wins[idx].state.gone {
            self.props_wins[idx].state.dirty.clear();
            self.props_wins[idx].dirty_paint = true;
            return 0;
        }
        let pkey = self.props_wins[idx].state.device_key.clone();
        let dirty = self.props_wins[idx].state.dirty.clone();
        let sel_port = self.props_wins[idx].state.selected_port.clone();
        let sel_prof = self.props_wins[idx].state.selected_profile.clone();
        let listen_on_want = self.props_wins[idx].state.listen_checked;
        let through_sink = self.props_wins[idx].state.through_sink.clone();

        let Some(sn) = self.snap.as_ref().cloned() else {
            return 0;
        };
        let Some(dev) = sn.device_by_key(&pkey).cloned() else {
            return 0;
        };
        let card = dev.card_name.as_ref().and_then(|cn| sn.cards.get(cn)).cloned();

        let mut count = 0usize;
        if dirty.contains("port") && !dev.disabled && !sel_port.is_empty() && sel_port != dev.active_port {
            let d2 = dev.clone();
            let pk = pkey.clone();
            let pt = sel_port.clone();
            self.worker.add(None, move || BgEvent::ActionDone {
                props_key: Some(pk),
                what: "change connector".to_string(),
                res: pa::set_port(&d2, &pt),
            });
            count += 1;
        }
        if dirty.contains("profile") {
            if let Some(c) = card {
                if !sel_prof.is_empty() && sel_prof != c.active_profile {
                    if c.has(dev.direction, None) && !c.has(dev.direction, Some(&sel_prof)) {
                        pa::remember_before_disable(&c.name, dev.direction, &c.active_profile);
                    }
                    let pk = pkey.clone();
                    let pr = sel_prof.clone();
                    self.worker.add(None, move || BgEvent::ActionDone {
                        props_key: Some(pk),
                        what: "change profile".to_string(),
                        res: pa::set_profile(&c, &pr),
                    });
                    count += 1;
                }
            }
        }
        if dirty.contains("listen") && dev.direction == Direction::Recording && !dev.disabled {
            let cur_lb = sn.loopback(&dev.name).cloned();
            let cur_sink = cur_lb
                .as_ref()
                .and_then(|m| pa::arg_value(&m.argument, "sink"))
                .unwrap_or_default();
            if cur_lb.is_some() && (!listen_on_want || cur_sink != through_sink) {
                let sn2 = sn.clone();
                let d2 = dev.clone();
                let pk = pkey.clone();
                self.worker.add(None, move || BgEvent::ActionDone {
                    props_key: Some(pk),
                    what: "stop listening".to_string(),
                    res: pa::listen_off(&sn2, &d2).map(|_| ()),
                });
                count += 1;
            }
            if listen_on_want && (cur_lb.is_none() || cur_sink != through_sink) {
                let d2 = dev.clone();
                let pk = pkey.clone();
                let sk = if through_sink.is_empty() {
                    None
                } else {
                    Some(through_sink.clone())
                };
                self.worker.add(None, move || BgEvent::ActionDone {
                    props_key: Some(pk),
                    what: "listen to device".to_string(),
                    res: pa::listen_on(&d2, sk.as_deref()).map(|_| ()),
                });
                count += 1;
            }
        }
        self.props_wins[idx].state.dirty.clear();
        self.props_wins[idx].state.applied += count;
        self.props_wins[idx].dirty_paint = true;
        count
    }

    fn show_dropdown_at(
        &mut self,
        host_win: Window,
        anchor: HitRect,
        items: Vec<MenuItem>,
    ) -> Option<String> {
        let (ox, oy) = window_root_origin(&self.conn, host_win, self.root);
        let mx = ox + anchor.x;
        let my = oy + anchor.y + anchor.h;
        let light = self.pal.light;
        // Borrow split cleanly by re-rendering host inside expose callback
        let main_win = self.main_win;
        let main_gc = self.main_gc;
        let root_depth = self.root_depth;
        let scale = self.scale;
        let pal = self.pal;
        let conn = &self.conn;
        let screen_num = self.screen_num;
        let text = &mut self.text;
        let ctx_icons = &mut self.ctx_icons;
        let main_surf = &self.main_surf;
        let props_wins = &self.props_wins;

        let mut on_expose = || {
            if host_win == main_win {
                let _ = main_surf.present(conn, main_win, main_gc, root_depth);
            } else if let Some(pw) = props_wins.iter().find(|p| p.win == host_win) {
                let _ = pw.surf.present(conn, pw.win, pw.gc, root_depth);
            }
            let _ = conn.flush();
        };

        let res = show_context_menu_with_expose(
            conn,
            screen_num,
            text,
            ctx_icons,
            &items,
            mx,
            my,
            scale,
            None,
            Some(light),
            Some(&mut on_expose),
        );
        let _ = pal;
        self.repaint_host_for_menu(host_win);
        res
    }

    fn open_main_context_menu(&mut self, dir: Option<Direction>, row_idx: Option<usize>, rx: i32, ry: i32) {
        let mut dev_key: Option<String> = None;
        let mut dev_clone: Option<pa::Device> = None;
        if let (Some(d), Some(idx), Some(sn)) = (dir, row_idx, self.snap.as_ref()) {
            let shown = shown_devices(sn, d, &self.settings);
            if let Some(dev) = shown.get(idx) {
                let k = dev.key();
                self.main_state.set_selected_key(d, Some(k.clone()));
                dev_key = Some(k);
                dev_clone = Some((*dev).clone());
                self.render_main();
            }
        }

        let mut items = Vec::new();
        if let Some(ref dev) = dev_clone {
            if dir == Some(Direction::Playback) && !dev.disabled && !dev.unplugged() {
                items.push(MenuItem::action("test", tr_sound("Test")));
            }
            if dev.card_name.is_some() {
                if dev.disabled {
                    items.push(MenuItem::action("enable", tr_sound("Enable")));
                } else {
                    items.push(MenuItem::action("disable", tr_sound("Disable")));
                }
            }
            if !dev.disabled && !dev.unplugged() {
                items.push(
                    MenuItem::action("default", tr_sound("Set as Default Device"))
                        .with_enabled(!dev.default),
                );
            }
            items.push(MenuItem::Separator);
        }
        items.push(
            MenuItem::action("show_disabled", tr_sound("Show Disabled Devices")).with_mark(
                if self.settings.show_disabled {
                    MenuMark::Check
                } else {
                    MenuMark::None
                },
            ),
        );
        items.push(
            MenuItem::action("show_disconnected", tr_sound("Show Disconnected Devices")).with_mark(
                if self.settings.show_disconnected {
                    MenuMark::Check
                } else {
                    MenuMark::None
                },
            ),
        );
        let theme_sub = vec![
            MenuItem::action("theme:follow", tr_sound("Follow the shell")).with_mark(
                if self.settings.theme == "follow" {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                },
            ),
            MenuItem::action("theme:dark", tr_sound("Dark")).with_mark(if self.settings.theme == "dark" {
                MenuMark::Radio
            } else {
                MenuMark::None
            }),
            MenuItem::action("theme:light", tr_sound("Light")).with_mark(if self.settings.theme == "light" {
                MenuMark::Radio
            } else {
                MenuMark::None
            }),
        ];
        items.push(MenuItem::submenu(tr_sound("Theme"), theme_sub));
        if dev_clone.is_some() {
            items.push(MenuItem::Separator);
            items.push(MenuItem::action("properties", tr_sound("Properties")));
        }
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("about", tr_sound("About Sound...")).with_shortcut("F1"));

        let light = self.pal.light;
        let conn = &self.conn;
        let screen_num = self.screen_num;
        let text = &mut self.text;
        let ctx_icons = &mut self.ctx_icons;
        let main_surf = &self.main_surf;
        let main_win = self.main_win;
        let main_gc = self.main_gc;
        let root_depth = self.root_depth;
        let scale = self.scale;

        let mut on_expose = || {
            let _ = main_surf.present(conn, main_win, main_gc, root_depth);
            let _ = conn.flush();
        };
        let picked = show_context_menu_with_expose(
            conn,
            screen_num,
            text,
            ctx_icons,
            &items,
            rx,
            ry,
            scale,
            None,
            Some(light),
            Some(&mut on_expose),
        );
        self.main_dirty = true;
        let Some(act) = picked else {
            return;
        };
        match act.as_str() {
            "test" => {
                if let Some(dev) = dev_clone {
                    let sig = self.scheme_model.test_signal.clone();
                    self.play_sound(sig.as_deref(), Some(&dev.name));
                }
            }
            "enable" => {
                if let Some(k) = dev_key {
                    self.set_device_enabled(&k, true);
                }
            }
            "disable" => {
                if let Some(k) = dev_key {
                    self.set_device_enabled(&k, false);
                }
            }
            "default" => {
                if let Some(d) = dir {
                    self.set_default_selected(d);
                }
            }
            "show_disabled" => {
                let next = !self.settings.show_disabled;
                let _ = self.apply_setting("show_disabled", json!(next));
            }
            "show_disconnected" => {
                let next = !self.settings.show_disconnected;
                let _ = self.apply_setting("show_disconnected", json!(next));
            }
            "theme:follow" => {
                let _ = self.apply_setting("theme", json!("follow"));
            }
            "theme:dark" => {
                let _ = self.apply_setting("theme", json!("dark"));
            }
            "theme:light" => {
                let _ = self.apply_setting("theme", json!("light"));
            }
            "properties" => {
                if let Some(k) = dev_key {
                    self.open_props_by_key(&k, None, false);
                }
            }
            "about" => {
                self.main_state.show_about = true;
                self.main_dirty = true;
            }
            _ => {}
        }
    }

    fn status_json(&self) -> Map<String, Value> {
        let mut st = Map::new();
        st.insert("visible".to_string(), json!(true));
        st.insert("painted".to_string(), json!(self.painted_once));
        st.insert("tab".to_string(), json!(self.main_state.tab.as_str()));
        st.insert("reads".to_string(), json!(self.reads));
        st.insert("error".to_string(), json!(self.main_state.error));
        st.insert("subscribed".to_string(), json!(self.sub.is_some()));
        let mut mkeys: Vec<String> = self.meters.keys().cloned().collect();
        mkeys.sort();
        st.insert("meters".to_string(), json!(mkeys));
        let mut pkeys: Vec<String> = self
            .props_wins
            .iter()
            .map(|p| p.state.device_key.clone())
            .collect();
        pkeys.sort();
        st.insert("props_open".to_string(), json!(pkeys));
        st.insert("busy".to_string(), json!(self.worker.is_busy()));
        st.insert("last_message".to_string(), json!(self.main_state.message));
        if let Some(ref sn) = self.snap {
            for (k, v) in sn.counts_json() {
                st.insert(k, v);
            }
            st.insert("default_playback".to_string(), json!(sn.default_playback));
            st.insert("default_recording".to_string(), json!(sn.default_recording));
            let pb_shown: Vec<String> = shown_devices(sn, Direction::Playback, &self.settings)
                .into_iter()
                .map(pa::Device::key)
                .collect();
            let rec_shown: Vec<String> = shown_devices(sn, Direction::Recording, &self.settings)
                .into_iter()
                .map(pa::Device::key)
                .collect();
            st.insert(
                "shown".to_string(),
                json!({"playback": pb_shown, "recording": rec_shown}),
            );
        }
        st.insert("theme_setting".to_string(), json!(self.settings.theme));
        st.insert(
            "theme".to_string(),
            json!(if self.pal.light { "light" } else { "dark" }),
        );
        st.insert("ui_style".to_string(), json!(self.pal.style.as_str()));
        st.insert("has_light".to_string(), json!(true));
        st
    }

    fn handle_ipc_line(&mut self, line: &str, keys: &KeyTable) -> String {
        let trimmed = line.trim();
        let mut settings_map = Map::new();
        settings_map.insert("theme".to_string(), json!(self.settings.theme));
        settings_map.insert("show_disabled".to_string(), json!(self.settings.show_disabled));
        settings_map.insert(
            "show_disconnected".to_string(),
            json!(self.settings.show_disconnected),
        );
        settings_map.insert(
            "enable_event_sounds".to_string(),
            json!(self.settings.enable_event_sounds),
        );
        settings_map.insert("sound_scheme".to_string(), json!(self.settings.sound_scheme));

        // Handle SET explicitly so we run apply_setting()
        if let Some(rest) = trimmed.strip_prefix("SET ") {
            if let Some((k, v)) = rest.split_once('=') {
                let k = k.trim();
                let v = v.trim();
                let parsed = match k {
                    "theme" => Value::String(v.to_string()),
                    "show_disabled" | "show_disconnected" | "enable_event_sounds" => {
                        match v.to_ascii_lowercase().as_str() {
                            "1" | "true" | "yes" | "on" => Value::Bool(true),
                            "0" | "false" | "no" | "off" => Value::Bool(false),
                            _ => return format!("ERR invalid bool for {k}"),
                        }
                    }
                    "sound_scheme" => Value::String(v.to_string()),
                    _ => return format!("ERR unknown key {k}"),
                };
                return match self.apply_setting(k, parsed) {
                    Ok(()) => "OK".to_string(),
                    Err(e) => format!("ERR {e}"),
                };
            }
        }

        let status_snapshot = self.status_json();
        if let Some(reply) = cli::serve_hook(
            trimmed,
            keys,
            || settings_map.clone(),
            |k, v| self.apply_setting(k, v),
            || status_snapshot.clone(),
        ) {
            return reply;
        }
        if trimmed == "PING" {
            return "OK".to_string();
        }
        if trimmed == "SHOW" {
            raise_window(&self.conn, self.root, self.main_win, &self.atoms);
            return "OK".to_string();
        }
        if let Some(t) = trimmed.strip_prefix("TAB\t") {
            if let Some(tab) = MainTab::from_str_opt(t) {
                self.main_state.tab = tab;
                self.sync_meters();
                self.main_dirty = true;
                raise_window(&self.conn, self.root, self.main_win, &self.atoms);
                return "OK".to_string();
            }
            return format!("ERR no tab {t:?}");
        }
        if let Some(name) = trimmed.strip_prefix("DEVICE\t") {
            raise_window(&self.conn, self.root, self.main_win, &self.atoms);
            if self.snap.is_none() {
                self.waiting_devices.push(name.to_string());
                return "OK".to_string();
            }
            return match self.open_device_by_name(name, None, false) {
                Ok(()) => "OK".to_string(),
                Err(e) => format!("ERR {e}"),
            };
        }
        if trimmed == "QUIT" {
            self.running = false;
            return "OK".to_string();
        }
        "ERR unknown command".to_string()
    }

    fn handle_bg_events(&mut self) {
        while let Ok(ev) = self.bg_rx.try_recv() {
            match ev {
                BgEvent::ReadDone(res) => {
                    self.reading = false;
                    self.reads += 1;
                    match res {
                        Ok(sn) => {
                            self.main_state.error = None;
                            self.route_new_streams(&sn);
                            self.snap = Some(sn);
                            if self.sub.is_none() && self.running {
                                self.sub = spawn_subscribe(self.bg_tx.clone(), self.waker);
                            }
                        }
                        Err(e) => {
                            self.main_state.error = Some(e);
                            self.snap = None;
                            if self.running {
                                self.retry_at =
                                    Some(Instant::now() + Duration::from_millis(self.retry_ms));
                            }
                        }
                    }
                    self.update_props_from_snap();
                    self.sync_meters();
                    self.main_dirty = true;
                    let waiting: Vec<String> = std::mem::take(&mut self.waiting_devices);
                    for name in waiting {
                        let _ = self.open_device_by_name(&name, None, false);
                    }
                    if self.want_read {
                        self.want_read = false;
                        self.request_read();
                    }
                }
                BgEvent::ActionDone {
                    props_key,
                    what,
                    res,
                } => {
                    if let Err(e) = res {
                        if let Some(pk) = props_key {
                            if let Some(pw) = self.props_wins.iter_mut().find(|p| p.state.device_key == pk) {
                                pw.state.message = tr_action_err("change it", &e);
                                pw.dirty_paint = true;
                            }
                        } else {
                            self.main_state.message = tr_action_err(&what, &e);
                            self.main_dirty = true;
                        }
                    } else if props_key.is_none() {
                        self.main_state.message.clear();
                        self.main_dirty = true;
                    }
                    self.request_read();
                }
                BgEvent::SubscribeEvent => {
                    self.debounce_at =
                        Some(Instant::now() + Duration::from_millis(self.debounce_ms));
                }
                BgEvent::SubscribeEnded => {
                    self.sub = None;
                    if self.running {
                        self.request_read();
                    }
                }
                BgEvent::SoundPicked { eid, path } => {
                    self.picking_sound = false;
                    if let Some(p) = path.filter(|p| Path::new(p).is_file()) {
                        self.set_event_override(&eid, &p);
                    }
                }
                BgEvent::MeterLevel { key, level } => {
                    self.main_state.levels.insert(key, level);
                    if self.main_state.tab.direction().is_some() {
                        self.main_dirty = true;
                    }
                }
            }
        }
    }

    fn handle_main_event(&mut self, ev: Event) {
        if let Some(ch) = self.main_win_scale.on_event(&self.conn, &ev) {
            let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
            self.scale = ch.new;
            self.icons.clear();
            self.ctx_icons.clear();
            self.main_cursors.release(&self.conn);
            self.main_cursors = ThemedCursors::load(&self.conn, self.screen_num, self.scale);
            let min_w = ((MAIN_MIN_W as f32) * self.scale).round() as u32;
            let min_h = ((MAIN_MIN_H as f32) * self.scale).round() as u32;
            let mut hints = [0u32; 18];
            hints[0] = 1 << 4; // PMinSize
            hints[5] = min_w;
            hints[6] = min_h;
            let _ = self.conn.change_property32(
                PropMode::REPLACE,
                self.main_win,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                &hints,
            );
            self.main_state.scroll_playback =
                ((self.main_state.scroll_playback as f32) * ratio).round().max(0.0) as i32;
            self.main_state.scroll_recording =
                ((self.main_state.scroll_recording as f32) * ratio).round().max(0.0) as i32;
            self.main_state.scroll_mixer =
                ((self.main_state.scroll_mixer as f32) * ratio).round().max(0.0) as i32;
            self.main_state.scroll_profiles =
                ((self.main_state.scroll_profiles as f32) * ratio).round().max(0.0) as i32;
            self.main_state.scroll_events =
                ((self.main_state.scroll_events as f32) * ratio).round().max(0.0) as i32;
            self.main_state.hover_hit = None;
            self.main_state.dragging_device_vol = None;
            self.main_state.dragging_stream_vol = None;
            self.drag_dev_scroll = None;
            self.drag_mixer_scroll = None;
            self.drag_profiles_scroll = None;
            self.drag_ev_scroll = None;
            self.main_dirty = true;
        }
        match ev {
            Event::Expose(e) if e.count == 0 => {
                self.main_dirty = true;
            }
            Event::ConfigureNotify(e) => {
                let nw = (e.width as u32).max(1);
                let nh = (e.height as u32).max(1);
                if nw != self.main_w || nh != self.main_h {
                    self.main_w = nw;
                    self.main_h = nh;
                    self.main_dirty = true;
                }
            }
            Event::PropertyNotify(e) => {
                if e.atom == self.atoms.wm_state {
                    self.sync_meters();
                }
            }
            Event::ClientMessage(cm) => {
                if cm.type_ == self.atoms.wm_protocols
                    && cm.data.as_data32()[0] == self.atoms.wm_delete_window
                {
                    self.running = false;
                }
            }
            Event::LeaveNotify(_) => {
                if self.main_state.hover_hit.is_some() {
                    self.main_state.hover_hit = None;
                    self.main_dirty = true;
                }
                self.main_cursors.apply(&self.conn, self.main_win, CursorKind::Default);
            }
            Event::MotionNotify(m) => {
                let (px, py) = (m.event_x as i32, m.event_y as i32);
                if let Some((ref key, prev_v)) = self.main_state.dragging_device_vol.clone() {
                    if let Some((_, r)) = self
                        .main_layout
                        .device_slider_rects
                        .iter()
                        .find(|(k, _)| k == key)
                        .cloned()
                    {
                        let nv = slider_value_from_x(r, px, self.scale);
                        if nv != prev_v {
                            self.main_state.dragging_device_vol = Some((key.clone(), nv));
                            self.main_vol_debounce = Some((
                                Instant::now() + Duration::from_millis(40),
                                MainVolTarget::Device(key.clone(), nv),
                            ));
                            self.main_dirty = true;
                        }
                    }
                    return;
                }
                if let Some((si_idx, prev_v)) = self.main_state.dragging_stream_vol {
                    if let Some((_, r)) = self
                        .main_layout
                        .stream_slider_rects
                        .iter()
                        .find(|(id, _)| *id == si_idx)
                        .copied()
                    {
                        let nv = slider_value_from_x(r, px, self.scale);
                        if nv != prev_v {
                            self.main_state.dragging_stream_vol = Some((si_idx, nv));
                            self.main_vol_debounce = Some((
                                Instant::now() + Duration::from_millis(40),
                                MainVolTarget::Stream(si_idx, nv),
                            ));
                            self.main_dirty = true;
                        }
                    }
                    return;
                }
                if let Some((dir, grab)) = self.drag_dev_scroll {
                    if let Some(sb) = self.main_layout.device_scroll_thumb {
                        *self.main_state.scroll_mut(dir) = sb.drag_scroll(py, grab);
                        self.main_dirty = true;
                    }
                    return;
                }
                if let Some(grab) = self.drag_mixer_scroll {
                    if let Some(sb) = self.main_layout.mixer_scroll_thumb {
                        self.main_state.scroll_mixer = sb.drag_scroll(py, grab);
                        self.main_dirty = true;
                    }
                    return;
                }
                if let Some(grab) = self.drag_profiles_scroll {
                    if let Some(sb) = self.main_layout.profiles_scroll_thumb {
                        self.main_state.scroll_profiles = sb.drag_scroll(py, grab);
                        self.main_dirty = true;
                    }
                    return;
                }
                if let Some(grab) = self.drag_ev_scroll {
                    if let Some(sb) = self.main_layout.events_scroll_thumb {
                        self.main_state.scroll_events = sb.drag_scroll(py, grab);
                        self.main_dirty = true;
                    }
                    return;
                }
                let hit = self.main_layout.hit_test(px, py);
                if hit != self.main_state.hover_hit {
                    self.main_state.hover_hit = hit;
                    self.main_dirty = true;
                }
                self.main_cursors.apply(&self.conn, self.main_win, CursorKind::Default);
            }
            Event::ButtonPress(bp) => {
                let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                // Wheel (buttons 4/5): burst-coalesce volume sliders only; never throttle list scrolling
                if bp.detail == 4 || bp.detail == 5 {
                    let dir = if bp.detail == 4 { -1 } else { 1 };
                    let hit = self.main_layout.hit_test(px, py);
                    if let Some(MainHit::DeviceSlider(d, idx)) = hit {
                        let now = Instant::now();
                        if now.duration_since(self.last_wheel_time).as_millis() < WHEEL_BURST_MS
                            && dir == self.last_wheel_dir
                        {
                            return;
                        }
                        self.last_wheel_time = now;
                        self.last_wheel_dir = dir;
                        let key_and_vol = self.snap.as_ref().and_then(|sn| {
                            shown_devices(sn, d, &self.settings)
                                .get(idx)
                                .map(|dev| (dev.key(), dev.volume()))
                        });
                        if let Some((k, cur)) = key_and_vol {
                            let nv = (cur - dir * 5).clamp(0, 100);
                            self.send_device_volume_by_key(&k, nv);
                        }
                        return;
                    }
                    if let Some(MainHit::StreamSlider(si_idx)) = hit {
                        let now = Instant::now();
                        if now.duration_since(self.last_wheel_time).as_millis() < WHEEL_BURST_MS
                            && dir == self.last_wheel_dir
                        {
                            return;
                        }
                        self.last_wheel_time = now;
                        self.last_wheel_dir = dir;
                        if let Some(cur) = self
                            .snap
                            .as_ref()
                            .and_then(|sn| sn.sink_input_by_index(si_idx))
                            .map(pa::SinkInput::volume)
                        {
                            let nv = (cur - dir * 5).clamp(0, 100);
                            self.send_stream_volume(si_idx, nv);
                        }
                        return;
                    }
                    let step = ((44.0 * self.scale).round() as i32).max(16);
                    if let Some(r) = self.main_layout.device_list_rect {
                        if r.contains(px, py) {
                            if let Some(d) = self.main_state.tab.direction() {
                                let max_s = self.main_layout.device_scroll_max;
                                let sc = self.main_state.scroll_mut(d);
                                *sc = (*sc + dir * step).clamp(0, max_s);
                                self.main_dirty = true;
                            }
                            return;
                        }
                    }
                    if let Some(r) = self.main_layout.mixer_list_rect {
                        if r.contains(px, py) {
                            let max_s = self.main_layout.mixer_scroll_max;
                            self.main_state.scroll_mixer =
                                (self.main_state.scroll_mixer + dir * step).clamp(0, max_s);
                            self.main_dirty = true;
                            return;
                        }
                    }
                    if let Some(r) = self.main_layout.profiles_list_rect {
                        if r.contains(px, py) {
                            let max_s = self.main_layout.profiles_scroll_max;
                            self.main_state.scroll_profiles =
                                (self.main_state.scroll_profiles + dir * step).clamp(0, max_s);
                            self.main_dirty = true;
                            return;
                        }
                    }
                    if let Some(r) = self.main_layout.events_list_rect {
                        if r.contains(px, py) {
                            let max_s = self.main_layout.events_scroll_max;
                            self.main_state.scroll_events =
                                (self.main_state.scroll_events + dir * step).clamp(0, max_s);
                            self.main_dirty = true;
                        }
                    }
                    return;
                }

                // Right-click context menu
                if bp.detail == 3 && !self.main_state.show_about {
                    let hit = self.main_layout.hit_test(px, py);
                    match hit {
                        Some(
                            MainHit::DeviceCard(d, idx)
                            | MainHit::DeviceSlider(d, idx)
                            | MainHit::DeviceMute(d, idx)
                            | MainHit::CardSetDefault(d, idx)
                            | MainHit::CardProperties(d, idx)
                            | MainHit::CardToggleEnable(d, idx),
                        ) => {
                            self.open_main_context_menu(Some(d), Some(idx), bp.root_x as i32, bp.root_y as i32);
                        }
                        Some(MainHit::CardTest(idx)) => {
                            self.open_main_context_menu(
                                Some(Direction::Playback),
                                Some(idx),
                                bp.root_x as i32,
                                bp.root_y as i32,
                            );
                        }
                        Some(MainHit::CardListenToggle(idx)) => {
                            self.open_main_context_menu(
                                Some(Direction::Recording),
                                Some(idx),
                                bp.root_x as i32,
                                bp.root_y as i32,
                            );
                        }
                        Some(MainHit::DeviceListBg(d)) => {
                            self.open_main_context_menu(Some(d), None, bp.root_x as i32, bp.root_y as i32);
                        }
                        Some(MainHit::Tab(_)) | Some(MainHit::TabBarBg) => {
                            self.open_main_context_menu(None, None, bp.root_x as i32, bp.root_y as i32);
                        }
                        _ => {}
                    }
                    return;
                }

                if bp.detail != 1 {
                    return;
                }
                let hit = self.main_layout.hit_test(px, py);
                self.main_state.pressed_hit = hit;
                self.main_dirty = true;
                match hit {
                    Some(MainHit::AboutOk) => {
                        self.main_state.show_about = false;
                    }
                    Some(MainHit::Tab(t)) => {
                        if self.main_state.tab != t {
                            self.main_state.tab = t;
                            self.sync_meters();
                        }
                    }
                    Some(MainHit::ToggleShowDisabled) => {
                        let next = !self.settings.show_disabled;
                        let _ = self.apply_setting("show_disabled", json!(next));
                    }
                    Some(MainHit::ToggleShowDisconnected) => {
                        let next = !self.settings.show_disconnected;
                        let _ = self.apply_setting("show_disconnected", json!(next));
                    }
                    Some(MainHit::ToggleBtStereoLock) => {
                        let next = !self.main_state.bt_stereo_lock;
                        match pa::bt_stereo_config_dir_for_write() {
                            Err(msg) => {
                                self.main_state.message = tr_sound(&msg).into_owned();
                            }
                            Ok(cfg_dir) => {
                                match bt_stereo::set_bt_stereo_lock_and_reload(&cfg_dir, next) {
                                    Ok(()) => {
                                        self.main_state.bt_stereo_lock = next;
                                        self.main_state.message = if next {
                                            tr_sound("Bluetooth High-Quality Stereo (A2DP) lock enabled.")
                                                .into_owned()
                                        } else {
                                            tr_sound("Bluetooth High-Quality Stereo (A2DP) lock disabled.")
                                                .into_owned()
                                        };
                                    }
                                    Err(e) => {
                                        self.main_state.message = crate::ui::tr_tpl(
                                            "Bluetooth stereo lock: {0}",
                                            "Фіксація стерео Bluetooth: {0}",
                                        )
                                        .replace("{0}", &e);
                                    }
                                }
                            }
                        }
                    }
                    Some(MainHit::DeviceCard(dir, idx)) => {
                        let key = self.snap.as_ref().and_then(|sn| {
                            shown_devices(sn, dir, &self.settings)
                                .get(idx)
                                .map(|d| d.key())
                        });
                        if let Some(k) = key {
                            self.main_state.set_selected_key(dir, Some(k.clone()));
                            let now = Instant::now();
                            let dbl = self.last_click_row == Some((dir, idx))
                                && now.duration_since(self.last_click_time).as_millis() < 420;
                            self.last_click_time = now;
                            self.last_click_row = Some((dir, idx));
                            if dbl {
                                self.open_props_by_key(&k, None, false);
                            }
                        }
                    }
                    Some(MainHit::DeviceSlider(dir, idx)) => {
                        let key = self.snap.as_ref().and_then(|sn| {
                            shown_devices(sn, dir, &self.settings)
                                .get(idx)
                                .map(|d| d.key())
                        });
                        if let Some(k) = key {
                            self.main_state.set_selected_key(dir, Some(k.clone()));
                            if let Some((_, r)) = self
                                .main_layout
                                .device_slider_rects
                                .iter()
                                .find(|(dk, _)| dk == &k)
                                .cloned()
                            {
                                let nv = slider_value_from_x(r, px, self.scale);
                                self.main_state.dragging_device_vol = Some((k.clone(), nv));
                                self.main_vol_debounce = Some((
                                    Instant::now() + Duration::from_millis(40),
                                    MainVolTarget::Device(k, nv),
                                ));
                            }
                        }
                    }
                    Some(MainHit::DeviceMute(dir, idx)) => {
                        let key = self.snap.as_ref().and_then(|sn| {
                            shown_devices(sn, dir, &self.settings)
                                .get(idx)
                                .map(|d| d.key())
                        });
                        if let Some(k) = key {
                            self.main_state.set_selected_key(dir, Some(k.clone()));
                            self.toggle_device_mute_by_key(&k);
                        }
                    }
                    Some(MainHit::CardSetDefault(dir, idx)) => {
                        let key = self.snap.as_ref().and_then(|sn| {
                            shown_devices(sn, dir, &self.settings)
                                .get(idx)
                                .map(|d| d.key())
                        });
                        if let Some(k) = key {
                            self.main_state.set_selected_key(dir, Some(k.clone()));
                            self.set_default_by_key(dir, &k);
                        }
                    }
                    Some(MainHit::CardProperties(dir, idx)) => {
                        let key = self.snap.as_ref().and_then(|sn| {
                            shown_devices(sn, dir, &self.settings)
                                .get(idx)
                                .map(|d| d.key())
                        });
                        if let Some(k) = key {
                            self.main_state.set_selected_key(dir, Some(k.clone()));
                            self.open_props_by_key(&k, None, false);
                        }
                    }
                    Some(MainHit::CardTest(idx)) => {
                        let dev_name = self.snap.as_ref().and_then(|sn| {
                            shown_devices(sn, Direction::Playback, &self.settings)
                                .get(idx)
                                .filter(|d| !d.disabled && !d.unplugged())
                                .map(|d| d.name.clone())
                        });
                        if let Some(name) = dev_name {
                            let sig = self.scheme_model.test_signal.clone();
                            self.play_sound(sig.as_deref(), Some(&name));
                        }
                    }
                    Some(MainHit::CardListenToggle(idx)) => {
                        let key = self.snap.as_ref().and_then(|sn| {
                            shown_devices(sn, Direction::Recording, &self.settings)
                                .get(idx)
                                .map(|d| d.key())
                        });
                        if let Some(k) = key {
                            self.toggle_listen_by_key(&k);
                        }
                    }
                    Some(MainHit::CardToggleEnable(dir, idx)) => {
                        let item = self.snap.as_ref().and_then(|sn| {
                            shown_devices(sn, dir, &self.settings)
                                .get(idx)
                                .map(|d| (d.key(), d.disabled))
                        });
                        if let Some((k, is_dis)) = item {
                            self.set_device_enabled(&k, is_dis);
                        }
                    }
                    Some(MainHit::DeviceScroll(dir)) => {
                        if let Some(sb) = self.main_layout.device_scroll_thumb {
                            if let Some((grab, jump)) = sb.on_press(px, py) {
                                self.drag_dev_scroll = Some((dir, grab));
                                if let Some(ns) = jump {
                                    *self.main_state.scroll_mut(dir) = ns;
                                }
                            }
                        }
                    }
                    Some(MainHit::MixerScroll) => {
                        if let Some(sb) = self.main_layout.mixer_scroll_thumb {
                            if let Some((grab, jump)) = sb.on_press(px, py) {
                                self.drag_mixer_scroll = Some(grab);
                                if let Some(ns) = jump {
                                    self.main_state.scroll_mixer = ns;
                                }
                            }
                        }
                    }
                    Some(MainHit::StreamSlider(si_idx)) => {
                        if let Some((_, r)) = self
                            .main_layout
                            .stream_slider_rects
                            .iter()
                            .find(|(id, _)| *id == si_idx)
                            .copied()
                        {
                            let nv = slider_value_from_x(r, px, self.scale);
                            self.main_state.dragging_stream_vol = Some((si_idx, nv));
                            self.main_vol_debounce = Some((
                                Instant::now() + Duration::from_millis(40),
                                MainVolTarget::Stream(si_idx, nv),
                            ));
                        }
                    }
                    Some(MainHit::StreamMute(si_idx)) => {
                        self.toggle_stream_mute(si_idx);
                    }
                    Some(MainHit::StreamOutputCombo(si_idx)) => {
                        let anchor = self
                            .main_layout
                            .stream_combo_rects
                            .iter()
                            .find(|(id, _)| *id == si_idx)
                            .map(|(_, r)| *r);
                        let si = self
                            .snap
                            .as_ref()
                            .and_then(|sn| sn.sink_input_by_index(si_idx))
                            .cloned();
                        if let (Some(anchor), Some(si)) = (anchor, si) {
                            let current = self
                                .snap
                                .as_ref()
                                .and_then(|sn| sn.sink_by_index(si.sink_index?))
                                .map(|d| d.name.clone());
                            self.pick_app_output(si.route_key, anchor, current);
                        }
                    }
                    Some(MainHit::IdleRouteCombo(i)) => {
                        if let Some((key, sink)) = self.idle_route(i) {
                            if let Some(&(_, anchor)) =
                                self.main_layout.idle_combo_rects.iter().find(|(id, _)| *id == i)
                            {
                                self.pick_app_output(key, anchor, Some(sink));
                            }
                        }
                    }
                    Some(MainHit::IdleRouteForget(i)) => {
                        if let Some((key, _)) = self.idle_route(i) {
                            self.route_app(key, None);
                        }
                    }
                    Some(MainHit::ProfilesScroll) => {
                        if let Some(sb) = self.main_layout.profiles_scroll_thumb {
                            if let Some((grab, jump)) = sb.on_press(px, py) {
                                self.drag_profiles_scroll = Some(grab);
                                if let Some(ns) = jump {
                                    self.main_state.scroll_profiles = ns;
                                }
                            }
                        }
                    }
                    Some(MainHit::CardProfilePill(ci, pi)) => {
                        self.switch_card_profile(ci, pi);
                    }
                    Some(MainHit::CardDevMgr(ci)) => {
                        if let (Some(exe), Some(sn)) = (self.devmgr_bin.as_ref(), self.snap.as_ref()) {
                            if let Some(sysfs) = sn
                                .card_order
                                .get(ci)
                                .and_then(|cn| sn.cards.get(cn))
                                .and_then(|c| c.sysfs_path.as_ref())
                            {
                                launch_devmgr(exe, sysfs);
                            }
                        }
                    }
                    Some(MainHit::EnableEventSounds) => {
                        let next = !self.settings.enable_event_sounds;
                        let _ = self.apply_setting("enable_event_sounds", json!(next));
                    }
                    Some(MainHit::SchemeCombo) => {
                        if let Some(anchor) = self.main_layout.scheme_combo_rect {
                            let schemes = sounds::available_schemes();
                            let items: Vec<MenuItem> = schemes
                                .iter()
                                .map(|(sid, title)| {
                                    MenuItem::action(sid.clone(), tr_sound(title)).with_mark(
                                        if sid == &self.scheme_model.scheme {
                                            MenuMark::Check
                                        } else {
                                            MenuMark::None
                                        },
                                    )
                                })
                                .collect();
                            if let Some(picked) = self.show_dropdown_at(self.main_win, anchor, items) {
                                let _ = self.apply_setting("sound_scheme", json!(picked));
                            }
                        }
                    }
                    Some(MainHit::EventRow(idx)) => {
                        self.main_state.selected_event = Some(idx);
                        let now = Instant::now();
                        let dbl = self.last_ev_click_row == Some(idx)
                            && now.duration_since(self.last_ev_click_time).as_millis() < 420;
                        self.last_ev_click_time = now;
                        self.last_ev_click_row = Some(idx);
                        if dbl {
                            if let Some(p) = self
                                .scheme_model
                                .events
                                .get(idx)
                                .and_then(|e| e.path.clone())
                            {
                                self.play_sound(Some(&p), None);
                            }
                        }
                    }
                    Some(MainHit::EventScroll) => {
                        if let Some(sb) = self.main_layout.events_scroll_thumb {
                            if let Some((grab, jump)) = sb.on_press(px, py) {
                                self.drag_ev_scroll = Some(grab);
                                if let Some(ns) = jump {
                                    self.main_state.scroll_events = ns;
                                }
                            }
                        }
                    }
                    Some(MainHit::TestEvent) => {
                        if let Some(idx) = self.main_state.selected_event {
                            if let Some(p) = self
                                .scheme_model
                                .events
                                .get(idx)
                                .and_then(|e| e.path.clone())
                            {
                                self.play_sound(Some(&p), None);
                            }
                        }
                    }
                    Some(MainHit::NoneEvent) => {
                        if let Some(idx) = self.main_state.selected_event {
                            if let Some(ev) = self.scheme_model.events.get(idx).cloned() {
                                if ev.path.is_some() {
                                    self.set_event_override(&ev.id, "");
                                }
                            }
                        }
                    }
                    Some(MainHit::BrowseEvent) => {
                        if let Some(idx) = self.main_state.selected_event {
                            if let Some(ev) = self.scheme_model.events.get(idx).cloned() {
                                if !self.picking_sound
                                    && pa::sandbox_dir().is_none()
                                    && env::var_os("NFUA_SOUND_PACTL").is_none()
                                {
                                    // Off the UI thread: the window keeps painting (and its
                                    // meters running) while the picker is open.
                                    self.picking_sound = true;
                                    let tx = self.bg_tx.clone();
                                    let waker = self.waker;
                                    let eid = ev.id.clone();
                                    let pick_title = tr_sound("Choose Sound File").into_owned();
                                    let pick_filter = tr_sound("Sound Files").into_owned();
                                    let spawned = thread::Builder::new()
                                        .name("nfua-sound-pick".to_string())
                                        .spawn(move || {
                                            let title_arg = format!("--title={pick_title}");
                                            let filter_arg =
                                                format!("--file-filter={pick_filter} | *.wav *.oga *.ogg *.flac");
                                            let path = Command::new("zenity")
                                                .args(["--file-selection", &title_arg, &filter_arg])
                                                .stdin(Stdio::null())
                                                .stderr(Stdio::null())
                                                .output()
                                                .ok()
                                                .filter(|o| o.status.success())
                                                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                                                .filter(|p| !p.is_empty());
                                            let _ = tx.send(BgEvent::SoundPicked { eid, path });
                                            waker.wake();
                                        });
                                    if spawned.is_err() {
                                        self.picking_sound = false;
                                    }
                                }
                            }
                        }
                    }
                    Some(MainHit::OpenCommunications) => {
                        self.main_state.tab = MainTab::Communications;
                        self.sync_meters();
                    }
                    Some(MainHit::BackToSounds) => {
                        self.main_state.tab = MainTab::Sounds;
                        self.sync_meters();
                    }
                    Some(MainHit::RefreshBtn) => {
                        self.request_read();
                    }
                    Some(MainHit::CloseBtn) => {
                        self.running = false;
                    }
                    Some(MainHit::FooterSetDefault) => {
                        if let Some(dir) = self.main_state.tab.direction() {
                            let target_key = self.snap.as_ref().and_then(|sn| {
                                effective_selected_device(&self.main_state, sn, dir, &self.settings)
                                    .map(|(_, d)| d.key())
                            });
                            if let Some(k) = target_key {
                                self.main_state.set_selected_key(dir, Some(k.clone()));
                                self.set_default_by_key(dir, &k);
                            }
                        }
                    }
                    Some(MainHit::FooterProperties) => {
                        if let Some(dir) = self.main_state.tab.direction() {
                            let target_key = self.snap.as_ref().and_then(|sn| {
                                effective_selected_device(&self.main_state, sn, dir, &self.settings)
                                    .map(|(_, d)| d.key())
                            });
                            if let Some(k) = target_key {
                                self.main_state.set_selected_key(dir, Some(k.clone()));
                                self.open_props_by_key(&k, None, false);
                            }
                        }
                    }
                    Some(MainHit::FooterConfigure) => {
                        if let (Some(dir), Some(anchor)) = (
                            self.main_state.tab.direction(),
                            self.main_layout.footer_configure_rect,
                        ) {
                            self.open_configure_menu(dir, anchor);
                        }
                    }
                    _ => {}
                }
            }
            Event::ButtonRelease(_) => {
                if let Some((k, v)) = self.main_state.dragging_device_vol.take() {
                    self.main_vol_debounce = None;
                    self.send_device_volume_by_key(&k, v);
                    self.main_dirty = true;
                }
                if let Some((si_idx, v)) = self.main_state.dragging_stream_vol.take() {
                    self.main_vol_debounce = None;
                    self.send_stream_volume(si_idx, v);
                    self.main_dirty = true;
                }
                let was_scroll_drag = self.drag_dev_scroll.take().is_some()
                    || self.drag_mixer_scroll.take().is_some()
                    || self.drag_profiles_scroll.take().is_some()
                    || self.drag_ev_scroll.take().is_some();
                if was_scroll_drag {
                    self.main_dirty = true;
                }
                if self.main_state.pressed_hit.is_some() {
                    self.main_state.pressed_hit = None;
                    self.main_dirty = true;
                }
            }
            Event::KeyPress(kp) => {
                let ks = self.pkeys.group0_keysym(kp.detail);
                let ctrl = kp.state.contains(KeyButMask::CONTROL);
                let shift = kp.state.contains(KeyButMask::SHIFT);
                if self.main_state.show_about {
                    if ks == XK_ESCAPE || ks == XK_RETURN || ks == XK_F1 {
                        self.main_state.show_about = false;
                        self.main_dirty = true;
                    }
                    return;
                }
                if ks == XK_ESCAPE {
                    self.running = false;
                } else if ks == XK_F1 {
                    self.main_state.show_about = true;
                    self.main_dirty = true;
                } else if ks == XK_F5 {
                    self.request_read();
                } else if ks == XK_TAB && ctrl {
                    let cur = MainTab::PRIMARY
                        .iter()
                        .position(|&t| t == self.main_state.tab)
                        .unwrap_or(0);
                    let next = if shift {
                        (cur + MainTab::PRIMARY.len() - 1) % MainTab::PRIMARY.len()
                    } else {
                        (cur + 1) % MainTab::PRIMARY.len()
                    };
                    self.main_state.tab = MainTab::PRIMARY[next];
                    self.sync_meters();
                    self.main_dirty = true;
                } else if !ctrl && (b'1' as u32..=b'5' as u32).contains(&ks) {
                    let idx = (ks - b'1' as u32) as usize;
                    self.main_state.tab = MainTab::PRIMARY[idx];
                    self.sync_meters();
                    self.main_dirty = true;
                } else if ks == XK_UP || ks == XK_DOWN {
                    let delta: isize = if ks == XK_UP { -1 } else { 1 };
                    if let Some(dir) = self.main_state.tab.direction() {
                        if let Some(sn) = self.snap.as_ref() {
                            let shown = shown_devices(sn, dir, &self.settings);
                            if !shown.is_empty() {
                                let cur = self
                                    .main_state
                                    .selected_key(dir)
                                    .and_then(|k| shown.iter().position(|d| d.key() == k));
                                let next = match cur {
                                    None => 0,
                                    Some(i) => (i as isize + delta)
                                        .clamp(0, shown.len() as isize - 1) as usize,
                                };
                                let nk = shown[next].key();
                                self.main_state.set_selected_key(dir, Some(nk));
                                self.main_dirty = true;
                            }
                        }
                    } else if self.main_state.tab == MainTab::Sounds && !self.scheme_model.events.is_empty() {
                        let len = self.scheme_model.events.len() as isize;
                        let next = match self.main_state.selected_event {
                            None => 0,
                            Some(i) => (i as isize + delta).clamp(0, len - 1) as usize,
                        };
                        self.main_state.selected_event = Some(next);
                        self.main_dirty = true;
                    }
                } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                    if let Some(dir) = self.main_state.tab.direction() {
                        if let Some(k) = self.main_state.selected_key(dir).map(ToString::to_string) {
                            self.open_props_by_key(&k, None, false);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_props_event(&mut self, idx: usize, ev: Event) {
        if idx >= self.props_wins.len() {
            return;
        }
        let win = self.props_wins[idx].win;
        if let Some(ch) = self.props_wins[idx].win_scale.on_event(&self.conn, &ev) {
            self.props_wins[idx].scale = ch.new;
            self.icons.clear();
            self.props_wins[idx].cursors.release(&self.conn);
            self.props_wins[idx].cursors =
                ThemedCursors::load(&self.conn, self.screen_num, ch.new);
            let min_w = ((PROPS_MIN_W as f32) * ch.new).round() as u32;
            let min_h = ((PROPS_MIN_H as f32) * ch.new).round() as u32;
            let mut hints = [0u32; 18];
            hints[0] = 1 << 4; // PMinSize
            hints[5] = min_w;
            hints[6] = min_h;
            let _ = self.conn.change_property32(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                &hints,
            );
            self.props_wins[idx].state.hover_hit = None;
            self.props_wins[idx].state.dragging_master = false;
            self.props_wins[idx].state.dragging_chan = None;
            self.props_wins[idx].dirty_paint = true;
        }
        let pscale = self.props_wins[idx].scale;
        match ev {
            Event::Expose(e) if e.count == 0 => {
                self.props_wins[idx].dirty_paint = true;
            }
            Event::ConfigureNotify(e) => {
                let nw = (e.width as u32).max(1);
                let nh = (e.height as u32).max(1);
                if nw != self.props_wins[idx].w || nh != self.props_wins[idx].h {
                    self.props_wins[idx].w = nw;
                    self.props_wins[idx].h = nh;
                    self.props_wins[idx].dirty_paint = true;
                }
            }
            Event::ClientMessage(cm) => {
                if cm.type_ == self.atoms.wm_protocols
                    && cm.data.as_data32()[0] == self.atoms.wm_delete_window
                {
                    self.close_props_at(idx);
                }
            }
            Event::LeaveNotify(_) => {
                if self.props_wins[idx].state.hover_hit.is_some() {
                    self.props_wins[idx].state.hover_hit = None;
                    self.props_wins[idx].dirty_paint = true;
                }
                self.props_wins[idx]
                    .cursors
                    .apply(&self.conn, win, CursorKind::Default);
            }
            Event::MotionNotify(m) => {
                let (px, py) = (m.event_x as i32, m.event_y as i32);
                if self.props_wins[idx].state.dragging_master {
                    if let Some(r) = self.props_wins[idx].layout.master_slider_rect {
                        let nv = slider_value_from_x(r, px, pscale);
                        if nv != self.props_wins[idx].state.slider_val {
                            let bal = self.props_wins[idx].state.balanced_for_master(nv);
                            self.props_wins[idx].state.slider_val = nv;
                            self.props_wins[idx].state.vol_text = nv.to_string();
                            self.props_wins[idx].state.real_levels = bal;
                            self.props_wins[idx].vol_debounce =
                                Some(Instant::now() + Duration::from_millis(40));
                            self.props_wins[idx].dirty_paint = true;
                        }
                    }
                    return;
                }
                if let Some(ci) = self.props_wins[idx].state.dragging_chan {
                    if let Some((_, r)) = self.props_wins[idx]
                        .layout
                        .chan_slider_rects
                        .iter()
                        .find(|(c, _)| *c == ci)
                        .copied()
                    {
                        let nv = slider_value_from_x(r, px, pscale);
                        if let Some(slot) = self.props_wins[idx].state.real_levels.get_mut(ci) {
                            if *slot != nv {
                                *slot = nv;
                                let top = self.props_wins[idx]
                                    .state
                                    .real_levels
                                    .iter()
                                    .copied()
                                    .max()
                                    .unwrap_or(0);
                                self.props_wins[idx].state.slider_val = top.clamp(0, 100);
                                self.props_wins[idx].state.vol_text = top.to_string();
                                self.props_wins[idx].vol_debounce =
                                    Some(Instant::now() + Duration::from_millis(40));
                                self.props_wins[idx].dirty_paint = true;
                            }
                        }
                    }
                    return;
                }
                let hit = self.props_wins[idx].layout.hit_test(px, py);
                if hit != self.props_wins[idx].state.hover_hit {
                    self.props_wins[idx].state.hover_hit = hit;
                    self.props_wins[idx].dirty_paint = true;
                }
                let ck = if hit == Some(PropsHit::VolEdit) {
                    CursorKind::IBeam
                } else {
                    CursorKind::Default
                };
                self.props_wins[idx].cursors.apply(&self.conn, win, ck);
            }
            Event::ButtonPress(bp) => {
                let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                // Wheel on sliders with 45 ms burst coalescing (1 notch = +/- 5%)
                if bp.detail == 4 || bp.detail == 5 {
                    let dir = if bp.detail == 4 { 1 } else { -1 };
                    let now = Instant::now();
                    if now.duration_since(self.last_wheel_time).as_millis() < WHEEL_BURST_MS
                        && dir == self.last_wheel_dir
                    {
                        return;
                    }
                    self.last_wheel_time = now;
                    self.last_wheel_dir = dir;
                    if self.props_wins[idx].state.gone {
                        return;
                    }
                    let hit = self.props_wins[idx].layout.hit_test(px, py);
                    if hit == Some(PropsHit::MasterSlider) {
                        let nv = (self.props_wins[idx].state.slider_val + dir * 5).clamp(0, 100);
                        let bal = self.props_wins[idx].state.balanced_for_master(nv);
                        self.props_wins[idx].state.slider_val = nv;
                        self.props_wins[idx].state.vol_text = nv.to_string();
                        self.props_wins[idx].state.real_levels = bal.clone();
                        self.props_wins[idx].dirty_paint = true;
                        self.send_props_volume(idx, bal);
                    } else if let Some(PropsHit::BalanceSlider(ci)) = hit {
                        if let Some(slot) = self.props_wins[idx].state.real_levels.get_mut(ci) {
                            *slot = (*slot + dir * 5).clamp(0, 100);
                            let vals = self.props_wins[idx].state.real_levels.clone();
                            let top = vals.iter().copied().max().unwrap_or(0);
                            self.props_wins[idx].state.slider_val = top.clamp(0, 100);
                            self.props_wins[idx].state.vol_text = top.to_string();
                            self.props_wins[idx].dirty_paint = true;
                            self.send_props_volume(idx, vals);
                        }
                    }
                    return;
                }
                if bp.detail != 1 {
                    return;
                }
                let hit = self.props_wins[idx].layout.hit_test(px, py);
                self.props_wins[idx].state.vol_focused = hit == Some(PropsHit::VolEdit);
                self.props_wins[idx].state.pressed_hit = hit;
                self.props_wins[idx].dirty_paint = true;

                let gone = self.props_wins[idx].state.gone;
                match hit {
                    Some(PropsHit::Tab(t)) => {
                        self.props_wins[idx].state.tab = t;
                    }
                    Some(PropsHit::CancelBtn) => {
                        self.close_props_at(idx);
                    }
                    Some(PropsHit::ApplyBtn) if !gone => {
                        self.apply_props(idx);
                    }
                    Some(PropsHit::OkBtn) => {
                        self.apply_props(idx);
                        self.close_props_at(idx);
                    }
                    Some(PropsHit::DevMgrProps) if !gone => {
                        let pkey = self.props_wins[idx].state.device_key.clone();
                        if let (Some(exe), Some(sn)) = (self.devmgr_bin.as_ref(), self.snap.as_ref()) {
                            if let Some(sysfs) = sn
                                .device_by_key(&pkey)
                                .and_then(|d| d.card_name.as_ref())
                                .and_then(|cn| sn.cards.get(cn))
                                .and_then(|c| c.sysfs_path.as_ref())
                            {
                                launch_devmgr(exe, sysfs);
                            }
                        }
                    }
                    Some(PropsHit::PortCombo) if !gone => {
                        let anchor = self.props_wins[idx].layout.port_combo_rect;
                        let pkey = self.props_wins[idx].state.device_key.clone();
                        let cur = self.props_wins[idx].state.selected_port.clone();
                        if let (Some(anchor), Some(dev)) = (
                            anchor,
                            self.snap.as_ref().and_then(|s| s.device_by_key(&pkey)).cloned(),
                        ) {
                            let items: Vec<MenuItem> = dev
                                .ports
                                .iter()
                                .map(|p| {
                                    let lbl = if p.availability == "not available" {
                                        format!("{} ({})", p.description, tr_sound("unplugged"))
                                    } else {
                                        p.description.clone()
                                    };
                                    MenuItem::action(p.name.clone(), lbl).with_mark(
                                        if p.name == cur {
                                            MenuMark::Check
                                        } else {
                                            MenuMark::None
                                        },
                                    )
                                })
                                .collect();
                            if let Some(picked) = self.show_dropdown_at(win, anchor, items) {
                                if idx < self.props_wins.len() {
                                    self.props_wins[idx].state.selected_port = picked;
                                    self.props_wins[idx].state.dirty.insert("port");
                                    self.props_wins[idx].dirty_paint = true;
                                }
                            }
                        }
                    }
                    Some(PropsHit::ProfileCombo) if !gone => {
                        let anchor = self.props_wins[idx].layout.profile_combo_rect;
                        let pkey = self.props_wins[idx].state.device_key.clone();
                        let cur = self.props_wins[idx].state.selected_profile.clone();
                        let dir = self.props_wins[idx].state.direction;
                        let card = self
                            .snap
                            .as_ref()
                            .and_then(|s| s.device_by_key(&pkey))
                            .and_then(|d| d.card_name.as_ref())
                            .and_then(|cn| self.snap.as_ref().and_then(|s| s.cards.get(cn)))
                            .cloned();
                        if let (Some(anchor), Some(c)) = (anchor, card) {
                            let items: Vec<MenuItem> = c
                                .profiles
                                .iter()
                                .map(|p| {
                                    let lbl = if !p.available {
                                        format!("{} ({})", p.description, tr_sound("not available"))
                                    } else {
                                        p.description.clone()
                                    };
                                    MenuItem::action(p.name.clone(), lbl)
                                        .with_enabled(p.available)
                                        .with_mark(if p.name == cur {
                                            MenuMark::Check
                                        } else {
                                            MenuMark::None
                                        })
                                })
                                .collect();
                            if let Some(picked) = self.show_dropdown_at(win, anchor, items) {
                                if idx < self.props_wins.len() {
                                    self.props_wins[idx].state.usage_enabled =
                                        c.has(dir, Some(&picked));
                                    self.props_wins[idx].state.selected_profile = picked;
                                    self.props_wins[idx].state.dirty.insert("profile");
                                    self.props_wins[idx].dirty_paint = true;
                                }
                            }
                        }
                    }
                    Some(PropsHit::UsageCombo) if !gone => {
                        let anchor = self.props_wins[idx].layout.usage_combo_rect;
                        let pkey = self.props_wins[idx].state.device_key.clone();
                        let cur_on = self.props_wins[idx].state.usage_enabled;
                        let dir = self.props_wins[idx].state.direction;
                        let card = self
                            .snap
                            .as_ref()
                            .and_then(|s| s.device_by_key(&pkey))
                            .and_then(|d| d.card_name.as_ref())
                            .and_then(|cn| self.snap.as_ref().and_then(|s| s.cards.get(cn)))
                            .cloned();
                        if let (Some(anchor), Some(c)) = (anchor, card) {
                            let items = vec![
                                MenuItem::action("on", tr_sound("Use this device (enable)")).with_mark(
                                    if cur_on {
                                        MenuMark::Check
                                    } else {
                                        MenuMark::None
                                    },
                                ),
                                MenuItem::action("off", tr_sound("Don't use this device (disable)"))
                                    .with_mark(if !cur_on {
                                        MenuMark::Check
                                    } else {
                                        MenuMark::None
                                    }),
                            ];
                            if let Some(picked) = self.show_dropdown_at(win, anchor, items) {
                                if idx < self.props_wins.len() {
                                    let want = picked == "on";
                                    if want != cur_on {
                                        let target = if want {
                                            let mem = pa::remembered_profile(&c.name, dir);
                                            pa::enable_profile(&c, dir, mem.as_deref())
                                        } else {
                                            Some(pa::disable_profile(&c, dir))
                                        };
                                        if let Some(t) = target {
                                            self.props_wins[idx].state.selected_profile = t.clone();
                                            self.props_wins[idx].state.usage_enabled =
                                                c.has(dir, Some(&t));
                                            self.props_wins[idx].state.dirty.insert("profile");
                                            self.props_wins[idx].dirty_paint = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Some(PropsHit::MasterSlider) if !gone => {
                        if let Some(r) = self.props_wins[idx].layout.master_slider_rect {
                            let nv = slider_value_from_x(r, px, pscale);
                            let bal = self.props_wins[idx].state.balanced_for_master(nv);
                            self.props_wins[idx].state.dragging_master = true;
                            self.props_wins[idx].state.slider_val = nv;
                            self.props_wins[idx].state.vol_text = nv.to_string();
                            self.props_wins[idx].state.real_levels = bal;
                            self.props_wins[idx].vol_debounce =
                                Some(Instant::now() + Duration::from_millis(40));
                            self.props_wins[idx].dirty_paint = true;
                        }
                    }
                    Some(PropsHit::BalanceSlider(ci)) if !gone => {
                        if let Some((_, r)) = self.props_wins[idx]
                            .layout
                            .chan_slider_rects
                            .iter()
                            .find(|(c, _)| *c == ci)
                            .copied()
                        {
                            let nv = slider_value_from_x(r, px, pscale);
                            self.props_wins[idx].state.dragging_chan = Some(ci);
                            if let Some(slot) = self.props_wins[idx].state.real_levels.get_mut(ci) {
                                *slot = nv;
                            }
                            let top = self.props_wins[idx]
                                .state
                                .real_levels
                                .iter()
                                .copied()
                                .max()
                                .unwrap_or(0);
                            self.props_wins[idx].state.slider_val = top.clamp(0, 100);
                            self.props_wins[idx].state.vol_text = top.to_string();
                            self.props_wins[idx].vol_debounce =
                                Some(Instant::now() + Duration::from_millis(40));
                            self.props_wins[idx].dirty_paint = true;
                        }
                    }
                    Some(PropsHit::MuteBtn) if !gone => {
                        let new_mute = !self.props_wins[idx].state.muted;
                        self.props_wins[idx].state.muted = new_mute;
                        self.props_wins[idx].dirty_paint = true;
                        let pkey = self.props_wins[idx].state.device_key.clone();
                        if let Some(dev) =
                            self.snap.as_ref().and_then(|s| s.device_by_key(&pkey)).cloned()
                        {
                            self.worker.add(None, move || BgEvent::ActionDone {
                                props_key: Some(pkey),
                                what: "toggle mute".to_string(),
                                res: pa::set_mute(&dev, new_mute),
                            });
                        }
                    }
                    Some(PropsHit::BalanceBtn) if !gone => {
                        self.props_wins[idx].state.balance_open =
                            !self.props_wins[idx].state.balance_open;
                        self.props_wins[idx].dirty_paint = true;
                    }
                    Some(PropsHit::AdvTestBtn) if !gone => {
                        let pkey = self.props_wins[idx].state.device_key.clone();
                        if let Some(dev) =
                            self.snap.as_ref().and_then(|s| s.device_by_key(&pkey)).cloned()
                        {
                            if !dev.unplugged() {
                                let sig = self.scheme_model.test_signal.clone();
                                self.play_sound(sig.as_deref(), Some(&dev.name));
                            }
                        }
                    }
                    Some(PropsHit::ListenCheck) if !gone => {
                        self.props_wins[idx].state.listen_checked =
                            !self.props_wins[idx].state.listen_checked;
                        self.props_wins[idx].state.dirty.insert("listen");
                        self.props_wins[idx].dirty_paint = true;
                    }
                    Some(PropsHit::ThroughCombo) if !gone && self.props_wins[idx].state.listen_checked => {
                        let anchor = self.props_wins[idx].layout.through_combo_rect;
                        let cur = self.props_wins[idx].state.through_sink.clone();
                        if let Some(anchor) = anchor {
                            let mut items = vec![MenuItem::action(
                                "",
                                tr_sound("Default Playback Device"),
                            )
                                .with_mark(if cur.is_empty() {
                                    MenuMark::Check
                                } else {
                                    MenuMark::None
                                })];
                            if let Some(ref sn) = self.snap {
                                for d in &sn.playback {
                                    if d.disabled {
                                        continue;
                                    }
                                    let lbl = format!(
                                        "{} ({})",
                                        tr_sound(&d.title(&sn.cards)),
                                        d.controller(&sn.cards)
                                    );
                                    items.push(MenuItem::action(d.name.clone(), lbl).with_mark(
                                        if d.name == cur {
                                            MenuMark::Check
                                        } else {
                                            MenuMark::None
                                        },
                                    ));
                                }
                            }
                            if let Some(picked) = self.show_dropdown_at(win, anchor, items) {
                                if idx < self.props_wins.len() {
                                    self.props_wins[idx].state.through_sink = picked;
                                    self.props_wins[idx].state.dirty.insert("listen");
                                    self.props_wins[idx].dirty_paint = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::ButtonRelease(_) => {
                let was_master = self.props_wins[idx].state.dragging_master;
                let was_chan = self.props_wins[idx].state.dragging_chan.is_some();
                self.props_wins[idx].state.dragging_master = false;
                self.props_wins[idx].state.dragging_chan = None;
                self.props_wins[idx].state.pressed_hit = None;
                if was_master || was_chan {
                    self.props_wins[idx].vol_debounce = None;
                    let vals = self.props_wins[idx].state.real_levels.clone();
                    self.send_props_volume(idx, vals);
                }
                self.props_wins[idx].dirty_paint = true;
            }
            Event::KeyPress(kp) => {
                let ks = self.pkeys.group0_keysym(kp.detail);
                let editing = self.props_wins[idx].state.vol_focused && !self.props_wins[idx].state.gone;
                match props_dialog_key(ks, editing) {
                    PropsKey::Cancel => {
                        self.close_props_at(idx);
                        return;
                    }
                    PropsKey::Ok => {
                        self.apply_props(idx);
                        self.close_props_at(idx);
                        return;
                    }
                    PropsKey::Other => {}
                }
                if editing {
                    if ks == XK_BACKSPACE {
                        self.props_wins[idx].state.vol_text.pop();
                        self.props_wins[idx].dirty_paint = true;
                    } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                        if let Ok(v) = self.props_wins[idx].state.vol_text.trim().parse::<i32>() {
                            let clamped = v.clamp(0, 100);
                            let bal = self.props_wins[idx].state.balanced_for_master(clamped);
                            self.props_wins[idx].state.slider_val = clamped;
                            self.props_wins[idx].state.vol_text = clamped.to_string();
                            self.props_wins[idx].state.real_levels = bal.clone();
                            self.props_wins[idx].dirty_paint = true;
                            self.send_props_volume(idx, bal);
                        } else {
                            self.props_wins[idx].state.vol_text =
                                self.props_wins[idx].state.slider_val.to_string();
                            self.props_wins[idx].dirty_paint = true;
                        }
                    } else if (b'0' as u32..=b'9' as u32).contains(&ks)
                        && self.props_wins[idx].state.vol_text.len() < 3
                    {
                        self.props_wins[idx]
                            .state
                            .vol_text
                            .push((ks as u8) as char);
                        self.props_wins[idx].dirty_paint = true;
                    }
                    return;
                }
                if ks == XK_SPACE && self.props_wins[idx].state.tab == PropsTab::Listen && !self.props_wins[idx].state.gone {
                    self.props_wins[idx].state.listen_checked =
                        !self.props_wins[idx].state.listen_checked;
                    self.props_wins[idx].state.dirty.insert("listen");
                    self.props_wins[idx].dirty_paint = true;
                }
            }
            _ => {}
        }
    }

    fn event_window(ev: &Event) -> Option<Window> {
        match ev {
            Event::Expose(e) => Some(e.window),
            Event::ConfigureNotify(e) => Some(e.window),
            Event::PropertyNotify(e) => Some(e.window),
            Event::ClientMessage(e) => Some(e.window),
            Event::ButtonPress(e) => Some(e.event),
            Event::ButtonRelease(e) => Some(e.event),
            Event::MotionNotify(e) => Some(e.event),
            Event::KeyPress(e) => Some(e.event),
            Event::LeaveNotify(e) => Some(e.event),
            Event::FocusIn(e) => Some(e.event),
            Event::FocusOut(e) => Some(e.event),
            _ => None,
        }
    }
}

/// What a key does in a Properties window before the focused control sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PropsKey {
    /// Esc: close without applying the staged changes.
    Cancel,
    /// Enter: the default button (OK) applies and closes, unless the level box is being
    /// edited (there Enter commits the typed level only).
    Ok,
    Other,
}

fn props_dialog_key(ks: u32, editing_level: bool) -> PropsKey {
    if ks == XK_ESCAPE {
        PropsKey::Cancel
    } else if (ks == XK_RETURN || ks == XK_KP_ENTER) && !editing_level {
        PropsKey::Ok
    } else {
        PropsKey::Other
    }
}

/// Open the Device Manager on a card's sysfs path. Detached and reaped by a helper thread, so
/// closing it never leaves a zombie behind in this long-running process.
fn launch_devmgr(exe: &Path, sysfs: &str) {
    let mut cmd = Command::new(exe);
    cmd.args(["--device", sysfs])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
}

/// Base `poll(2)` timeout of the main loop: block forever (`-1`) when nothing needs a timer,
/// 250 ms while sound players run (so finished ones are reaped without zombies).
fn idle_poll_timeout(no_players: bool) -> i32 {
    if no_players {
        -1
    } else {
        250
    }
}

/// Merge a timer deadline into a `poll(2)` timeout where `-1` means "no timeout".
fn merge_timeout(cur: i32, rem: i32) -> i32 {
    if cur < 0 {
        rem
    } else {
        cur.min(rem)
    }
}

fn run_gui(opts: LaunchOpts, keys: &KeyTable) -> i32 {
    let _ = i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
    }

    // Single-instance check unless --standalone or --shot
    let _inst_lock: Option<InstanceLock> = if !opts.standalone && opts.shot.is_none() {
        let hand_line = if let Some(ref dev) = opts.device {
            format!("DEVICE\t{dev}")
        } else if let Some(tab) = opts.tab {
            format!("TAB\t{}", tab.as_str())
        } else {
            "SHOW".to_string()
        };
        if let Some(reply) = ask_open_instance(&hand_line, Duration::from_secs(3)) {
            if let Some(err) = reply.strip_prefix("ERR ") {
                eprintln!("{APP}: {err}");
                return 1;
            }
            return 0;
        }
        match InstanceLock::acquire_app(APP) {
            Ok(Some(lk)) => Some(lk),
            Ok(None) => {
                // Another instance holds the lock; hand over once its socket is ready
                let dl = Instant::now() + Duration::from_secs(5);
                while Instant::now() < dl {
                    if let Some(reply) = ask_open_instance(&hand_line, Duration::from_millis(500)) {
                        return if reply.starts_with("ERR") { 1 } else { 0 };
                    }
                    thread::sleep(Duration::from_millis(30));
                }
                return 1;
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: X11 connect failed: {e}");
            return 1;
        }
    };
    let atoms = match X11Atoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{APP}: X11 atoms failed: {e}");
            return 1;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let root_depth = screen.root_depth;
    let fallback_scale = detect_scale_strict(Some(&conn), screen_num);
    let fallback_geom = load_saved_geom(
        &conn,
        screen_num,
        "main",
        ((MAIN_DEFAULT_W as f32) * fallback_scale).round() as u32,
        ((MAIN_DEFAULT_H as f32) * fallback_scale).round() as u32,
        ((MAIN_MIN_W as f32) * fallback_scale).round() as u32,
        ((MAIN_MIN_H as f32) * fallback_scale).round() as u32,
    );
    let place_hint = Some((
        fallback_geom.x + fallback_geom.w as i32 / 2,
        fallback_geom.y + fallback_geom.h as i32 / 2,
    ));
    let scale = WindowScale::guess(&conn, screen_num, place_hint);
    let pkeys = PhysicalKeys::from_connection(&conn);

    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("{APP}: TextEngine init failed");
            return 1;
        }
    };
    text.set_mode(match shell_theme::font_smoothing() {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });

    let settings = sounds::load_settings();
    let st_snap = shell_theme::current_theme();
    let light = resolve_light(
        opts.theme_override.as_deref().unwrap_or(&settings.theme),
        &st_snap,
    );
    let init_style = opts
        .style_override
        .unwrap_or_else(|| shell_theme::effective_ui_style("sound"));
    let pal = Palette::for_mode_style(light, &st_snap.accent, init_style);
    let scheme_model = sounds::read_scheme(&settings);

    let def_w = ((MAIN_DEFAULT_W as f32) * scale).round() as u32;
    let def_h = ((MAIN_DEFAULT_H as f32) * scale).round() as u32;
    let min_w = ((MAIN_MIN_W as f32) * scale).round() as u32;
    let min_h = ((MAIN_MIN_H as f32) * scale).round() as u32;
    let geom = load_saved_geom(&conn, screen_num, "main", def_w, def_h, min_w, min_h);

    let title = tr_sound(TITLE);
    let (main_win, main_gc) = match create_managed_window(
        &conn, screen_num, &atoms, geom, min_w, min_h, &title, None,
    ) {
        Ok(wg) => wg,
        Err(e) => {
            eprintln!("{APP}: create_window failed: {e}");
            return 1;
        }
    };
    let main_win_scale = WindowScale::attach(&conn, root, main_win, scale);

    let wake = match WakePipe::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{APP}: {e}");
            return 1;
        }
    };
    let waker = wake.waker();
    // Declared after `wake`, so it is dropped first: the handler never writes to a closed / reused fd.
    let _sig_wake = SigWakeGuard::arm(wake.write_fd);
    let (bg_tx, bg_rx) = mpsc::channel();
    let worker = JobWorker::new(bg_tx.clone(), waker);

    let mut main_surf = ShmSurface::new(&conn);
    main_surf.ensure_size(&conn, geom.w, geom.h);
    let main_cursors = ThemedCursors::load(&conn, screen_num, scale);

    let mut main_state = MainViewState {
        bt_stereo_lock: pa::bt_stereo_config_dir_for_read()
            .map(|dir| bt_stereo::bt_stereo_lock_enabled(&dir))
            .unwrap_or(false),
        ..Default::default()
    };
    if let Some(t) = opts.tab {
        main_state.tab = t;
    }

    // Bind Unix socket unless --standalone / --shot
    let sock_path = socket_path();
    let sock_listener: Option<UnixListener> = if !opts.standalone && opts.shot.is_none() {
        bind_private_unix_listener(&sock_path)
    } else {
        None
    };

    let debounce_ms = env::var("NFUA_SOUND_DEBOUNCE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(120u64);
    let retry_ms = env::var("NFUA_SOUND_RETRY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000u64);

    let mut app = AppRuntime {
        conn,
        screen_num,
        root,
        root_depth,
        atoms,
        scale,
        main_win_scale,
        pkeys,
        text,
        icons: SoundIconCache::new(),
        ctx_icons: IconLoader::new(),
        settings,
        theme_override: opts.theme_override,
        style_override: opts.style_override,
        pal,
        scheme_model,
        snap: None,
        reads: 0,
        reading: false,
        want_read: false,
        main_win,
        main_gc,
        main_surf,
        main_cursors,
        main_state,
        main_layout: MainLayout::default(),
        main_w: geom.w,
        main_h: geom.h,
        main_dirty: true,
        props_wins: Vec::new(),
        waiting_devices: Vec::new(),
        worker,
        bg_rx,
        bg_tx,
        waker,
        sub: None,
        routed_streams: HashSet::new(),
        meters: HashMap::new(),
        players: Vec::new(),
        debounce_at: None,
        retry_at: None,
        main_vol_debounce: None,
        debounce_ms,
        retry_ms,
        last_click_time: Instant::now() - Duration::from_secs(10),
        last_click_row: None,
        last_ev_click_time: Instant::now() - Duration::from_secs(10),
        last_ev_click_row: None,
        picking_sound: false,
        last_wheel_time: Instant::now() - Duration::from_secs(10),
        last_wheel_dir: 0,
        drag_dev_scroll: None,
        drag_mixer_scroll: None,
        drag_profiles_scroll: None,
        drag_ev_scroll: None,
        devmgr_bin: find_devmgr_bin(),
        running: true,
        painted_once: false,
    };

    // Deterministic --shot mode reads synchronously for instant complete frame capture
    if let Some(ref shot_path) = opts.shot {
        match pa::read() {
            Ok(sn) => {
                app.snap = Some(sn);
                app.reads = 1;
            }
            Err(e) => {
                app.main_state.error = Some(e);
                app.reads = 1;
            }
        }
        if let Some(ref dev_name) = opts.device {
            if let Some(sn) = app.snap.as_ref() {
                if let Some(dev) = sn.find(dev_name) {
                    let mut ps = PropsState::from_device(dev, sn);
                    if let Some(pt) = opts.props_tab {
                        if ps.visible_tabs(Some(dev)).contains(&pt) {
                            ps.tab = pt;
                        }
                    }
                    if opts.balance {
                        ps.balance_open = true;
                    }
                    let mut psurf = ShmSurface::new(&app.conn);
                    let pdef_w = ((PROPS_DEFAULT_W as f32) * app.scale).round() as u32;
                    let pdef_h = ((PROPS_DEFAULT_H as f32) * app.scale).round() as u32;
                    psurf.ensure_size(&app.conn, pdef_w, pdef_h);
                    render_props_dialog(
                        &mut psurf,
                        &mut app.text,
                        &mut app.icons,
                        &ps,
                        Some(dev),
                        Some(sn),
                        app.devmgr_bin.is_some(),
                        &app.pal,
                        app.scale,
                    );
                    let _ = psurf.save_png(shot_path);
                    psurf.release(&app.conn);
                    app.main_surf.release(&app.conn);
                    return 0;
                }
            }
        }
        app.render_main();
        let _ = app.main_surf.save_png(shot_path);
        app.main_surf.release(&app.conn);
        return 0;
    }

    // Paint initial frame BEFORE map_window (zero ghost flash!) and launch parallel async pa::read()
    if let Some(ref dev_name) = opts.device {
        app.waiting_devices.push(dev_name.clone());
    }
    app.request_read();
    app.render_main();
    let _ = app.conn.map_window(app.main_win);
    app.render_main();
    let _ = app.conn.sync();
    app.sub = spawn_subscribe(app.bg_tx.clone(), app.waker);

    if let Some(ref rf) = opts.ready_file {
        let _ = fs::write(rf, format!("{}\n", std::process::id()));
    }

    let xfd = app.conn.stream().as_raw_fd();
    let wfd = wake.read_fd;
    let sfd = sock_listener.as_ref().map(|l| l.as_raw_fd()).unwrap_or(-1);
    let mut theme_cache = ThemeCache::new();
    let mut theme_watch = FileWatcher::new(&[
        shell_theme::theme_file(),
        shell_theme::fonts_file(),
        i18n::locale_file(),
    ])
    .ok();

    while app.running && !STOP.load(Ordering::SeqCst) {
        // 1. Drain X11 events (coalesce MotionNotify for 160 Hz smoothness!)
        let mut pending_motion: Option<(Window, Event)> = None;
        while let Ok(Some(ev)) = app.conn.poll_for_event() {
            if let Event::MotionNotify(m) = ev {
                pending_motion = Some((m.event, Event::MotionNotify(m)));
                continue;
            }
            if let Some((mw, mev)) = pending_motion.take() {
                if mw == app.main_win {
                    app.handle_main_event(mev);
                } else if let Some(pi) = app.props_wins.iter().position(|p| p.win == mw) {
                    app.handle_props_event(pi, mev);
                }
            }
            if let Some(w) = AppRuntime::event_window(&ev) {
                if w == app.main_win {
                    app.handle_main_event(ev);
                } else if let Some(pi) = app.props_wins.iter().position(|p| p.win == w) {
                    app.handle_props_event(pi, ev);
                }
            }
            if !app.running {
                break;
            }
        }
        if let Some((mw, mev)) = pending_motion.take() {
            if mw == app.main_win {
                app.handle_main_event(mev);
            } else if let Some(pi) = app.props_wins.iter().position(|p| p.win == mw) {
                app.handle_props_event(pi, mev);
            }
        }

        // 2. Drain background worker / subscribe / meter events
        wake.drain();
        app.handle_bg_events();

        // 3. Accept Unix IPC socket commands (SO_PEERCRED UID verified + bounded line read)
        if let Some(ref listener) = sock_listener {
            let mut accepted = 0usize;
            while accepted < MAX_IPC_ACCEPTS_PER_TICK {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                accepted += 1;
                if !ipc_peer_uid_ok(&stream) {
                    continue;
                }
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                let mut reader = BufReader::new(&stream).take(MAX_IPC_LINE_BYTES);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() && !line.is_empty() {
                    let reply = app.handle_ipc_line(&line, keys);
                    let _ = writeln!(&mut stream, "{reply}");
                    let _ = stream.flush();
                }
            }
        }

        // 4. Timers (subscribe debounce, server retry, slider volume debounce, player reap)
        let now = Instant::now();
        if let Some(at) = app.debounce_at {
            if now >= at {
                app.debounce_at = None;
                app.request_read();
            }
        }
        if let Some(at) = app.retry_at {
            if now >= at {
                app.retry_at = None;
                app.request_read();
            }
        }
        let main_vol_due = app
            .main_vol_debounce
            .as_ref()
            .is_some_and(|(at, _)| now >= *at);
        if main_vol_due {
            if let Some((_, target)) = app.main_vol_debounce.take() {
                match target {
                    MainVolTarget::Device(k, v) => app.send_device_volume_by_key(&k, v),
                    MainVolTarget::Stream(id, v) => app.send_stream_volume(id, v),
                }
            }
        }
        let mut due_vols = Vec::new();
        for (pi, pw) in app.props_wins.iter_mut().enumerate() {
            if let Some(at) = pw.vol_debounce {
                if now >= at {
                    pw.vol_debounce = None;
                    due_vols.push((pi, pw.state.real_levels.clone()));
                }
            }
        }
        for (pi, vals) in due_vols {
            app.send_props_volume(pi, vals);
        }
        app.reap_finished_players();

        // 5. Repaint dirty windows atomically
        if app.running {
            if app.main_dirty {
                app.render_main();
            }
            for pi in 0..app.props_wins.len() {
                if app.props_wins[pi].dirty_paint {
                    app.render_props_at(pi);
                }
            }
        }
        if !app.running {
            break;
        }

        // 6. Compute next timeout and poll(2) cleanly: sleep forever (0 wakeups) when idle;
        //    only running sound players need a periodic reap check.
        let mut timeout_ms: i32 = idle_poll_timeout(app.players.is_empty());
        for at in [
            app.debounce_at,
            app.retry_at,
            app.main_vol_debounce.as_ref().map(|(t, _)| *t),
        ]
        .into_iter()
        .flatten()
        .chain(app.props_wins.iter().filter_map(|p| p.vol_debounce))
        {
            let rem = at.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128) as i32;
            timeout_ms = merge_timeout(timeout_ms, rem.max(5));
        }

        let mut pfds = vec![
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wfd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let sfd_idx = if sfd >= 0 {
            pfds.push(libc::pollfd {
                fd: sfd,
                events: libc::POLLIN,
                revents: 0,
            });
            Some(pfds.len() - 1)
        } else {
            None
        };
        let tfd_idx = theme_watch.as_ref().map(|tw| {
            pfds.push(libc::pollfd {
                fd: tw.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            pfds.len() - 1
        });
        let _ = sfd_idx;
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
        if let (Some(ti), Some(tw)) = (tfd_idx, theme_watch.as_mut()) {
            if pfds[ti].revents & libc::POLLIN != 0 && !tw.drain_changes().is_empty() {
                let _ = theme_cache.refresh();
                app.refresh_palette();
                let prev_loc = i18n::current_locale();
                if i18n::reload_active_locale() != prev_loc {
                    app.refresh_locale();
                }
            }
        }
    }

    // Clean shutdown: save window geometries, reap all children, free X11 resources, remove socket
    if let Some(g) = query_outer_geom(&app.conn, app.main_win, app.root, &app.atoms, app.main_w, app.main_h) {
        save_geom("main", g);
    }
    while !app.props_wins.is_empty() {
        app.close_props_at(0);
    }
    app.stop_all_children();
    app.worker.shutdown();
    app.main_cursors.release(&app.conn);
    app.main_surf.release(&app.conn);
    let _ = app.conn.free_gc(app.main_gc);
    let _ = app.conn.destroy_window(app.main_win);
    let _ = app.conn.flush();
    if sock_listener.is_some() {
        let _ = fs::remove_file(&sock_path);
    }
    0
}

/// `--mic-filter gate|suppression|off|status`: one filter at a time; switching modes stops the
/// other first and restores the microphone the user had chosen.
fn mic_filter_cli(what: &str) -> Result<String, String> {
    use nfua_common_rs::pulse::{Reply, Request};
    let dir = micfx::config_dir();
    let mut st = micfx::load(&dir);
    let mut client = pa::native().ok_or("the sound server is not reachable")?;
    let snap = client.snapshot().map_err(|e| e.to_string())?;
    let running: Vec<micfx::Mode> = [micfx::Mode::Gate, micfx::Mode::Suppression]
        .into_iter()
        .filter(|m| snap.sources.iter().any(|s| s.name == m.source_node()))
        .collect();
    let describe = |m: micfx::Mode| match m {
        micfx::Mode::Gate => "noise gate",
        micfx::Mode::Suppression => "noise suppression",
    };
    if what == "status" {
        let state = running.first().map_or("off", |m| describe(*m));
        let avail = |m| if micfx::installed(m) { "available" } else { "not installed" };
        return Ok(format!(
            "microphone filter: {state}
noise gate: {}
noise suppression: {}
rnnoise: {}",
            avail(micfx::Mode::Gate),
            avail(micfx::Mode::Suppression),
            if micfx::rnnoise_installed() { "available" } else { "not installed" }
        ));
    }
    let runner = micfx::Runner::find(true).ok_or("starting filters is disabled in this session")?;
    // Stop whatever runs (by unit name, also one whose input never showed up) and give the
    // user's microphone back.
    if !running.is_empty() {
        if let Some(prev) = st.previous_source.clone().filter(|p| snap.sources.iter().any(|s| &s.name == p)) {
            client.act(Request::SetDefaultSource(prev)).map_err(|e| e.to_string())?;
        }
    }
    runner.stop_all(&running)?;
    let mode = match what {
        "off" => return Ok("microphone filter: off".into()),
        "gate" => micfx::Mode::Gate,
        "suppression" => micfx::Mode::Suppression,
        other => return Err(format!("unknown filter {other} (gate, suppression, off, status)")),
    };
    if !micfx::installed(mode) {
        return Err(format!("{} is not installed", describe(mode)));
    }
    let mic = match client.call(Request::ServerInfo).map_err(|e| e.to_string())? {
        Reply::ServerInfo(i) => i.default_source,
        _ => String::new(),
    };
    let mic = if running.iter().any(|m| m.source_node() == mic) {
        st.previous_source.clone().unwrap_or_default()
    } else {
        mic
    };
    if mic.is_empty() || mic.ends_with(".monitor") {
        return Err("there is no microphone to filter".into());
    }
    st.mode = mode;
    st.previous_source = Some(mic.clone());
    micfx::save(&dir, &st).map_err(|e| e.to_string())?;
    // The filter's input appears within a moment; then it becomes the default. If it does not,
    // the unit is stopped again.
    runner
        .start_ready(&dir, &st, &mic, &mut client, micfx::READY_TRIES, micfx::READY_PAUSE)
        .map_err(|e| format!("{} did not start ({e})", describe(mode)))?;
    Ok(format!("microphone filter: {} on {mic}", describe(mode)))
}

fn print_help() {
    println!(
        "\
NFUA OS Audio Center for PipeWire / PulseAudio.

    nfua-sound                         open Audio Center, or bring the open window to front
    nfua-sound --tab playback|recording|mixer|profiles|sounds|communications
                                       open (or switch the open window to) that tab
    nfua-sound --device NAME           open the Properties of a device (sink/source name,
                                       title such as \"Speakers\" / \"MON27Q\", or card name)
    nfua-sound --play EVENT [--wait]   play an enabled desktop event sound
    nfua-sound --list [--json]         print the devices as Audio Center sees them (no window)
    nfua-sound --status [--json]       JSON: running/stopped, counts, defaults, theme, settings
    nfua-sound --get KEY / --set KEY=VALUE / --keys
                                       theme, show_disabled, show_disconnected,
                                       enable_event_sounds, sound_scheme
    nfua-sound --mic-filter gate|suppression|off|status
                                       microphone noise gate / WebRTC noise suppression
    nfua-sound --quit                  close the open window
    nfua-sound --standalone            open an isolated instance without IPC hand-over"
    );
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::Termination::report(())
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-sound-rs 0.1.0");
        return;
    }
    if args.first().is_some_and(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    if args.first().map(String::as_str) == Some("--play") {
        let blocking = args.iter().any(|a| a == "--wait");
        let rest: Vec<&String> = args[1..].iter().filter(|a| a.as_str() != "--wait").collect();
        if rest.len() != 1 || rest[0].trim().is_empty() {
            eprintln!("{APP}: --play needs an event name");
            std::process::exit(2);
        }
        let st = sounds::load_settings();
        sounds::play_event(rest[0], None, &st, blocking);
        return;
    }
    if args.first().map(String::as_str) == Some("--list") {
        let as_json = args.iter().any(|a| a == "--json");
        std::process::exit(run_list(as_json));
    }
    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ask_open_instance("QUIT", Duration::from_secs(3));
        return;
    }
    if args.first().map(String::as_str) == Some("--mic-filter") {
        match mic_filter_cli(args.get(1).map(String::as_str).unwrap_or("status")) {
            Ok(msg) => println!("{msg}"),
            Err(e) => {
                eprintln!("{APP}: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let keys = build_keys();
    let cfg = sounds::cfg_path();
    let sock = socket_path();
    if args.first().is_some_and(|a| {
        matches!(
            a.as_str(),
            "--status" | "--get" | "--set" | "--keys"
        )
    }) {
        // Custom --set validation for sound_scheme & session sync
        if args[0] == "--set" {
            let mut pairs = Vec::new();
            for item in &args[1..] {
                let Some((k, v)) = item.split_once('=') else {
                    eprintln!("{APP}: --set expects KEY=VALUE");
                    std::process::exit(2);
                };
                if k == "sound_scheme" {
                    if let Err(e) = sounds::parse_scheme(v) {
                        eprintln!("{APP}: {e}");
                        std::process::exit(2);
                    }
                }
                pairs.push((k.to_string(), v.to_string()));
            }
            if let Some(code) = cli::try_offline_hooks(&args, &sock, &cfg, &keys) {
                if code == 0 {
                    let mut patch = Map::new();
                    let mut sync_en = None;
                    let mut sync_th = None;
                    for (k, v) in pairs {
                        if k == "sound_scheme" {
                            if let Ok(parsed) = sounds::parse_scheme(&v) {
                                patch.insert("sound_scheme".to_string(), json!(parsed));
                                if parsed != "none" && parsed != "custom" {
                                    patch.insert("sound_base".to_string(), json!(parsed));
                                    patch.insert("sound_overrides".to_string(), json!({}));
                                }
                                sync_th = Some(parsed);
                            }
                        } else if k == "enable_event_sounds" {
                            sync_en = Some(matches!(
                                v.to_ascii_lowercase().as_str(),
                                "1" | "true" | "yes" | "on"
                            ));
                        }
                    }
                    if !patch.is_empty() {
                        sounds::save_setting_patch(&patch);
                    }
                    if sync_en.is_some() || sync_th.is_some() {
                        sounds::sync_session(sync_en, sync_th.as_deref());
                    }
                }
                std::process::exit(code);
            }
        }
        if args[0] == "--status" {
            if let Some(reply) = ask_open_instance("STATUS", Duration::from_secs(2)) {
                println!("{reply}");
                return;
            }
            let cur = config::read(&cfg);
            let mut out = Map::new();
            out.insert("app".to_string(), json!(APP));
            out.insert("running".to_string(), json!(false));
            out.insert("settings".to_string(), Value::Object(keys.effective(&cur)));
            for (k, v) in stopped_status_extra() {
                out.insert(k, v);
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&Value::Object(out)).unwrap_or_default()
            );
            return;
        }
        if let Some(code) = cli::try_offline_hooks(&args, &sock, &cfg, &keys) {
            std::process::exit(code);
        }
    }

    let opts = match parse_launch_opts(&args) {
        Ok(o) => o,
        Err((msg, code)) => {
            eprintln!("{msg}");
            std::process::exit(code);
        }
    };
    std::process::exit(run_gui(opts, &keys));
}

#[cfg(test)]
mod tests {
    use super::*;

    static LOCALE_LOCK: Mutex<()> = Mutex::new(());

    struct LocaleReset(String);
    impl Drop for LocaleReset {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(&self.0);
        }
    }

    #[test]
    fn test_format_text_classic_wording() {
        assert_eq!(
            pa::format_text("s32le 2ch 48000Hz"),
            "2 channel, 32 bit, 48000 Hz (Studio Quality)"
        );
        assert_eq!(
            pa::format_text("s16le 2ch 48000Hz"),
            "2 channel, 16 bit, 48000 Hz (DVD Quality)"
        );
        assert_eq!(
            pa::format_text("s16le 2ch 44100Hz"),
            "2 channel, 16 bit, 44100 Hz (CD Quality)"
        );
        assert_eq!(
            pa::format_text("float32le 2ch 48000Hz"),
            "2 channel, 32 bit, 48000 Hz (Studio Quality)"
        );
    }

    #[test]
    fn test_peak_s16le_and_concerns() {
        let samples: Vec<u8> = [0i16, 16384, -32767, 100]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        assert!((pa::peak_s16le(&samples) - 1.0).abs() < 1e-4);
        assert!(pa::concerns("Event 'change' on sink #57"));
        assert!(pa::concerns("Event 'change' on server #0"));
        assert!(!pa::concerns("Event 'new' on client #12"));
    }

    #[test]
    fn test_canonical_events_and_schemes() {
        assert_eq!(sounds::canonical_event("Device Connect"), "device-added");
        assert_eq!(sounds::canonical_event("empty_trash"), "trash-empty");
        assert_eq!(sounds::canonical_event("Default Beep"), "bell");
        assert_eq!(sounds::parse_scheme("NFUA Default").unwrap(), "nfua-default");
        assert_eq!(sounds::parse_scheme("No Sounds").unwrap(), "none");
        assert_eq!(sounds::parse_scheme("custom").unwrap(), "custom");
    }

    #[test]
    fn test_module_loopback_tag_guard() {
        let ours = pa::ModuleInfo {
            index: 10,
            name: "module-loopback".to_string(),
            argument: "source=mic1 sink_input_properties=nfua-sound.listen=mic1".to_string(),
        };
        let foreign = pa::ModuleInfo {
            index: 11,
            name: "module-loopback".to_string(),
            argument: "source=mic1 sink=other".to_string(),
        };
        assert!(pa::is_ours(&ours));
        assert!(!pa::is_ours(&foreign));
        assert_eq!(pa::arg_value(&ours.argument, "source").as_deref(), Some("mic1"));
    }

    #[test]
    fn test_slider_value_mapping() {
        let r = HitRect::new(100, 50, 200, 48);
        assert_eq!(slider_value_from_x(r, 100, 2.0), 0);
        assert_eq!(slider_value_from_x(r, 300, 2.0), 100);
        let mid = slider_value_from_x(r, 200, 2.0);
        assert!((mid - 50).abs() <= 1);
    }

    #[test]
    fn test_main_tab_aliases_and_sink_input() {
        assert_eq!(MainTab::from_str_opt("playback"), Some(MainTab::Playback));
        assert_eq!(MainTab::from_str_opt("output"), Some(MainTab::Playback));
        assert_eq!(MainTab::from_str_opt("recording"), Some(MainTab::Recording));
        assert_eq!(MainTab::from_str_opt("input"), Some(MainTab::Recording));
        assert_eq!(MainTab::from_str_opt("mixer"), Some(MainTab::Mixer));
        assert_eq!(MainTab::from_str_opt("profiles"), Some(MainTab::Profiles));
        assert_eq!(MainTab::from_str_opt("sounds"), Some(MainTab::Sounds));
        assert_eq!(MainTab::from_str_opt("communications"), Some(MainTab::Communications));
        assert!(pa::concerns("Event 'change' on sink-input #42"));
        let si = pa::SinkInput {
            index: 7,
            sink_index: Some(58),
            app_name: "Media Player".to_string(),
            media_name: "Track 1".to_string(),
            binary: "player".to_string(),
            route_key: "player".to_string(),
            mute: false,
            corked: false,
            channels: vec![("front-left".to_string(), 75), ("front-right".to_string(), 80)],
        };
        assert_eq!(si.volume(), 80);
        assert_eq!(si.display_title(), "Media Player");
    }

    /// Two sound cards: an HDMI monitor whose card is switched Off, and a USB speaker set.
    fn qa_snapshot() -> Snapshot {
        let cards = json!([
            {
                "index": 48, "name": "alsa_card.hdmi",
                "properties": {"device.description": "GPU HDMI Controller"},
                "active_profile": "off",
                "profiles": {
                    "off": {"description": "Off", "sinks": 0, "sources": 0, "priority": 0, "available": true},
                    "output:hdmi-stereo": {"description": "Digital Stereo (HDMI) Output", "sinks": 1, "sources": 0, "priority": 5900, "available": true}
                },
                "ports": {
                    "hdmi-output-1": {"description": "HDMI / DisplayPort 2", "type": "HDMI", "availability": "not available", "properties": {}},
                    "hdmi-output-0": {"description": "HDMI / DisplayPort", "type": "HDMI", "availability": "available",
                                      "properties": {"device.product.name": "QA-MONITOR"}}
                }
            },
            {
                "index": 49, "name": "alsa_card.usb",
                "properties": {"device.description": "USB Audio Device"},
                "active_profile": "output:analog-stereo",
                "profiles": {
                    "off": {"description": "Off", "sinks": 0, "sources": 0, "priority": 0, "available": true},
                    "output:analog-stereo": {"description": "Analog Stereo Output", "sinks": 1, "sources": 0, "priority": 6500, "available": true},
                    "input:mono": {"description": "Mono Input", "sinks": 0, "sources": 1, "priority": 1, "available": true}
                },
                "ports": {
                    "analog-output-speaker": {"description": "Speakers", "type": "Speaker", "availability": "availability unknown", "properties": {}},
                    "analog-input-mic": {"description": "Microphone", "type": "Mic", "availability": "availability unknown", "properties": {}}
                }
            }
        ]);
        let sinks = json!([{
            "index": 58, "state": "SUSPENDED", "name": "alsa_output.usb.speakers",
            "description": "USB Audio Device Analog Stereo", "sample_specification": "s16le 2ch 48000Hz",
            "mute": false,
            "volume": {"front-left": {"value": 19661, "value_percent": "30%"}, "front-right": {"value": 19661, "value_percent": "30%"}},
            "properties": {"device.id": "49", "device.name": "alsa_card.usb", "node.nick": "USB Audio Device"},
            "ports": [{"name": "analog-output-speaker", "description": "Speakers", "type": "Speaker", "availability": "availability unknown"}],
            "active_port": "analog-output-speaker", "monitor_source": "alsa_output.usb.speakers.monitor"
        }]);
        let info = json!({"server_name": "QA Server", "default_sink_name": "alsa_output.usb.speakers",
                          "default_source_name": "", "default_sample_specification": "float32le 2ch 48000Hz"});
        pa::snapshot_from(Ok(info), Ok(cards), Ok(sinks), Ok(json!([])), Ok(String::new()), Ok(json!([])))
            .expect("snapshot")
    }

    #[test]
    fn test_disabled_card_row_is_named_after_its_own_jack() {
        let sn = qa_snapshot();
        let dis: Vec<&pa::Device> = sn.playback.iter().filter(|d| d.disabled).collect();
        assert_eq!(dis.len(), 1, "the Off HDMI card gets one disabled playback row");
        let d = dis[0];
        // Not the generic "Speakers" (which the live USB row is also called).
        assert_eq!(d.title(&sn.cards), "QA-MONITOR");
        assert_eq!(d.icon(), "hdmi");
        assert_eq!(d.ports.len(), 1);
        assert_eq!(d.ports[0].name, "hdmi-output-0", "an available jack is preferred");
        // The disabled row never exposes a port to switch to or report as active.
        assert!(d.active_port.is_empty());
        assert!(d.port(None).is_none());
        // The USB card can record too: its disabled input row is named after its mic jack.
        let rec: Vec<&pa::Device> = sn.recording.iter().filter(|d| d.disabled).collect();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].title(&sn.cards), "Microphone");
        assert_eq!(rec[0].icon(), "mic");
        // A card without any recognisable jack keeps the generic name.
        let mut bare = sn.cards["alsa_card.hdmi"].clone();
        bare.ports.clear();
        assert!(pa::card_port_for(&bare, Direction::Playback).is_none());
    }

    #[test]
    fn test_disabled_row_has_exactly_one_enable_button() {
        let _lg = LOCALE_LOCK.lock().unwrap();
        let _lr = LocaleReset(i18n::active_locale());
        let _ = i18n::set_active_locale("en");
        let sn = qa_snapshot();
        let Some(mut text) = TextEngine::new(None) else {
            return; // no font stack on this machine
        };
        let mut icons = SoundIconCache::new();
        let pal = Palette::for_mode(false, "#0078d7");
        let mut surf = ShmSurface::new_offscreen(1520, 1120);
        let state = MainViewState::default();
        let settings = SoundSettings::default();
        let model = SchemeModel { scheme: "none".into(), enabled: true, events: Vec::new(), test_signal: None };
        let layout = render_main_dialog(&mut surf, &mut text, &mut icons, &state, Some(&sn), &settings, &model, false, &pal, 2.0);
        let shown = shown_devices(&sn, Direction::Playback, &settings);
        let row = shown.iter().position(|d| d.disabled).expect("disabled row shown");
        let enables = layout
            .hits
            .iter()
            .filter(|(_, h)| *h == MainHit::CardToggleEnable(Direction::Playback, row))
            .count();
        assert_eq!(enables, 1, "one Enable button (two used to hover and press as one)");
        assert!(
            !layout.hits.iter().any(|(_, h)| *h == MainHit::CardSetDefault(Direction::Playback, row)),
            "a disabled device cannot be made the default"
        );
    }

    #[test]
    fn test_properties_enter_is_ok_and_esc_is_cancel() {
        assert_eq!(props_dialog_key(XK_RETURN, false), PropsKey::Ok);
        assert_eq!(props_dialog_key(XK_KP_ENTER, false), PropsKey::Ok);
        assert_eq!(props_dialog_key(XK_ESCAPE, false), PropsKey::Cancel);
        assert_eq!(props_dialog_key(XK_ESCAPE, true), PropsKey::Cancel);
        // While the level box is edited, Enter only commits the typed level.
        assert_eq!(props_dialog_key(XK_RETURN, true), PropsKey::Other);
        assert_eq!(props_dialog_key(XK_SPACE, false), PropsKey::Other);
    }

    #[test]
    fn test_event_set_to_none_stays_listed() {
        let dir = env::temp_dir().join(format!("nfua-sound-qa-theme-{}", std::process::id()));
        let theme = dir.join("qa-only-theme");
        fs::create_dir_all(theme.join("stereo")).unwrap();
        fs::write(theme.join("index.theme"), "[Sound Theme]\nName=QA Only\nDirectories=stereo\n").unwrap();
        fs::write(theme.join("stereo/alarm-clock-elapsed.oga"), b"x").unwrap();
        fs::write(theme.join("stereo/bell.oga"), b"x").unwrap();
        env::set_var("NFUA_SOUND_DATA_DIR", &dir);

        let mut st = SoundSettings { sound_scheme: "qa-only-theme".into(), ..SoundSettings::default() };
        let before = sounds::read_scheme(&st);
        let alarm = |m: &SchemeModel| m.events.iter().find(|e| e.id == "alarm-clock-elapsed").cloned();
        assert!(alarm(&before).and_then(|e| e.path).is_some(), "theme-only event listed with its file");

        // What "(None)" does: switch to custom on top of the theme, override with "".
        st.sound_base = "qa-only-theme".into();
        st.sound_scheme = "custom".into();
        st.sound_overrides.insert("alarm-clock-elapsed".into(), String::new());
        let after = sounds::read_scheme(&st);
        env::remove_var("NFUA_SOUND_DATA_DIR");
        let _ = fs::remove_dir_all(&dir);

        let a = alarm(&after).expect("a cleared event must stay in the list");
        assert!(a.path.is_none(), "it reads (None)");
        assert_eq!(before.events.len(), after.events.len(), "rows keep their positions");
    }

    // ---- Wave 2 Diamond: idle CPU, chaos / malformed input ----

    #[test]
    fn test_idle_loop_blocks_forever_without_timers() {
        // No players, no timers: poll(-1), zero idle wakeups.
        assert_eq!(idle_poll_timeout(true), -1);
        // Running players need a periodic reap check.
        assert_eq!(idle_poll_timeout(false), 250);
        // A timer deadline turns "forever" into that deadline, and the shorter one wins.
        assert_eq!(merge_timeout(-1, 40), 40);
        assert_eq!(merge_timeout(250, 40), 40);
        assert_eq!(merge_timeout(30, 40), 30);
    }

    #[test]
    fn test_peak_s16le_odd_and_empty_inputs() {
        assert_eq!(pa::peak_s16le(&[]), 0.0);
        // A trailing half sample is ignored, never read out of bounds.
        assert_eq!(pa::peak_s16le(&[0xff]), 0.0);
        let v = pa::peak_s16le(&[0x00, 0x80, 0x01]); // i16::MIN + stray byte
        assert!((v - 1.0).abs() < 1e-4, "i16::MIN clamps to full scale, got {v}");
    }

    #[test]
    fn test_snapshot_from_garbage_never_panics() {
        let garbage = [
            json!(null),
            json!("text"),
            json!(42),
            json!([null, 1, "x", [], {}]),
            json!([{"name": 5, "index": "x", "volume": "loud", "ports": "none", "properties": []}]),
            json!({"unexpected": true}),
        ];
        for g in &garbage {
            let r = pa::snapshot_from(
                Ok(json!({"server_name": "qa", "default_sink_name": 7})),
                Ok(g.clone()),
                Ok(g.clone()),
                Ok(g.clone()),
                Ok("garbage\tline\n\t\t\nnot-a-number\tmodule-x\n".to_string()),
                Ok(g.clone()),
            );
            if let Ok(sn) = r {
                // Whatever survived parsing must still be usable by the UI helpers.
                for d in sn.playback.iter().chain(sn.recording.iter()) {
                    let _ = d.title(&sn.cards);
                    let _ = d.icon();
                    let _ = d.volume();
                }
            }
        }
        // A dead server is an error, not a panic.
        assert!(pa::snapshot_from(
            Err("connection refused".into()),
            Ok(json!([])),
            Ok(json!([])),
            Ok(json!([])),
            Ok(String::new()),
            Ok(json!([])),
        )
        .is_err());
        assert!(pa::snapshot_from(
            Ok(json!("not an object")),
            Ok(json!([])),
            Ok(json!([])),
            Ok(json!([])),
            Ok(String::new()),
            Ok(json!([])),
        )
        .is_err());
    }

    #[test]
    fn test_pactl_text_parsers_on_malformed_input() {
        assert!(pa::modules_short("").is_empty());
        assert!(pa::modules_short("\t\t\n\n").is_empty());
        let m = pa::modules_short("12\tmodule-loopback\n-x\tbad\n7\tmodule-null-sink\targ=\"ü ü\"");
        assert_eq!(m.len(), 2);
        assert_eq!(m[1].argument, "arg=\"ü ü\"");
        // Unterminated quotes / trailing escapes keep what was read.
        assert_eq!(pa::split_shell_words("a 'b c"), vec!["a", "b c"]);
        assert_eq!(pa::split_shell_words("x\\"), vec!["x"]);
        assert!(pa::split_shell_words("   ").is_empty());
        assert_eq!(pa::arg_value("source='a b' sink=c", "source").as_deref(), Some("a b"));
        assert_eq!(pa::arg_value("", "sink"), None);
        // Odd sample specs fall back to the raw text, never panic.
        assert_eq!(pa::format_text(""), "unknown");
        assert_eq!(pa::format_text("s Hz ch"), "s Hz ch");
        assert_eq!(pa::format_text("s99999999999le 2ch 0Hz"), "s99999999999le 2ch 0Hz");
        // Out-of-range raw volumes saturate instead of overflowing.
        let _ = pa::percent(i64::MAX);
        let _ = pa::percent(i64::MIN);
        let vols = pa::channel_volumes(Some(&json!({"front-left": {"value": "x"}, "front-right": 7})));
        assert_eq!(vols.len(), 2);
        assert!(vols.iter().all(|(_, v)| *v == 0));
    }

    #[test]
    fn test_settings_from_hostile_config_values() {
        let raw = json!({
            "theme": "neon",
            "show_disabled": "yes",
            "enable_event_sounds": null,
            "sound_scheme": "",
            "sound_overrides": {"bell": 5, "alarm": "/tmp/a.oga"}
        });
        let st = sounds::settings_from_map(raw.as_object().unwrap());
        let d = SoundSettings::default();
        assert_eq!(st.theme, d.theme, "unknown theme falls back");
        assert_eq!(st.show_disabled, d.show_disabled);
        assert_eq!(st.enable_event_sounds, d.enable_event_sounds);
        assert_eq!(st.sound_scheme, d.sound_scheme);
        assert_eq!(st.sound_overrides.len(), 1, "non-string overrides are dropped");
    }

    #[test]
    fn test_scheme_names_cannot_escape_the_data_dir() {
        for bad in ["..", ".", "../x", "a/b", "a\\b", "x\0y", "", "  "] {
            assert!(sounds::parse_scheme(bad).is_err(), "{bad:?} must be refused");
        }
        assert!(sounds::find_theme("..").is_none());
        assert!(sounds::find_theme(".").is_none());
    }

    #[test]
    fn test_sound_cards_corner_style_and_footer_actions() {
        let _lg = LOCALE_LOCK.lock().unwrap();
        let _lr = LocaleReset(i18n::active_locale());
        let _ = i18n::set_active_locale("en");
        let sn = qa_snapshot();
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = SoundIconCache::new();
        let settings = SoundSettings::default();
        let model = SchemeModel {
            scheme: "none".into(),
            enabled: true,
            events: Vec::new(),
            test_signal: None,
        };
        let state = MainViewState {
            selected_playback: sn.playback.iter().find(|d| d.default).map(pa::Device::key),
            ..Default::default()
        };

        for light in [false, true] {
            for style in [UiStyle::Classic, UiStyle::Modern] {
                let pal = Palette::for_mode_style(light, "#0078d7", style);
                let mut surf = ShmSurface::new_offscreen(1520, 1120);
                let layout = render_main_dialog(
                    &mut surf,
                    &mut text,
                    &mut icons,
                    &state,
                    Some(&sn),
                    &settings,
                    &model,
                    false,
                    &pal,
                    2.0,
                );
                // Top-left pixel of first device card (x=32, y=208 at 200% scale):
                // Classic has sharp 0px corner (card color / border), Modern cuts corner cleanly to canvas.
                let px = |x: i32, y: i32| {
                    let i = ((y as usize) * 1520 + (x as usize)) * 4;
                    let p = surf.pixels();
                    (p[i + 2], p[i + 1], p[i])
                };
                let card_rect = layout
                    .hits
                    .iter()
                    .find_map(|(r, h)| matches!(h, MainHit::DeviceCard(Direction::Playback, 0)).then_some(*r))
                    .expect("card 0 hit rect");
                let tl = px(card_rect.x, card_rect.y);
                if style == UiStyle::Classic {
                    assert_ne!(tl, pal.canvas, "Classic 0px corner must be sharp border/card, not canvas");
                } else {
                    assert_eq!(tl, pal.canvas, "Modern corner (0,0) must blend cleanly to canvas");
                }
                assert!(
                    layout.hits.iter().any(|(_, h)| *h == MainHit::FooterProperties),
                    "FooterProperties hit missing"
                );
                assert!(
                    layout.hits.iter().any(|(_, h)| *h == MainHit::FooterConfigure),
                    "FooterConfigure hit missing"
                );
                assert!(
                    layout.hits.iter().any(|(_, h)| *h == MainHit::CloseBtn),
                    "CloseBtn hit missing"
                );
                assert_eq!(
                    layout.hits.iter().filter(|(_, h)| matches!(h, MainHit::Tab(_))).count(),
                    5
                );
            }
        }
    }

    /// String literals passed to `call(` in `src`, unescaped (`\n`, `\"`, `\\`, `\u{..}`).
    /// With `pairs`, the first two literals of each call.
    fn literal_args(src: &str, call: &str, pairs: bool) -> Vec<(String, Option<String>)> {
        fn lit(rest: &str) -> Option<(String, &str)> {
            let rest = rest.trim_start().strip_prefix('"')?;
            let mut out = String::new();
            let mut it = rest.char_indices();
            while let Some((i, c)) = it.next() {
                match c {
                    '"' => return Some((out, &rest[i + 1..])),
                    '\\' => match it.next()?.1 {
                        'n' => out.push('\n'),
                        'u' => {
                            let tail = &rest[i + 2..];
                            let end = tail.find('}')?;
                            out.push(char::from_u32(u32::from_str_radix(&tail[1..end], 16).ok()?)?);
                            for _ in 0..=end {
                                it.next();
                            }
                        }
                        other => out.push(other),
                    },
                    c => out.push(c),
                }
            }
            None
        }
        let mut found = Vec::new();
        for (pos, _) in src.match_indices(call) {
            let before = src[..pos].chars().next_back();
            if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let Some((a, rest)) = lit(&src[pos + call.len()..]) else { continue };
            let b = if pairs { rest.trim_start().strip_prefix(',').and_then(lit).map(|(b, _)| b) } else { None };
            found.push((a, b));
        }
        found
    }

    const RUSSIAN_ONLY: [char; 8] = ['\u{44b}', '\u{44d}', '\u{451}', '\u{44a}', '\u{42b}', '\u{42d}', '\u{401}', '\u{42a}'];
    const SOURCES: [(&str, &str); 6] = [
        ("lib.rs", include_str!("lib.rs")),
        ("ui.rs", include_str!("ui.rs")),
        ("micfx.rs", include_str!("micfx.rs")),
        ("routing.rs", include_str!("routing.rs")),
        ("pa.rs", include_str!("pa.rs")),
        ("sounds.rs", include_str!("sounds.rs")),
    ];

    #[test]
    fn test_every_ui_literal_has_ukrainian() {
        let _lg = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _lr = LocaleReset(i18n::active_locale());
        i18n::set_active_locale("uk").unwrap();
        // Key names, the same in every language.
        let same = ["1 \u{2013} 5 / Ctrl+Tab", "F1 / Esc"];
        let mut checked = 0;
        for (file, src) in SOURCES {
            // Only the program's own text, not the tests.
            let src = src.split("\n#[cfg(test)]\nmod tests {").next().unwrap_or(src);
            for (en, _) in literal_args(src, "tr_sound(", false) {
                checked += 1;
                if !same.contains(&en.as_str()) {
                    assert_ne!(tr_sound(&en), en.as_str(), "{file}: tr_sound({en:?}) has no Ukrainian");
                }
            }
            for (en, _) in literal_args(src, "i18n::tr(", false) {
                checked += 1;
                assert_ne!(i18n::tr_dyn_locale("uk", &en), en.as_str(), "{file}: tr({en:?}) has no Ukrainian");
            }
            for (en, uk) in literal_args(src, "tr_tpl(", true) {
                checked += 1;
                let uk = uk.unwrap_or_else(|| panic!("{file}: tr_tpl({en:?}) without a Ukrainian text"));
                assert!(uk.chars().any(|c| ('\u{400}'..='\u{4ff}').contains(&c)), "{file}: {en:?} -> {uk:?}");
                // Placeholders stay identical.
                for ph in ["{0}", "{1}", "{2}"] {
                    assert_eq!(en.contains(ph), uk.contains(ph), "{file}: {en:?} -> {uk:?}");
                }
            }
        }
        assert!(checked > 100, "the scan found only {checked} literals");
        for m in [crate::micfx::Mode::Gate, crate::micfx::Mode::Suppression] {
            assert_eq!(tr_sound(m.device_description()), m.device_label("uk"));
        }
        assert_eq!(crate::ui::tr_err_detail("pactl is not installed"), "pactl не встановлено");
        assert_eq!(
            crate::ui::tr_err_detail("the sound server does not answer (Connection refused)"),
            "звуковий сервер не відповідає (Connection refused)"
        );
        assert_eq!(
            tr_action_err("change volume", "no such stream"),
            "Не вдалося змінити гучність: такого потоку немає"
        );
    }

    #[test]
    fn test_no_russian_letters_anywhere_in_the_sources() {
        for (file, src) in SOURCES {
            for (n, line) in src.lines().enumerate() {
                assert!(!line.chars().any(|c| RUSSIAN_ONLY.contains(&c)), "{file}:{}: {line}", n + 1);
            }
        }
    }

    #[test]
    fn test_i18n_ukrainian_render_all_tabs_and_props() {
        let _lg = LOCALE_LOCK.lock().unwrap();
        let _lr = LocaleReset(i18n::active_locale());
        i18n::set_active_locale("uk").unwrap();

        assert_eq!(tr_sound("Sound — Audio Center"), "Звук — Аудіоцентр");
        assert_eq!(tr_props_title("Speakers"), "Динаміки — Властивості");

        let sn = qa_snapshot();
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = SoundIconCache::new();
        let settings = SoundSettings::default();
        let model = sounds::read_scheme(&settings);
        let pal = Palette::for_mode_style(false, "#0078d7", UiStyle::Modern);
        let mut surf = ShmSurface::new_offscreen(1520, 1120);

        for tab in [
            MainTab::Playback,
            MainTab::Recording,
            MainTab::Mixer,
            MainTab::Profiles,
            MainTab::Sounds,
            MainTab::Communications,
        ] {
            let state = MainViewState {
                tab,
                ..Default::default()
            };
            let layout = render_main_dialog(
                &mut surf,
                &mut text,
                &mut icons,
                &state,
                Some(&sn),
                &settings,
                &model,
                true,
                &pal,
                2.0,
            );
            assert_eq!(
                layout.hits.iter().filter(|(_, h)| matches!(h, MainHit::Tab(_))).count(),
                5
            );
            assert!(layout.hits.iter().any(|(_, h)| *h == MainHit::CloseBtn));
            assert!(layout.hits.iter().any(|(_, h)| *h == MainHit::RefreshBtn));
        }

        let about_state = MainViewState {
            show_about: true,
            ..Default::default()
        };
        let al = render_main_dialog(
            &mut surf,
            &mut text,
            &mut icons,
            &about_state,
            Some(&sn),
            &settings,
            &model,
            true,
            &pal,
            2.0,
        );
        assert!(al.hits.iter().any(|(_, h)| *h == MainHit::AboutOk));

        let dev = sn.playback.first().expect("playback dev");
        let mut psurf = ShmSurface::new_offscreen(1000, 1000);
        for ptab in [PropsTab::General, PropsTab::Levels, PropsTab::Advanced, PropsTab::Listen] {
            let mut ps = PropsState::from_device(dev, &sn);
            ps.tab = ptab;
            ps.balance_open = ptab == PropsTab::Levels;
            let pl = render_props_dialog(
                &mut psurf,
                &mut text,
                &mut icons,
                &ps,
                Some(dev),
                Some(&sn),
                true,
                &pal,
                2.0,
            );
            assert!(pl.hits.iter().any(|(_, h)| *h == PropsHit::OkBtn));
            assert!(pl.hits.iter().any(|(_, h)| *h == PropsHit::CancelBtn));
            assert!(pl.hits.iter().any(|(_, h)| *h == PropsHit::ApplyBtn));
        }
    }

    #[test]
    fn test_unix_socket_enforces_0600_refuses_symlink_and_checks_peercred() {
        let dir = env::temp_dir().join(format!("nfua-sound-sock-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sock = dir.join("sound.sock");
        let l = bind_private_unix_listener(&sock).expect("bind");
        let mode = fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let client = UnixStream::connect(&sock).unwrap();
        let (server_stream, _) = l.accept().unwrap();
        assert!(ipc_peer_uid_ok(&server_stream));
        drop(client);
        drop(server_stream);
        drop(l);
        let _ = fs::remove_file(&sock);

        let decoy = dir.join("decoy");
        fs::write(&decoy, "x").unwrap();
        std::os::unix::fs::symlink(&decoy, &sock).unwrap();
        assert!(bind_private_unix_listener(&sock).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_tab_state() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = SoundIconCache::new();
        let pal = Palette::for_mode_style(true, "#0067c0", UiStyle::Modern);
        let settings = SoundSettings::default();
        let scheme = sounds::read_scheme(&settings);
        let mut state = MainViewState {
            tab: MainTab::Recording,
            ..Default::default()
        };
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            icons.clear();
            let w = ((MAIN_DEFAULT_W as f32) * ch.new).round() as u32;
            let h = ((MAIN_DEFAULT_H as f32) * ch.new).round() as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            let lay = render_main_dialog(
                &mut surf,
                &mut text,
                &mut icons,
                &state,
                None,
                &settings,
                &scheme,
                true,
                &pal,
                ch.new,
            );
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert!(!lay.hits.is_empty());
            assert_eq!(state.tab, MainTab::Recording);
        }
        state.tab = MainTab::Playback;
        let src = include_str!("lib.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, root, main_win, scale)"));
        assert!(code.contains("self.main_win_scale.on_event(&self.conn, &ev)"));
    }
}
