//! `nfua-sessiond`: session supervisor, XSETTINGS manager and global hotkey daemon.
//!
//! One thread, one `poll(2)` loop over the X11 connection, the IPC socket, `inotify` and a
//! signal pipe. It sleeps until something happens.

pub mod accessx;
pub mod config;
pub mod hotkeys;
pub mod inputprefs;
pub mod keyboard;
pub mod keyrepeat;
pub mod keysyms;
pub mod mimelock;
pub mod rawkeys;
pub mod supervisor;
pub mod xsettings;

use std::env;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, LineServer};
use nfua_common_rs::{cli, config as store, lockwatch, paths, themes_gallery};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xinput::KeyEventFlags;
use x11rb::protocol::xproto::{AtomEnum, ChangeWindowAttributesAux, ConnectionExt, EventMask, Mapping};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use config::{SessionConfig, APP};
use hotkeys::{Binding, HotkeyEngine};
use inputprefs::InputPrefs;
use keyboard::{KeyboardConfig, LayoutSwitcher, LiveNames, XkbLiveState};
use keyrepeat::RepeatConn;
use mimelock::MimeLock;
use supervisor::{Exit, Supervisor};
use xsettings::{Sources, XSettingsServer};

type AnyError = Box<dyn std::error::Error>;

pub(crate) fn log(msg: &str) {
    eprintln!("{APP}: {msg}");
}

const HELP: &str = "\
nfua-sessiond: session supervisor, XSETTINGS server and global hotkeys

  --start [--replace]          run the session (window manager, shell, autostart)
  --xsettings-only [--replace] only publish XSETTINGS and RESOURCE_MANAGER
  --status                     state as JSON
  --logout                     end the session
  --reboot | --poweroff        end the session, then restart or turn off the PC
  --reload                     read settings and hotkeys again
  --reload-xsettings | --reload-hotkeys
  --reload-keyboard            set the keyboard layouts of keyboard.json again
  --restart-service NAME       start a session service again (also one that gave up)
  --import-shortcuts FILE      add the hotkeys of an old shortcut file (XML)
  --get KEY | --set KEY VALUE | --keys [--json]
  --version | --help";

// ------------------------------------------------------------------------------ signals

static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(sig: libc::c_int) {
    // SAFETY: only async-signal-safe calls; errno is put back for the interrupted code.
    unsafe {
        let errno = *libc::__errno_location();
        let byte = sig as u8;
        libc::write(SIGNAL_FD.load(Ordering::Relaxed), (&raw const byte).cast(), 1);
        *libc::__errno_location() = errno;
    }
}

/// Turn SIGCHLD and the ending signals into bytes on a pipe; returns its read end.
fn install_signals() -> io::Result<RawFd> {
    let mut fds = [0; 2];
    // SAFETY: valid array for pipe2; the handler only touches the write end.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) != 0 {
            return Err(io::Error::last_os_error());
        }
        SIGNAL_FD.store(fds[1], Ordering::Relaxed);
        for sig in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            act.sa_flags = libc::SA_RESTART | if sig == libc::SIGCHLD { libc::SA_NOCLDSTOP } else { 0 };
            if libc::sigaction(sig, &act, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(fds[0])
}

fn drain_signals(fd: RawFd) -> Vec<i32> {
    let mut buf = [0u8; 64];
    let mut out = Vec::new();
    loop {
        // SAFETY: reads into a valid buffer from our own non-blocking pipe.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            return out;
        }
        out.extend(buf[..n as usize].iter().map(|&b| i32::from(b)));
    }
}

// ------------------------------------------------------------------------------ file watch

/// [`FileWatcher`] that starts over when one of its folders was replaced and then reports every
/// file, so a swapped configuration folder is always read again as a whole.
struct Watch {
    files: Vec<PathBuf>,
    inner: FileWatcher,
    folders: Vec<Option<u64>>,
}

impl Watch {
    fn new(files: Vec<PathBuf>) -> io::Result<Self> {
        let inner = FileWatcher::new(&files)?;
        let folders = Self::inodes(&files);
        Ok(Self { files, inner, folders })
    }

    fn inodes(files: &[PathBuf]) -> Vec<Option<u64>> {
        files
            .iter()
            .map(|f| f.parent().and_then(|d| d.metadata().ok()).map(|m| m.ino()))
            .collect()
    }

    fn changes(&mut self) -> Vec<PathBuf> {
        let hits = self.inner.drain_changes();
        let now = Self::inodes(&self.files);
        if now != self.folders {
            match Self::new(self.files.clone()) {
                Ok(fresh) => *self = fresh,
                // Out of watches: the new folders count as seen anyway, or every later wake-up
                // (each raw key press, too) would read all files again.
                Err(_) => self.folders = now,
            }
            return self.files.clone();
        }
        hits
    }
}

// ------------------------------------------------------------------------------ the daemon

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    Logout,
    Reboot,
    Poweroff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Session,
    XSettingsOnly,
}

struct Daemon {
    mode: Mode,
    cfg: SessionConfig,
    raw_cfg: Map<String, Value>,
    conn: RustConnection,
    root: u32,
    xs: Option<XSettingsServer>,
    keys: Option<HotkeyEngine>,
    sup: Supervisor,
    hotkey_error: Option<String>,
    /// A hotkey list from the file (or its recovery) is grabbed. Until then a broken file is
    /// moved aside and the defaults are used; afterwards the working keys stay while it is broken.
    hotkeys_live: bool,
    /// The input settings in force.
    input: InputPrefs,
    watching_devices: bool,
    mime_lock: MimeLock,
    wm_check: u32,
    /// Selection `_NFUA_SESSION_RAW_HOOKS` owned while XI2 raw hooks are active, plus
    /// root property `_NFUA_WM_RAW_SUPER_DELEGATED` set by `nfua-wm` when it suspends raw keys.
    raw_hooks_sel: u32,
    raw_super_delegated: u32,
    raw_hooks_win: Option<u32>,
    /// Root PropertyNotify is selected so `_NET_SUPPORTING_WM_CHECK` wakes the loop at once.
    watching_root: bool,
    /// `dbus-update-activation-environment`, running beside the window manager's start.
    activation: ActivationSync,
    ending: Option<Ending>,
    x_gone: bool,
    /// `keyboard.json` (defaults when missing).
    keyboard: KeyboardConfig,
    /// What `setxkbmap` was last run with successfully.
    keyboard_applied: Option<KeyboardConfig>,
    keyboard_error: Option<String>,
    switcher: LayoutSwitcher,
    /// When a freshly plugged keyboard gets the layouts (a short pause lets it settle).
    keyboard_due: Option<Instant>,
    /// `setxkbmap` running beside the loop for a plugged keyboard or a changed `keyboard.json`.
    keyboard_job: Option<KeyboardJob>,
    /// The layouts changed again while the job ran: set them once more afterwards.
    keyboard_again: bool,
    /// `nfua-keybinder --apply-remaps`, which loads the key remaps `setxkbmap` drops.
    remaps_pid: Option<i32>,
    remaps_again: bool,
    /// Session lock state, kept up to date by a listener thread (no D-Bus call per hotkey).
    lock: Option<lockwatch::LockWatchListener>,
    /// Connection the key repeat is set over.
    repeat: RepeatConn,
    /// `systemctl reboot` / `poweroff`, asked for once the programs are gone.
    power_job: Option<(i32, Instant)>,
    power_asked: bool,
    power_code: i32,
}

/// Pause between a plugged keyboard and setting its layouts.
const PLUG_SETTLE: Duration = Duration::from_millis(300);
/// Longest wait for the restart / power-off request, which may show a password prompt.
const POWER_WAIT: Duration = Duration::from_secs(120);
/// Kept through the first step of a restart or power-off: the request may need its prompt.
const POWER_HOLD: &[&str] = &["nfua-polkit-agent"];

/// A `setxkbmap` run that the loop waits for without blocking.
struct KeyboardJob {
    pid: i32,
    deadline: Instant,
    killed: bool,
    /// Layout group and Num Lock from before, put back afterwards.
    saved: Option<XkbLiveState>,
    cfg: KeyboardConfig,
}

impl Daemon {
    fn load_config(&mut self) {
        match store::read_checked(&config::config_file()) {
            Ok(raw) => {
                self.cfg = SessionConfig::from_map(&raw);
                self.raw_cfg = raw;
            }
            Err(why) => log(&format!("kept the old settings: {why}")),
        }
    }

    /// Bring the keyboard repeat in line with the settings. Keyboards that come later start with their
    /// own values, so this also runs when the keyboard mapping changes.
    fn apply_key_repeat(&mut self) {
        if self.mode == Mode::Session && !self.x_gone {
            if let Err(e) = self.repeat.apply(self.cfg.key_repeat()) {
                log(&format!("key repeat: {e}"));
            }
        }
    }

    /// Bring mouse, touchpad and accessibility keys in line with the settings when those changed. What
    /// the user switches elsewhere (five times Shift) stays until then.
    fn apply_input(&mut self) {
        let want = InputPrefs::from_config(&self.cfg);
        if self.mode != Mode::Session || want == self.input {
            return;
        }
        if want.keys != self.input.keys {
            if let Err(e) = want.apply_keys() {
                log(&format!("accessibility keys: {e}"));
            }
        }
        self.input = want;
        self.apply_pointers();
        if want.has_pointer() {
            self.watch_devices();
        }
    }

    fn apply_pointers(&self) {
        if let Err(e) = self.input.apply_pointers() {
            log(&format!("mouse settings: {e}"));
        }
    }

    /// Read `keyboard.json` again. A broken file keeps the layouts in force.
    fn load_keyboard(&mut self) {
        match keyboard::load(&config::keyboard_file()) {
            Ok(c) => {
                self.keyboard = c.unwrap_or_default();
                self.keyboard_error = None;
            }
            Err(why) => {
                log(&format!("keyboard: kept the old layouts: {why}"));
                self.keyboard_error = Some(why);
            }
        }
    }

    /// Set Num Lock via XKB latch_lock_state when `"numlock"` is explicitly `"on"` or `"off"`.
    fn apply_numlock(&mut self) {
        if self.mode != Mode::Session || self.x_gone {
            return;
        }
        if let Some(on) = self.cfg.numlock() {
            if let Err(e) = self.switcher.apply_xkb_state(None, Some(on)) {
                log(&format!("numlock: {e}"));
            }
        }
    }

    /// Set the layouts of `keyboard.json` with `setxkbmap` (`force`: even when they were set already),
    /// then bring the key repeat and the layout switcher in line while preserving active layout group & Num Lock.
    fn apply_keyboard(&mut self, force: bool) -> Result<bool, String> {
        if self.mode != Mode::Session || self.x_gone {
            return Ok(false);
        }
        self.keyboard_due = None;
        if self.keyboard_job.is_some() {
            // The running job may set older layouts: these are set again once it is over.
            self.keyboard_again = true;
        }
        let mut result = Ok(false);
        if force || self.keyboard_applied.as_ref() != Some(&self.keyboard) {
            let live = LiveNames::read(&self.conn, self.root);
            let saved = if self.keyboard.layouts.is_empty() {
                None
            } else {
                self.switcher.read_xkb_state()
            };
            result = keyboard::apply(&self.keyboard, &live);
            match &result {
                Ok(true) => {
                    self.keyboard_applied = Some(self.keyboard.clone());
                    self.after_setxkbmap(saved);
                }
                Ok(false) => self.keyboard_applied = Some(self.keyboard.clone()),
                Err(e) => log(&format!("keyboard: {e}")),
            }
            if !self.keyboard.layouts.is_empty() {
                self.watch_devices();
            }
        }
        self.update_switcher();
        result
    }

    /// After a successful `setxkbmap`: it may reset the repeat of the core keyboard, clear the
    /// layout group and Num Lock, and it always drops the key remaps of `nfua-keybinder`.
    fn after_setxkbmap(&mut self, saved: Option<XkbLiveState>) {
        self.apply_key_repeat();
        let want_group = saved.map(|s| s.group);
        let want_numlock = self.cfg.numlock().or_else(|| saved.map(|s| s.numlock));
        if let Err(e) = self.switcher.apply_xkb_state(want_group, want_numlock) {
            log(&format!("keyboard state: {e}"));
        }
        self.reapply_remaps(Instant::now());
    }

    /// Start `setxkbmap` for the layouts of `keyboard.json` beside the loop (a plugged keyboard, a
    /// changed file); the hotkeys keep working while it runs. `force`: even when they are set.
    fn start_keyboard_job(&mut self, force: bool, now: Instant) {
        if self.mode != Mode::Session || self.x_gone || self.sup.stopping() {
            return;
        }
        self.keyboard_due = None;
        if self.keyboard_job.is_some() {
            self.keyboard_again = true;
            return;
        }
        if !force && self.keyboard_applied.as_ref() == Some(&self.keyboard) {
            self.update_switcher();
            return;
        }
        let live = LiveNames::read(&self.conn, self.root);
        let Some(args) = keyboard::setxkbmap_args(&self.keyboard, &live) else {
            // No layouts in the file: XKB stays as it is, only the remaps come back.
            self.keyboard_applied = Some(self.keyboard.clone());
            self.update_switcher();
            if force {
                self.reapply_remaps(now);
            }
            return;
        };
        let saved = self.switcher.read_xkb_state();
        match keyboard::spawn_setxkbmap(&args) {
            Ok(pid) => {
                self.keyboard_job = Some(KeyboardJob {
                    pid,
                    deadline: now + keyboard::SETXKBMAP_WAIT,
                    killed: false,
                    saved,
                    cfg: self.keyboard.clone(),
                });
            }
            Err(e) => {
                log(&format!("keyboard: setxkbmap: {e}"));
                self.keyboard_error = Some(format!("setxkbmap: {e}"));
            }
        }
    }

    /// The `setxkbmap` job ended.
    fn finish_keyboard_job(&mut self, exit: Exit, now: Instant) {
        let Some(job) = self.keyboard_job.take() else { return };
        if exit == Exit::Code(0) {
            self.keyboard_applied = Some(job.cfg);
            self.keyboard_error = None;
            if !self.x_gone {
                self.after_setxkbmap(job.saved);
            }
        } else {
            let why = if job.killed { "took too long".to_string() } else { format!("{exit:?}") };
            log(&format!("keyboard: setxkbmap: {why}"));
            self.keyboard_error = Some(format!("setxkbmap: {why}"));
        }
        if !self.keyboard.layouts.is_empty() {
            self.watch_devices();
        }
        self.update_switcher();
        if std::mem::take(&mut self.keyboard_again) {
            self.keyboard_due = Some(now);
        }
    }

    /// Load the key remaps of `nfua-keybinder` again (Caps Lock as Menu and the like), which every
    /// `setxkbmap` and every newly plugged keyboard drops. Runs beside the loop, bounded in time.
    fn reapply_remaps(&mut self, now: Instant) {
        if self.mode != Mode::Session || self.x_gone || self.sup.stopping() {
            return;
        }
        if !keyboard::has_keybinder_remaps(&keyboard::keybinder_remaps_file()) {
            return;
        }
        if self.remaps_pid.is_some_and(|p| self.sup.app_running(p)) {
            self.remaps_again = true;
            return;
        }
        let argv = ["nfua-keybinder", "--apply-remaps"].map(String::from);
        match self.sup.run_app_bounded(&argv, keyboard::REMAPS_WAIT, now) {
            Ok(pid) => self.remaps_pid = Some(pid),
            Err(e) => {
                log(&format!("key remaps: {e}"));
                self.remaps_pid = None;
            }
        }
        self.remaps_again = false;
    }

    /// Turn the release switcher on or off for what the file and the X server say now.
    fn update_switcher(&mut self) {
        if self.mode != Mode::Session || self.x_gone {
            return;
        }
        let live = LiveNames::read(&self.conn, self.root);
        let pair = keyboard::switcher_pair(&self.keyboard, &live);
        let was = self.switcher.active();
        self.switcher.set_mode(pair);
        if pair.is_some() && !was {
            if let Err(e) = self.switcher.refresh_codes(&self.conn) {
                log(&format!("layout switch: reading the modifier keys: {e}"));
            }
        }
        let on = pair.is_some();
        if let Some(e) = &mut self.keys {
            if !e.watch_layout_switch(&self.conn, on) && on {
                log("layout switch: the X server sends no raw key events (XInput 2.1 needed)");
                self.switcher.set_mode(None);
            }
        }
        self.sync_raw_button_mask();
    }

    fn sync_raw_button_mask(&mut self) {
        let armed = self.switcher.trigger_held()
            || self.keys.as_ref().is_some_and(HotkeyEngine::super_tap_armed);
        if let Some(e) = &mut self.keys {
            e.set_raw_button_armed(&self.conn, armed);
        }
        self.sync_raw_hooks_selection();
    }

    /// Claim `_NFUA_SESSION_RAW_HOOKS` while XI2 raw keys are selected so `nfua-wm` can suspend
    /// its duplicate raw key watcher during fullscreen games without losing Super or Ctrl+Alt+Del.
    fn sync_raw_hooks_selection(&mut self) {
        if self.mode != Mode::Session || self.x_gone {
            return;
        }
        let want = self.keys.as_ref().is_some_and(HotkeyEngine::raw_selected);
        match (want, self.raw_hooks_win) {
            (true, None) => {
                if let Ok(win) = self.conn.generate_id() {
                    let aux = x11rb::protocol::xproto::CreateWindowAux::new();
                    if self
                        .conn
                        .create_window(
                            0,
                            win,
                            self.root,
                            -10,
                            -10,
                            1,
                            1,
                            0,
                            x11rb::protocol::xproto::WindowClass::INPUT_ONLY,
                            0,
                            &aux,
                        )
                        .is_ok()
                        && self.conn.set_selection_owner(win, self.raw_hooks_sel, x11rb::CURRENT_TIME).is_ok()
                    {
                        let _ = self.conn.flush();
                        self.raw_hooks_win = Some(win);
                    }
                }
            }
            (false, Some(win)) => {
                let _ = self.conn.set_selection_owner(x11rb::NONE, self.raw_hooks_sel, x11rb::CURRENT_TIME);
                let _ = self.conn.destroy_window(win);
                let _ = self.conn.flush();
                self.raw_hooks_win = None;
            }
            _ => {}
        }
    }

    fn wm_delegated_super_tap(&self) -> bool {
        self.conn
            .get_property(
                false,
                self.root,
                self.raw_super_delegated,
                x11rb::protocol::xproto::AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32()?.next())
            == Some(1)
    }

    fn reload_keyboard(&mut self) -> Result<String, String> {
        self.load_keyboard();
        let applied = self.apply_keyboard(true)?;
        let what = if applied { "layouts set" } else { "layouts left as they are" };
        let sw = if self.switcher.active() { self.keyboard.switch.as_str() } else { "off" };
        Ok(format!("{what}; release switch: {sw}"))
    }

    fn watch_devices(&mut self) {
        if self.watching_devices || self.x_gone {
            return;
        }
        match inputprefs::watch_devices(&self.conn, self.root) {
            Ok(()) => self.watching_devices = true,
            Err(e) => log(&format!("watching for new devices: {e}")),
        }
    }

    /// Put locked default applications back when the pause after a change is over.
    fn tick_mime_lock(&mut self, now: Instant) {
        match self.mime_lock.tick(now) {
            Ok(None) => {}
            Ok(Some(done)) => {
                log(&format!("default applications restored: {}", done.types.join(", ")));
                if done.notify && !self.sup.stopping() {
                    self.tell_restored(done.types.len());
                }
            }
            Err(e) => log(&format!("default applications: {e}")),
        }
    }

    fn tell_restored(&mut self, n: usize) {
        if paths::in_automation() && !paths::in_test() {
            return;
        }
        let body = format!(
            "Another program changed {n} file type{}. Your choice was put back. \
             To allow such changes, turn off Lock Default Apps in Settings.",
            if n == 1 { "" } else { "s" }
        );
        let argv = ["notify-send", "-a", "Settings", "Default apps restored", &body].map(String::from);
        if let Err(e) = self.sup.run_app(&argv) {
            log(&format!("notify-send: {e}"));
        }
    }

    fn reload_xsettings(&mut self) -> Result<bool, String> {
        match &mut self.xs {
            Some(xs) => xs.reload(&self.conn, &self.cfg).map_err(|e| e.to_string()),
            None => Ok(false),
        }
    }

    fn reload_hotkeys(&mut self) -> Result<usize, String> {
        let Some(engine) = &mut self.keys else { return Ok(0) };
        let mut notice = None;
        let list = if self.cfg.flag("hotkeys") {
            let (file, skel) = (config::hotkeys_file(), Path::new(hotkeys::SKEL_HOTKEYS));
            let read = hotkeys::read_for_use(&file, skel);
            match read.problem {
                None => read.list,
                Some(why) if self.hotkeys_live => {
                    // Keys are grabbed already: they stay while the file is broken (a save may be
                    // half-written right now); the file is recovered at the next start.
                    self.hotkey_error = Some(why.clone());
                    return Err(why);
                }
                Some(_) => {
                    // Nothing grabbed yet: never run a session without its keys. The broken
                    // file goes to hotkeys.json.bad and the defaults take its place.
                    let rec = hotkeys::recover_broken(&file, skel);
                    notice = rec.problem;
                    rec.list
                }
            }
        } else {
            Vec::new()
        };
        if let Some(n) = &notice {
            log(&format!("hotkeys: {n}"));
        }
        self.hotkey_error = notice;
        engine
            .set_hotkeys(&self.conn, &list)
            .map_err(|e| e.to_string())?;
        let count = engine.bindings().len();
        self.hotkeys_live = !list.is_empty();
        self.sync_raw_hooks_selection();
        Ok(count)
    }

    fn reload_all(&mut self) -> Result<(), String> {
        self.load_config();
        self.apply_key_repeat();
        self.apply_input();
        self.apply_numlock();
        let a = self.reload_xsettings();
        let b = self.reload_hotkeys();
        let c = if self.mode == Mode::Session { self.reload_keyboard().map(|_| ()) } else { Ok(()) };
        a.map(|_| ())?;
        b.map(|_| ())?;
        c
    }

    fn end(&mut self, how: Ending) -> &'static str {
        if self.ending.is_some() {
            return "OK already ending";
        }
        self.ending = Some(how);
        let hold = if how == Ending::Logout { &[][..] } else { POWER_HOLD };
        self.sup.begin_stop_holding(Instant::now(), hold);
        if let Some(job) = &self.keyboard_job {
            // SAFETY: our own unreaped child.
            unsafe { libc::kill(job.pid, libc::SIGKILL) };
        }
        "OK ending the session"
    }

    /// Handle all X events, including those queued while requests were answered. Returns
    /// `false` when the XSETTINGS role was lost.
    fn drain_x(&mut self) -> bool {
        let mut keep = true;
        loop {
            // Flushing may read events, so it comes before the look at the queue.
            if self.conn.flush().is_err() {
                self.x_gone = true;
                return keep;
            }
            let mut handled = false;
            let mut remap = false;
            let mut plugged = false;
            let mut plugged_keyboard = false;
            loop {
                let ev = match self.conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => {
                        let Some(hit) = self.keys.as_mut().and_then(HotkeyEngine::next_raw) else { break };
                        let job = hit.map(Binding::job);
                        self.run_hotkey(job);
                        continue;
                    }
                    Err(_) => {
                        self.x_gone = true;
                        return keep;
                    }
                };
                handled = true;
                if self.xs.as_ref().is_some_and(|x| x.lost_to(&ev)) {
                    keep = false;
                    continue;
                }
                match ev {
                    Event::KeyPress(k) => {
                        // While one of our own grabs is active the server sends core events instead of raw
                        // ones; the switcher ignores a key it has seen already.
                        self.switcher.on_press(&self.conn, u32::from(k.detail), k.time);
                        let job = self.keys.as_mut().and_then(|e| e.on_press(&k)).map(Binding::job);
                        self.run_hotkey(job);
                        self.sync_raw_button_mask();
                    }
                    Event::XinputRawKeyPress(k) => {
                        self.switcher.on_press(&self.conn, k.detail, k.time);
                        if let Some(e) = &mut self.keys {
                            let repeat = u32::from(k.flags) & u32::from(KeyEventFlags::KEY_REPEAT) != 0;
                            e.on_raw(&self.conn, k.detail, k.time, repeat);
                        }
                        self.sync_raw_button_mask();
                    }
                    Event::XinputRawKeyRelease(k) => {
                        if let Err(e) = self.switcher.on_release(k.detail) {
                            log(&format!("layout switch: {e}"));
                        }
                        let super_tap = self.keys.as_mut().is_some_and(|e| e.on_raw_release(k.detail, k.time));
                        self.sync_raw_button_mask();
                        if super_tap && self.wm_delegated_super_tap() {
                            self.run_hotkey(Some((
                                "Super".into(),
                                vec!["nfua-startmenu".into(), "--toggle".into()],
                            )));
                        }
                    }
                    Event::XinputRawButtonPress(_) => {
                        self.switcher.on_button();
                        if let Some(e) = &mut self.keys {
                            e.on_raw_button();
                        }
                        self.sync_raw_button_mask();
                    }
                    Event::KeyRelease(k) => {
                        if let Err(e) = self.switcher.on_release(u32::from(k.detail)) {
                            log(&format!("layout switch: {e}"));
                        }
                        if let Some(e) = &mut self.keys {
                            e.on_release(&k);
                        }
                        self.sync_raw_button_mask();
                    }
                    Event::XinputHierarchy(h) => {
                        plugged |= inputprefs::device_added(&h);
                        plugged_keyboard |= inputprefs::keyboard_added(&h);
                    }
                    Event::MappingNotify(m) => remap |= m.request != Mapping::POINTER,
                    _ => {}
                }
            }
            if remap {
                self.apply_key_repeat();
            }
            if plugged {
                self.apply_pointers();
            }
            if plugged_keyboard {
                // Bursts (a keyboard with several interfaces) end in one run, after a short pause.
                self.keyboard_due = Some(Instant::now() + PLUG_SETTLE);
            }
            if remap && self.switcher.active() {
                if let Err(e) = self.switcher.refresh_codes(&self.conn) {
                    log(&format!("layout switch: reading the modifier keys: {e}"));
                }
            }
            if remap && self.mode == Mode::Session {
                // Another program may have set layouts or a grp: option.
                self.update_switcher();
            }
            if let (true, Some(e)) = (remap, &mut self.keys) {
                if let Err(err) = e.on_mapping_change(&self.conn) {
                    log(&format!("grabbing the hotkeys again: {err}"));
                }
            }
            if !handled {
                return keep;
            }
        }
    }

    /// Run a hotkey's command (`accel`, `argv`), the same way for ordinary and raw presses.
    fn run_hotkey(&mut self, job: Option<(String, Vec<String>)>) {
        let Some((accel, argv)) = job else { return };
        if self.sup.stopping() {
            return;
        }
        if !hotkeys::allowed_while_locked(&argv) && self.session_locked() {
            log(&format!("{accel}: not run, the session is locked"));
            return;
        }
        if let Err(e) = self.sup.run_app(&argv) {
            log(&format!("{accel}: {e}"));
        }
    }

    /// The session is locked: a live lock screen marker, or a lock the listener saw on the bus.
    /// Never a D-Bus round trip here; while the bus is unreachable only a lock seen before counts.
    fn session_locked(&self) -> bool {
        match &self.lock {
            Some(l) => l.is_locked_hint(),
            None => lockwatch::has_live_lock_marker(),
        }
    }

    fn files_changed(&mut self, changed: &[PathBuf]) {
        let (mime, changed): (Vec<_>, Vec<_>) =
            changed.iter().cloned().partition(|p| [mimelock::lock_file(), mimelock::mimeapps_file()].contains(p));
        if !mime.is_empty() {
            self.mime_lock.touched(Instant::now());
        }
        if changed.is_empty() {
            return;
        }
        let kbd = config::keyboard_file();
        let (kbd_changed, changed): (Vec<_>, Vec<_>) = changed.into_iter().partition(|p| *p == kbd);
        if !kbd_changed.is_empty() && self.mode == Mode::Session {
            self.load_keyboard();
            self.start_keyboard_job(false, Instant::now());
        }
        if changed.is_empty() {
            return;
        }
        let cfg = changed.contains(&config::config_file());
        let keys = changed.contains(&config::hotkeys_file());
        let was = self.cfg.flag("hotkeys");
        if cfg {
            self.load_config();
            self.apply_key_repeat();
            self.apply_input();
            self.apply_numlock();
        }
        if cfg || changed.len() > usize::from(keys) {
            if let Err(e) = self.reload_xsettings() {
                log(&e);
            }
        }
        if keys || self.cfg.flag("hotkeys") != was {
            if let Err(e) = self.reload_hotkeys() {
                log(&e);
            }
        }
    }

    /// Wake on root property changes while the window manager is awaited, and stop afterwards.
    fn watch_root(&mut self, on: bool) {
        if self.x_gone || self.watching_root == on {
            return;
        }
        let mask = if on { EventMask::PROPERTY_CHANGE } else { EventMask::NO_EVENT };
        let aux = ChangeWindowAttributesAux::new().event_mask(mask);
        if self.conn.change_window_attributes(self.root, &aux).is_ok() {
            self.watching_root = on;
        }
    }

    /// `_NET_SUPPORTING_WM_CHECK` on the root names a window that names itself the same way: a
    /// stale value left by a window manager that died (or any other client) does not count.
    fn wm_ready(&self) -> bool {
        let read = |win: u32| {
            self.conn
                .get_property(false, win, self.wm_check, AtomEnum::WINDOW, 0, 1)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| r.value32().and_then(|mut v| v.next()))
        };
        let on_root = read(self.root);
        wm_check_valid(on_root, on_root.and_then(read))
    }

    fn state(&self) -> Map<String, Value> {
        let xs = self.xs.as_ref().map(|x| {
            let values: Map<String, Value> = x
                .settings()
                .iter()
                .map(|s| {
                    let v = match &s.value {
                        xsettings::SettingValue::Int(i) => json!(i),
                        xsettings::SettingValue::Str(t) => json!(t),
                        xsettings::SettingValue::Color(c) => json!(c),
                    };
                    (s.name.clone(), v)
                })
                .collect();
            json!({"window": x.window(), "serial": x.serial(), "values": values})
        });
        let mut m = Map::new();
        m.insert(
            "mode".into(),
            json!(if self.mode == Mode::Session { "session" } else { "xsettings-only" }),
        );
        m.insert("display".into(), json!(env::var("DISPLAY").unwrap_or_default()));
        m.insert("xsettings".into(), xs.unwrap_or(Value::Null));
        m.insert(
            "hotkeys".into(),
            self.keys.as_ref().map_or(Value::Null, HotkeyEngine::status),
        );
        m.insert("hotkeys_error".into(), json!(self.hotkey_error));
        if self.mode == Mode::Session {
            m.insert(
                "keyboard".into(),
                json!({
                    "file": config::keyboard_file().to_string_lossy(),
                    "layouts": self.keyboard.layouts,
                    "variants": self.keyboard.variants,
                    "switch": self.keyboard.switch,
                    "options": self.keyboard.options,
                    "applied": self.keyboard_applied.is_some(),
                    "release_switch": self.switcher.active(),
                    "switches": self.switcher.switches,
                    "error": self.keyboard_error,
                }),
            );
        }
        m.insert("session".into(), self.sup.status());
        m
    }

    /// Answer one IPC line from the process `peer` (0 when unknown).
    fn command(&mut self, line: &str, peer: u32) -> Option<String> {
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        let verb = verb.trim_start_matches("--").to_ascii_uppercase();
        // Fail-closed automation gate on ALL mutating verbs (only PING/STATUS/GET are read-only).
        if is_mutating_verb(&verb) && !paths::in_test() && ipc::peer_is_automation(peer) {
            log(&format!("{verb} from pid {peer} refused: automation session"));
            return Some("ERR refused: an automation session may not mutate session state".into());
        }
        let done = |r: Result<String, String>| match r {
            Ok(t) => format!("OK {t}"),
            Err(e) => format!("ERR {e}"),
        };
        let session = self.mode == Mode::Session;
        Some(match verb.as_str() {
            "LOGOUT" | "QUIT" => self.end(Ending::Logout).into(),
            "REBOOT" if session => self.end(Ending::Reboot).into(),
            "POWEROFF" if session => self.end(Ending::Poweroff).into(),
            "REBOOT" | "POWEROFF" => "ERR this instance does not run the session".into(),
            "RELOAD" => done(self.reload_all().map(|()| "reloaded".into())),
            "RELOAD-XSETTINGS" => {
                self.load_config();
                done(self.reload_xsettings().map(|c| if c { "changed" } else { "unchanged" }.into()))
            }
            "RELOAD-HOTKEYS" => done(self.reload_hotkeys().map(|n| format!("{n} hotkeys"))),
            "RELOAD-KEYBOARD" if session => done(self.reload_keyboard()),
            "RELOAD-KEYBOARD" => "ERR this instance does not run the session".into(),
            "RESTART-SERVICE" if session => done(self.sup.restart_service(rest.trim(), Instant::now())),
            "RESTART-SERVICE" => "ERR this instance does not run the session".into(),
            "STATUS" | "GET" | "SET" | "SETMANY" | "DO" => {
                let hook = if rest.is_empty() { verb } else { format!("{verb} {rest}") };
                let mut changes = Map::new();
                let state = self.state();
                let raw = self.raw_cfg.clone();
                let reply = cli::serve_hook(
                    &hook,
                    &config::key_table(),
                    || raw.clone(),
                    |k, v| {
                        let one = Map::from_iter([(k.to_string(), v.clone())]);
                        store::merge_write(&config::config_file(), &one, &[], false)?;
                        changes.insert(k.to_string(), v);
                        Ok(())
                    },
                    || state.clone(),
                );
                if !changes.is_empty() {
                    self.files_changed(&[config::config_file()]);
                }
                reply?
            }
            _ => return None,
        })
    }

    /// The files the loop watches.
    fn watched_files(&self) -> Vec<PathBuf> {
        let mut files = Sources::watched_files();
        files.push(config::config_file());
        if self.keys.is_some() {
            files.push(config::hotkeys_file());
        }
        if self.mode == Mode::Session {
            files.push(config::keyboard_file());
            files.extend([mimelock::lock_file(), mimelock::mimeapps_file()]);
        }
        files
    }

    /// A child the loop itself waits for ended. `false`: not one of those.
    fn own_child_ended(&mut self, pid: i32, exit: Exit, now: Instant) -> bool {
        if self.keyboard_job.as_ref().is_some_and(|j| j.pid == pid) {
            self.finish_keyboard_job(exit, now);
            return true;
        }
        if self.power_job.is_some_and(|(p, _)| p == pid) {
            self.power_job = None;
            if exit != Exit::Code(0) {
                log(&format!("the restart / power-off request ended with {exit:?}"));
                self.power_code = 1;
            }
            self.sup.power_done(now);
            return true;
        }
        false
    }

    /// Helpers the loop runs beside itself: deadlines, follow-ups.
    fn tick_jobs(&mut self, now: Instant) {
        if let Some(job) = &mut self.keyboard_job {
            if !job.killed && now >= job.deadline {
                job.killed = true;
                // SAFETY: our own unreaped child.
                unsafe { libc::kill(job.pid, libc::SIGKILL) };
            }
        }
        if self.remaps_again && !self.remaps_pid.is_some_and(|p| self.sup.app_running(p)) {
            self.reapply_remaps(now);
        }
        if let Some((pid, at)) = self.power_job {
            if now >= at {
                log("the restart / power-off request took too long");
                // SAFETY: our own unreaped child.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                self.power_job = None;
                self.power_code = 1;
                self.sup.power_done(now);
            }
        }
    }

    /// Ask for the restart or power-off. The programs are gone by now; the polkit agent and the
    /// window manager still run, so a password prompt (another user signed in) can be answered.
    fn ask_power(&mut self, now: Instant) {
        let verb = match self.ending {
            Some(Ending::Reboot) => "reboot",
            Some(Ending::Poweroff) => "poweroff",
            _ => {
                self.sup.power_done(now);
                return;
            }
        };
        if paths::in_test() || paths::in_automation() {
            // A test or automation session only leaves a note.
            let note = paths::runtime_dir().join("nfua-sessiond.power");
            let _ = std::fs::write(note, format!("{verb}\n"));
            self.sup.power_done(now);
            return;
        }
        match Command::new("systemctl").arg(verb).stdin(Stdio::null()).spawn() {
            Ok(child) => self.power_job = Some((child.id() as i32, now + POWER_WAIT)),
            Err(e) => {
                log(&format!("systemctl {verb}: {e}"));
                self.power_code = 1;
                self.sup.power_done(now);
            }
        }
    }

    /// Run until the session ends. `watch` is `None` when inotify is out of instances: the session
    /// still runs, only edited settings files are not noticed by themselves.
    fn run(&mut self, mut server: Option<LineServer>, signals: RawFd, mut watch: Option<Watch>) {
        if self.mode == Mode::Session {
            self.mime_lock.start(Instant::now());
        }
        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(16);
        let mut ready = PollReady::ALL;
        loop {
            let now = Instant::now();
            if ready.signals {
                for sig in drain_signals(signals) {
                    if sig != libc::SIGCHLD {
                        self.end(Ending::Logout);
                    }
                }
                for (pid, exit) in supervisor::reap_children() {
                    if !self.own_child_ended(pid, exit, now) {
                        self.sup.on_exit(pid, exit, now);
                    }
                }
            }
            let mut x_activity = ready.x11;
            if ready.ipc {
                if let Some(s) = &mut server {
                    s.poll_once(|line, peer| self.command(line, peer));
                    x_activity = true;
                }
            }
            if ready.watch {
                let changed = watch.as_mut().map(Watch::changes).unwrap_or_default();
                if !changed.is_empty() {
                    self.files_changed(&changed);
                    x_activity = true;
                }
            }
            self.tick_mime_lock(now);
            if self.keyboard_due.is_some_and(|at| now >= at) {
                // A keyboard was plugged in: it starts with the server's default layout and keymap.
                self.start_keyboard_job(true, now);
                x_activity = true;
            }
            if let (false, Some(e)) = (self.x_gone, &mut self.keys) {
                if e.retry_deadline().is_some_and(|at| now >= at) {
                    if let Err(err) = e.retry_grabs(&self.conn, now) {
                        log(&format!("grabbing the hotkeys again: {err}"));
                    }
                    x_activity = true;
                }
            }
            self.tick_jobs(now);

            self.sup.set_env_pending(self.activation.pending(now));
            let waiting = self.sup.waiting_for_wm();
            self.watch_root(waiting);
            let wm_ready = waiting && !self.x_gone && self.wm_ready();
            self.sup.tick(now, wm_ready);
            if self.sup.power_due() && !self.power_asked {
                self.power_asked = true;
                self.ask_power(now);
            }
            if waiting && !self.sup.waiting_for_wm() {
                self.watch_root(false);
            }
            if waiting {
                x_activity = true;
            }

            // Last, because everything above may have queued events.
            if x_activity && !self.x_gone && !self.drain_x() {
                log("another XSETTINGS manager took over");
                if self.mode == Mode::XSettingsOnly {
                    // The socket goes first: the new manager binds it once our window is gone.
                    server = None;
                    self.end(Ending::Logout);
                }
                if let Some(xs) = self.xs.take() {
                    xs.release(&self.conn);
                }
            }
            if self.x_gone && self.ending.is_none() {
                log("the display is gone");
                self.end(Ending::Logout);
            }
            if self.ending.is_some() && self.sup.all_gone() && self.power_job.is_none() {
                return;
            }
            ready = self.wait(&mut pfds, &server, watch.as_ref(), signals);
        }
    }

    fn wait(
        &self,
        pfds: &mut Vec<libc::pollfd>,
        server: &Option<LineServer>,
        watch: Option<&Watch>,
        signals: RawFd,
    ) -> PollReady {
        pfds.clear();
        pfds.push(libc::pollfd { fd: signals, events: libc::POLLIN, revents: 0 });
        // A negative fd is skipped by poll(2).
        let watch_fd = watch.map_or(-1, |w| w.inner.as_raw_fd());
        pfds.push(libc::pollfd { fd: watch_fd, events: libc::POLLIN, revents: 0 });
        let x_idx = if !self.x_gone {
            let idx = pfds.len();
            pfds.push(libc::pollfd { fd: self.conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 });
            Some(idx)
        } else {
            None
        };
        let ipc_start = pfds.len();
        if let Some(s) = server {
            pfds.push(libc::pollfd { fd: s.listener_fd(), events: libc::POLLIN, revents: 0 });
            for cfd in s.client_fds_iter() {
                pfds.push(libc::pollfd { fd: cfd, events: libc::POLLIN, revents: 0 });
            }
        }
        let now = Instant::now();
        let due = [
            self.sup.next_deadline(now),
            self.mime_lock.deadline(),
            self.activation.deadline(),
            self.keyboard_due,
            self.keys.as_ref().and_then(HotkeyEngine::retry_deadline),
            self.keyboard_job.as_ref().filter(|j| !j.killed).map(|j| j.deadline),
            self.power_job.map(|(_, at)| at),
        ]
        .into_iter()
        .flatten()
        .min();
        let timeout = due.map_or(-1, |at| {
            let left = at.saturating_duration_since(now);
            // Rounded up, or the last millisecond would be spent spinning.
            left.as_micros().div_ceil(1000).min(3_600_000) as libc::c_int
        });
        // SAFETY: a valid array of pollfd; EINTR simply ends the wait.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
        if rc < 0 {
            return PollReady { signals: true, ..PollReady::default() };
        }
        if rc == 0 {
            return PollReady::default();
        }
        PollReady {
            signals: pfds[0].revents != 0,
            watch: pfds[1].revents != 0,
            x11: x_idx.is_some_and(|i| pfds[i].revents != 0),
            ipc: pfds[ipc_start..].iter().any(|p| p.revents != 0),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct PollReady {
    signals: bool,
    watch: bool,
    x11: bool,
    ipc: bool,
}

impl PollReady {
    const ALL: Self = Self { signals: true, watch: true, x11: true, ipc: true };
}

// ------------------------------------------------------------------------------ IPC peers

/// Returns true for every IPC verb that mutates daemon or session state.
fn is_mutating_verb(verb: &str) -> bool {
    !matches!(verb, "PING" | "STATUS" | "GET")
}

// ------------------------------------------------------------------------------ start-up

/// Automation may only touch private displays (number 100 and up) and never the power state.
fn display_refusal() -> Option<String> {
    let private = ipc::display_id(None).parse::<u32>().is_ok_and(|n| n >= 100);
    (paths::in_automation() && !private)
        .then(|| "refused: an automation session may only use a private display".to_string())
}

fn apply_environment(cfg: &SessionConfig) -> Vec<String> {
    let dir = paths::xdg_base(paths::XdgKind::Config).join("environment.d");
    for (k, v) in supervisor::read_environment_d(&dir, &|n| env::var(n).ok()) {
        env::set_var(k, v);
    }
    let current = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    if current.is_empty() {
        env::set_var("XDG_CURRENT_DESKTOP", cfg.text("desktop_name"));
    }
    if env::var_os("XDG_SESSION_TYPE").is_none() {
        env::set_var("XDG_SESSION_TYPE", "x11");
    }
    env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Longest wait for `dbus-update-activation-environment` before the shell goes on without it.
const ACTIVATION_WAIT: Duration = Duration::from_secs(3);

/// `dbus-update-activation-environment`, run beside the window manager instead of before it.
///
/// It used to block the start of the session for up to three seconds before the window manager
/// was even spawned; now only the shell services (which may start D-Bus services on demand and
/// need the display in that environment) wait for it.
#[derive(Default)]
struct ActivationSync {
    child: Option<Child>,
    deadline: Option<Instant>,
}

impl ActivationSync {
    /// Tell D-Bus and the user's service manager about this display, so services they start on
    /// demand find it. Never done by tests or automation: the bus could be the real one.
    fn start() -> Self {
        if paths::in_test() || paths::in_automation() || env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
            return Self::default();
        }
        let names = ["DISPLAY", "XAUTHORITY", "XDG_CURRENT_DESKTOP", "XDG_SESSION_TYPE", "XDG_SESSION_ID", "PATH"]
            .into_iter()
            .filter(|n| env::var_os(n).is_some());
        let mut cmd = Command::new("dbus-update-activation-environment");
        cmd.arg("--systemd").args(names);
        Self::spawn(cmd, Instant::now() + ACTIVATION_WAIT)
    }

    fn spawn(mut cmd: Command, deadline: Instant) -> Self {
        let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).spawn().ok();
        Self { deadline: child.as_ref().map(|_| deadline), child }
    }

    /// Still running (never blocks). Past the deadline the helper is killed.
    ///
    /// The main loop's `waitpid(-1)` may reap it first; `try_wait` then fails with ECHILD,
    /// which also means it is over.
    fn pending(&mut self, now: Instant) -> bool {
        let Some(child) = &mut self.child else { return false };
        let running = matches!(child.try_wait(), Ok(None));
        if running && self.deadline.is_some_and(|d| now < d) {
            return true;
        }
        if running {
            log("dbus-update-activation-environment took too long; going on without it");
            let _ = child.kill();
            let _ = child.wait();
        }
        self.child = None;
        self.deadline = None;
        false
    }

    /// When the loop must look again at the latest.
    fn deadline(&self) -> Option<Instant> {
        self.child.as_ref().and(self.deadline)
    }
}

/// Wait for a short sign-in helper command up to `limit`, killing it if it hangs.
fn run_with_timeout(mut cmd: Command, limit: Duration) -> Option<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = io::Read::read_to_string(&mut stdout, &mut out);
                }
                return Some(out.trim().to_string());
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn saved_display_mode_file() -> Option<PathBuf> {
    if let Some(p) = env::var_os("NFUA_SETTINGS_DISPLAY_MODE").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(p));
    }
    Some(paths::config_dir("settings").ok()?.join("display-mode.json"))
}

fn settings_binary() -> PathBuf {
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("nfua-settings");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from("nfua-settings")
}

/// Restore the user's kept display resolution, refresh rate and multi-monitor layout at sign-in
/// (`~/.config/nfua/settings/display-mode.json`) before starting the WM and desktop shell.
///
/// When Xorg already started in the saved mode (`/etc/X11/xorg.conf.d/25-nfua-display.conf`, kept by
/// `io.github.nfuaos.Gpu1.ApplyDisplayXorg`), `nfua-settings` only reads `xrandr --current` and exits:
/// no mode switch, so no HDMI re-sync at sign-in, and the call costs a few milliseconds.
fn apply_saved_display_mode() -> String {
    if paths::in_test() || paths::in_automation() {
        return "display mode: skipped in test/automation".into();
    }
    let Some(file) = saved_display_mode_file() else {
        return "display mode: config path unavailable".into();
    };
    if !file.is_file() {
        return "display mode: none saved".into();
    }
    let mut cmd = Command::new(settings_binary());
    cmd.arg("--apply-display-mode");
    match run_with_timeout(cmd, Duration::from_secs(3)) {
        Some(out) if !out.is_empty() => format!("display mode: {out}"),
        Some(_) => "display mode: applied".into(),
        None => "display mode: nfua-settings timed out or missing".into(),
    }
}

/// `_NET_SUPPORTING_WM_CHECK` read from the root window and from the window it names: a window
/// manager is up when both name the same window.
fn wm_check_valid(on_root: Option<u32>, on_child: Option<u32>) -> bool {
    matches!((on_root, on_child), (Some(w), Some(c)) if w != 0 && w == c)
}

/// The session lock listener (system bus: logind; session bus: the lock screen). Not in a test
/// harness unless it names its own bus: tests use lock markers only.
fn lock_listener() -> Option<lockwatch::LockWatchListener> {
    if paths::in_test() && env::var_os("NFUA_LOCKWATCH_SYSTEM_BUS").is_none() {
        return None;
    }
    Some(lockwatch::LockWatchListener::spawn(lockwatch::LockWatchConfig::default(), |_| {}))
}

/// The socket of a manager that is just leaving may linger for a moment.
fn bind_socket(wait: Duration) -> io::Result<Option<LineServer>> {
    let end = Instant::now() + wait;
    loop {
        match LineServer::bind(&config::socket_path())? {
            None if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            other => return Ok(other),
        }
    }
}

fn run_daemon(mode: Mode, replace: bool) -> Result<i32, AnyError> {
    if let Some(why) = display_refusal() {
        return Err(why.into());
    }
    let raw_cfg = store::read_checked(&config::config_file()).unwrap_or_else(|why| {
        log(&format!("using default settings: {why}"));
        Map::new()
    });
    let cfg = SessionConfig::from_map(&raw_cfg);

    let mut server = None;
    if mode == Mode::Session {
        server = bind_socket(Duration::ZERO)?;
        if server.is_none() {
            return Err("already running".into());
        }
    }
    let signals = install_signals()?;
    let (desktops, activation) = if mode == Mode::Session {
        let list = apply_environment(&cfg);
        if let Err(e) = themes_gallery::seed_fresh_install_defaults() {
            log(&format!("fresh-install defaults: {e}"));
        }
        (list, ActivationSync::start())
    } else {
        (Vec::new(), ActivationSync::default())
    };

    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let wm_check_c = conn.intern_atom(false, b"_NET_SUPPORTING_WM_CHECK")?;
    let raw_hooks_sel_c = conn.intern_atom(false, b"_NFUA_SESSION_RAW_HOOKS")?;
    let raw_super_delegated_c = conn.intern_atom(false, b"_NFUA_WM_RAW_SUPER_DELEGATED")?;
    let wm_check = wm_check_c.reply()?.atom;
    let raw_hooks_sel = raw_hooks_sel_c.reply()?.atom;
    let raw_super_delegated = raw_super_delegated_c.reply()?.atom;
    let xs = if mode == Mode::XSettingsOnly || cfg.flag("xsettings") {
        match XSettingsServer::acquire(&conn, screen, replace, &cfg) {
            Ok(x) => Some(x),
            Err(e) if mode == Mode::Session => {
                log(&format!("no XSETTINGS: {e}"));
                None
            }
            Err(e) => return Err(e.to_string().into()),
        }
    } else {
        None
    };
    if mode == Mode::XSettingsOnly {
        server = bind_socket(Duration::from_millis(500))?;
        if server.is_none() {
            log("another instance answers on the socket; this one only serves XSETTINGS");
        }
    }

    let sup = Supervisor::new(&cfg);
    let mut daemon = Daemon {
        mode,
        cfg,
        raw_cfg,
        conn,
        root,
        xs,
        keys: (mode == Mode::Session).then(|| HotkeyEngine::new(root)),
        sup,
        hotkey_error: None,
        hotkeys_live: false,
        input: InputPrefs::default(),
        watching_devices: false,
        mime_lock: MimeLock::default(),
        wm_check,
        raw_hooks_sel,
        raw_super_delegated,
        raw_hooks_win: None,
        watching_root: false,
        activation,
        ending: None,
        x_gone: false,
        keyboard: KeyboardConfig::default(),
        keyboard_applied: None,
        keyboard_error: None,
        switcher: LayoutSwitcher::default(),
        keyboard_due: None,
        keyboard_job: None,
        keyboard_again: false,
        remaps_pid: None,
        remaps_again: false,
        lock: if mode == Mode::Session { lock_listener() } else { None },
        repeat: RepeatConn::default(),
        power_job: None,
        power_asked: false,
        power_code: 0,
    };
    // Before any child starts: a failure here must never leave children without their supervisor.
    let watch = match Watch::new(daemon.watched_files()) {
        Ok(w) => Some(w),
        Err(e) => {
            log(&format!("settings files are not watched (read with --reload): {e}"));
            None
        }
    };
    if mode == Mode::Session {
        let (xml, target) = (config::legacy_shortcuts_xml(), config::hotkeys_file());
        if daemon.cfg.flag("import_legacy_hotkeys") && !target.exists() && xml.exists() {
            match hotkeys::import_into(&xml, &target) {
                Ok(r) => log(&format!("old shortcuts imported: {r}")),
                Err(e) => log(&format!("old shortcuts not imported: {e}")),
            }
        }
        if let Err(e) = daemon.reload_hotkeys() {
            log(&e);
        }
        let (xml, target) = (config::legacy_keyboard_xml(), config::keyboard_file());
        if daemon.cfg.flag("import_legacy_keyboard") {
            match keyboard::migrate(&xml, &target) {
                Ok(Some(c)) => log(&format!("old keyboard layouts imported: {}", c.layouts.join(","))),
                Ok(None) => {}
                Err(e) => log(&format!("old keyboard layouts not imported: {e}")),
            }
        }
        daemon.load_keyboard();
        if let Err(e) = daemon.apply_keyboard(true) {
            log(&e);
        }
        daemon.apply_numlock();
        // Before the explicit switches of apply_input, which may turn some of these on again.
        log(&accessx::sign_in(&daemon.cfg));
        daemon.apply_key_repeat();
        daemon.apply_input();
        // Restore saved display resolution / refresh rate / layout before starting WM & desktop.
        log(&apply_saved_display_mode());
        daemon.sup.adopt_orphans();
        daemon.sup.start(&daemon.cfg, &desktops, Instant::now());
    }
    daemon.run(server, signals, watch);
    Ok(daemon.power_code)
}

// ------------------------------------------------------------------------------ command line

/// Send one line to the running daemon and print the answer.
fn tell(line: &str) -> i32 {
    match ipc::ask(&config::socket_path(), line, Duration::from_secs(5)) {
        AskResult::Reply(r) if r.starts_with("OK") => {
            println!("{}", r[2..].trim());
            0
        }
        AskResult::Reply(r) => {
            log(r.trim_start_matches("ERR "));
            1
        }
        AskResult::NoServer => {
            log("not running");
            1
        }
        AskResult::NoReply => {
            log("no answer");
            1
        }
    }
}

fn import_shortcuts(file: &str) -> i32 {
    // Works without a running daemon; a running one notices the new file by itself.
    match hotkeys::import_into(Path::new(file), &config::hotkeys_file()) {
        Ok(report) => {
            println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
            0
        }
        Err(e) => {
            log(&e);
            1
        }
    }
}

fn real_main(args: &[String]) -> i32 {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if words.contains(&"--help") || words.contains(&"-h") {
        println!("{HELP}");
        return 0;
    }
    if let Some(code) = cli::run_hooks(
        args,
        APP,
        &config::key_table(),
        Some(&config::socket_path()),
        &config::config_file(),
        true,
        Map::new,
        || None,
        &mut io::stdout(),
        &mut io::stderr(),
    ) {
        return code;
    }
    let run = |mode, replace| match run_daemon(mode, replace) {
        Ok(code) => code,
        Err(e) => {
            log(&e.to_string());
            1
        }
    };
    match words.as_slice() {
        ["--start"] => run(Mode::Session, false),
        ["--start", "--replace"] | ["--replace", "--start"] => run(Mode::Session, true),
        ["--xsettings-only"] => run(Mode::XSettingsOnly, false),
        ["--xsettings-only", "--replace"] | ["--replace", "--xsettings-only"] => {
            run(Mode::XSettingsOnly, true)
        }
        [verb @ ("--logout" | "--reboot" | "--poweroff")] => {
            if paths::in_automation() && !paths::in_test() {
                log("refused: an automation session may not end the session");
                return 1;
            }
            tell(&verb[2..].to_ascii_uppercase())
        }
        [verb @ ("--reload" | "--reload-xsettings" | "--reload-hotkeys" | "--reload-keyboard")] => {
            tell(&verb[2..].to_ascii_uppercase())
        }
        ["--restart-service", name] => tell(&format!("RESTART-SERVICE {name}")),
        ["--import-shortcuts", file] => import_shortcuts(file),
        _ => {
            eprintln!("{HELP}");
            2
        }
    }
}

/// Entry point shared by the standalone binary and the multi-call binary.
pub fn __nfua_applet_main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    ExitCode::from(real_main(&args) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_sync_never_blocks_and_ends_by_itself_or_at_its_deadline() {
        let now = Instant::now();
        assert!(!ActivationSync::default().pending(now), "nothing started: nothing to wait for");
        assert_eq!(ActivationSync::default().deadline(), None);

        // A quick helper: pending only until it has finished.
        let mut quick = ActivationSync::spawn(Command::new("true"), now + Duration::from_secs(30));
        let end = Instant::now() + Duration::from_secs(10);
        while quick.pending(Instant::now()) {
            assert!(Instant::now() < end, "`true` never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(quick.deadline(), None);

        // A hung helper: polling returns at once, and the deadline ends the wait.
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let at = Instant::now() + Duration::from_millis(200);
        let mut hung = ActivationSync::spawn(cmd, at);
        let t = Instant::now();
        assert!(hung.pending(Instant::now()));
        assert!(t.elapsed() < Duration::from_millis(100), "pending() blocked");
        assert_eq!(hung.deadline(), Some(at));
        assert!(!hung.pending(at), "killed at the deadline");
        assert!(!hung.pending(at));

        // A missing helper never holds the session.
        let mut gone = ActivationSync::spawn(Command::new("/nonexistent/nfua-helper"), at);
        assert!(!gone.pending(now));
    }

    #[test]
    fn watch_survives_replaced_folders_without_spinning() {
        let base = env::temp_dir().join(format!("nfua-session-watch-{}", std::process::id()));
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let mut w = Watch::new(vec![a.join("x.json"), b.join("y.json")]).unwrap();
        std::fs::rename(&a, base.join("old")).unwrap();
        assert!(w.changes().contains(&a.join("x.json")));
        let mut pfd = libc::pollfd { fd: w.inner.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 50) }, 0, "events are left over");
        std::fs::write(a.join("x.json"), "{}").unwrap();
        assert_eq!(w.changes(), [a.join("x.json")]);
        std::fs::write(b.join("other.json"), "{}").unwrap();
        assert!(w.changes().is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn automation_peers_and_mutating_verbs_are_fail_closed() {
        assert!(!is_mutating_verb("PING"));
        assert!(!is_mutating_verb("STATUS"));
        assert!(!is_mutating_verb("GET"));
        for v in [
            "LOGOUT",
            "QUIT",
            "REBOOT",
            "POWEROFF",
            "RELOAD",
            "RELOAD-XSETTINGS",
            "RELOAD-HOTKEYS",
            "RELOAD-KEYBOARD",
            "SET",
            "SETMANY",
            "DO",
            "IMPORT-SHORTCUTS",
            "RESTART-SERVICE",
        ] {
            assert!(is_mutating_verb(v), "{v} must be gated as mutating");
        }

        let base = env::temp_dir().join(format!("nfua-session-proc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let proc = |pid: u32, comm: &str, ppid: u32, env: &[u8]| {
            let d = base.join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(d.join("stat"), format!("{pid} ({comm}) S {ppid} 1 1 0")).unwrap();
            std::fs::write(d.join("environ"), env).unwrap();
        };
        // The neutral marker stands for every automation session the gate knows.
        proc(10, "agent", 5, b"NFUA_AGENT_READONLY=1\0");
        proc(11, "sh", 10, b"PATH=/bin\0");
        proc(12, "nfua-sessiond", 11, b"PATH=/bin\0");
        proc(20, "nfua-sessiond", 1, b"PATH=/bin\0");
        proc(21, "nfua-startmenu", 20, b"PATH=/bin\0");
        proc(30, "systemd", 10, b"PATH=/bin\0");
        proc(31, "app", 30, b"PATH=/bin\0");
        proc(40, "loop", 40, b"PATH=/bin\0");
        proc(50, "orphan", 999, b"");
        assert!(ipc::peer_is_automation_in(&base, 12, 20), "a grandparent is an agent");
        assert!(!ipc::peer_is_automation_in(&base, 21, 20), "started by this daemon");
        assert!(!ipc::peer_is_automation_in(&base, 31, 20), "the walk ends at the service manager");
        assert!(ipc::peer_is_automation_in(&base, 40, 20), "a loop fails closed");
        assert!(ipc::peer_is_automation_in(&base, 50, 20), "a vanished parent fails closed");
        assert!(ipc::peer_is_automation_in(&base, 0, 20), "unknown peer fails closed");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn display_mode_restore_skips_in_tests_and_timeout_bounds_hung_cmd() {
        // Under cargo test (paths::in_test() == true), sign-in display restore never touches :0.
        assert_eq!(apply_saved_display_mode(), "display mode: skipped in test/automation");

        // Fast helper returns stdout cleanly.
        let mut echo = Command::new("sh");
        echo.args(["-c", "printf 'Applied 3840x2160 at 144 Hz.\\n'"]);
        assert_eq!(
            run_with_timeout(echo, Duration::from_secs(1)).as_deref(),
            Some("Applied 3840x2160 at 144 Hz.")
        );

        // Hung helper is killed cleanly at deadline without stalling sign-in.
        let mut hung = Command::new("sleep");
        hung.arg("30");
        let t = Instant::now();
        assert_eq!(run_with_timeout(hung, Duration::from_millis(120)), None);
        assert!(t.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn the_wm_check_window_has_to_name_itself() {
        assert!(wm_check_valid(Some(0x40_0001), Some(0x40_0001)));
        assert!(!wm_check_valid(None, None), "no window manager yet");
        assert!(!wm_check_valid(Some(0x40_0001), None), "stale: the window is gone or does not say so");
        assert!(!wm_check_valid(Some(0x40_0001), Some(0x40_0002)), "names another window");
        assert!(!wm_check_valid(Some(0), Some(0)));
    }
}
