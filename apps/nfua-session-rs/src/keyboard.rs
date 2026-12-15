//! Keyboard layouts of the session and the layout switch that works on key release.
//!
//! The layouts live in `~/.config/nfua/session/keyboard.json`:
//!
//! ```json
//! {"layouts": ["us", "ua"], "variants": ["", ""], "switch": "ctrl_shift_release",
//!  "options": ["compose:menu"], "model": ""}
//! ```
//!
//! The X server forgets them when it ends, so they are set again with `setxkbmap` at sign-in, on
//! `--reload` / `--reload-keyboard`, when the file changes and when a keyboard is plugged in.
//!
//! `switch` is one of:
//! - `ctrl_shift_release` / `alt_shift_release`: [`LayoutSwitcher`] locks the next layout when the two
//!   keys are let go without any other key or mouse button in between, so Ctrl+Shift+Esc,
//!   Ctrl+Shift+T or Ctrl+Shift+click never change the layout. No `grp:` option is set then, so
//!   nothing switches twice.
//! - `grp:…`: an XKB option that switches by itself; the switcher stays out of it.
//! - empty: no switch key (the taskbar's layout button still works).
//!
//! A missing `switch` means `ctrl_shift_release`; a missing `options` keeps the options the X server
//! has now (only `grp:` ones are replaced).

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::config as store;
use serde::{Deserialize, Serialize};
use x11rb::connection::Connection;
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, ModMask, Window};
use x11rb::rust_connection::RustConnection;

use crate::hotkeys::xml_properties;

type AnyError = Box<dyn std::error::Error>;

pub const CTRL_SHIFT_RELEASE: &str = "ctrl_shift_release";
pub const ALT_SHIFT_RELEASE: &str = "alt_shift_release";
/// XKB knows at most four groups.
pub const MAX_LAYOUTS: usize = 4;
const USE_CORE_KEYBOARD: xkb::DeviceSpec = 0x100;
/// Longest wait for `setxkbmap`.
pub const SETXKBMAP_WAIT: Duration = Duration::from_secs(5);
/// Longest run of `nfua-keybinder --apply-remaps` (`setxkbmap -print` and `xkbcomp`).
pub const REMAPS_WAIT: Duration = Duration::from_secs(20);

fn default_switch() -> String {
    CTRL_SHIFT_RELEASE.into()
}

/// The contents of `keyboard.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardConfig {
    #[serde(default)]
    pub layouts: Vec<String>,
    #[serde(default)]
    pub variants: Vec<String>,
    #[serde(default = "default_switch")]
    pub switch: String,
    /// `None`: keep the X server's present options (except `grp:`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    #[serde(default)]
    pub model: String,
}

impl Default for KeyboardConfig {
    fn default() -> Self {
        Self { layouts: Vec::new(), variants: Vec::new(), switch: default_switch(), options: None, model: String::new() }
    }
}

/// How layouts are switched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchMode {
    None,
    /// Two keys, switching when they are let go.
    Release(Pair),
    /// An XKB `grp:` option.
    Xkb(String),
}

/// The two keys of a release switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pair {
    CtrlShift,
    AltShift,
}

impl SwitchMode {
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            CTRL_SHIFT_RELEASE => Self::Release(Pair::CtrlShift),
            ALT_SHIFT_RELEASE => Self::Release(Pair::AltShift),
            g if is_grp_option(g) => Self::Xkb(g.to_string()),
            _ => Self::None,
        }
    }
}

/// `grp:` and a name of lowercase letters, digits and `_`.
pub fn is_grp_option(s: &str) -> bool {
    s.strip_prefix("grp:").is_some_and(|n| {
        !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    })
}

/// A layout, variant, model or option name `setxkbmap` can take as one argument.
pub fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '(' | ')' | '+' | '.'))
}

impl KeyboardConfig {
    /// Drop what `setxkbmap` cannot take; variants get one entry per layout.
    pub fn sanitized(&self) -> Self {
        let mut layouts = Vec::new();
        let mut variants = Vec::new();
        for (i, l) in self.layouts.iter().enumerate() {
            let l = l.trim();
            if !is_token(l) || layouts.len() == MAX_LAYOUTS {
                continue;
            }
            let v = self.variants.get(i).map_or("", |v| v.trim());
            layouts.push(l.to_string());
            variants.push(if is_token(v) { v.to_string() } else { String::new() });
        }
        let options = self.options.as_ref().map(|list| {
            let mut out: Vec<String> = Vec::new();
            for o in list.iter().map(|o| o.trim()) {
                if is_token(o) && !o.starts_with("grp:") && !out.iter().any(|x| x == o) {
                    out.push(o.to_string());
                }
            }
            out
        });
        let model = if is_token(self.model.trim()) { self.model.trim().to_string() } else { String::new() };
        let switch = match SwitchMode::parse(&self.switch) {
            SwitchMode::None => String::new(),
            _ => self.switch.trim().to_string(),
        };
        Self { layouts, variants, switch, options, model }
    }

    pub fn mode(&self) -> SwitchMode {
        SwitchMode::parse(&self.switch)
    }
}

// ------------------------------------------------------------------------------ file

/// `Ok(None)` when there is no file yet.
pub fn load(path: &Path) -> Result<Option<KeyboardConfig>, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<KeyboardConfig>(&text)
            .map(|c| Some(c.sanitized()))
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Write the file in one step: a reader sees the old or the new contents, never half of it.
pub fn save(path: &Path, cfg: &KeyboardConfig) -> io::Result<()> {
    let text = serde_json::to_string_pretty(cfg).map_err(io::Error::other)?;
    store::atomic_write_text(path, &format!("{text}\n"))
}

// ------------------------------------------------------------------------------ old desktop

/// What a `grp:` option of the old desktop becomes.
pub fn switch_from_group(grp: &str) -> String {
    match grp.trim() {
        "grp:ctrl_shift_toggle" => CTRL_SHIFT_RELEASE.into(),
        "grp:alt_shift_toggle" => ALT_SHIFT_RELEASE.into(),
        other => other.into(),
    }
}

/// Read the keyboard layout file of the previous desktop (`keyboard-layout.xml`). `Ok(None)` when it
/// leaves the keyboard to the system (`XkbDisable`) or names no layout.
pub fn parse_legacy_layouts(text: &str) -> Result<Option<KeyboardConfig>, String> {
    let props = xml_properties(text)?;
    let get = |path: &[&str]| props.iter().find(|p| p.path == path).map(|p| p.value.trim().to_string());
    if get(&["Default", "XkbDisable"]).is_some_and(|v| v.eq_ignore_ascii_case("true")) {
        return Ok(None);
    }
    let split = |s: Option<String>| -> Vec<String> {
        s.map(|s| s.split(',').map(|x| x.trim().to_string()).collect()).unwrap_or_default()
    };
    let layouts: Vec<String> = split(get(&["Default", "XkbLayout"])).into_iter().filter(|l| !l.is_empty()).collect();
    if layouts.is_empty() {
        return Ok(None);
    }
    let mut variants = split(get(&["Default", "XkbVariant"]));
    variants.resize(layouts.len(), String::new());

    let mut switch = None;
    let mut options = Vec::new();
    // Group first, then Compose, then whatever else the options folder holds.
    let mut opts: Vec<&crate::hotkeys::XmlProp> = props
        .iter()
        .filter(|p| p.path.len() == 3 && p.path[0] == "Default" && p.path[1] == "XkbOptions")
        .collect();
    opts.sort_by_key(|p| match p.path[2].as_str() {
        "Group" => 0,
        "Compose" => 1,
        _ => 2,
    });
    for p in opts {
        for o in p.value.split(',').map(str::trim).filter(|o| !o.is_empty()) {
            if o.starts_with("grp:") {
                switch.get_or_insert_with(|| switch_from_group(o));
            } else if !options.iter().any(|x| x == o) {
                options.push(o.to_string());
            }
        }
    }
    let cfg = KeyboardConfig {
        layouts,
        variants,
        // Without a group option the old shell switched on Ctrl+Shift release by itself.
        switch: switch.unwrap_or_else(default_switch),
        options: (!options.is_empty()).then_some(options),
        model: get(&["Default", "XkbModel"]).unwrap_or_default(),
    };
    Ok(Some(cfg.sanitized()))
}

/// Create `target` from the old desktop's file once. `Ok(None)` when there was nothing to do.
pub fn migrate(xml: &Path, target: &Path) -> Result<Option<KeyboardConfig>, String> {
    if target.exists() || !xml.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(xml).map_err(|e| format!("{}: {e}", xml.display()))?;
    let Some(cfg) = parse_legacy_layouts(&text).map_err(|e| format!("{}: {e}", xml.display()))? else {
        return Ok(None);
    };
    save(target, &cfg).map_err(|e| format!("{}: {e}", target.display()))?;
    Ok(Some(cfg))
}

// ------------------------------------------------------------------------------ setxkbmap

/// What the X server says it uses (root property `_XKB_RULES_NAMES`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveNames {
    pub model: String,
    pub layouts: Vec<String>,
    pub options: Vec<String>,
}

impl LiveNames {
    /// From the property: rules, model, layout, variant and options, each ended by a zero byte.
    pub fn parse(bytes: &[u8]) -> Self {
        let parts: Vec<String> = bytes.split(|&b| b == 0).map(|p| String::from_utf8_lossy(p).into_owned()).collect();
        let list = |i: usize| -> Vec<String> {
            parts
                .get(i)
                .map(|s| s.split(',').map(str::trim).filter(|x| !x.is_empty()).map(str::to_string).collect())
                .unwrap_or_default()
        };
        Self { model: parts.get(1).cloned().unwrap_or_default(), layouts: list(2), options: list(4) }
    }

    pub fn read(conn: &RustConnection, root: Window) -> Self {
        let atom = conn.intern_atom(true, b"_XKB_RULES_NAMES").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
        let Some(atom) = atom.filter(|&a| a != 0) else { return Self::default() };
        conn.get_property(false, root, atom, AtomEnum::STRING, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| Self::parse(&r.value))
            .unwrap_or_default()
    }

    pub fn has_grp(&self) -> bool {
        self.options.iter().any(|o| o.starts_with("grp:"))
    }
}

/// Arguments for `setxkbmap`, or `None` when the file names no layouts: then XKB stays as it is.
pub fn setxkbmap_args(cfg: &KeyboardConfig, live: &LiveNames) -> Option<Vec<String>> {
    let cfg = cfg.sanitized();
    if cfg.layouts.is_empty() {
        return None;
    }
    let mut args = Vec::new();
    if !cfg.model.is_empty() {
        args.extend(["-model".to_string(), cfg.model.clone()]);
    }
    args.extend([
        "-layout".to_string(),
        cfg.layouts.join(","),
        "-variant".to_string(),
        cfg.variants.join(","),
        // Clear first: options add up otherwise.
        "-option".to_string(),
        String::new(),
    ]);
    let mut opts: Vec<String> = match &cfg.options {
        Some(list) => list.clone(),
        None => live.options.iter().filter(|o| !o.starts_with("grp:") && is_token(o)).cloned().collect(),
    };
    if let SwitchMode::Xkb(grp) = cfg.mode() {
        opts.push(grp);
    }
    if !opts.is_empty() {
        args.extend(["-option".to_string(), opts.join(",")]);
    }
    Some(args)
}

/// Run a program, killing it after `wait`.
fn run_bounded(mut cmd: Command, wait: Duration) -> io::Result<ExitStatus> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).spawn()?;
    let end = Instant::now() + wait;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "took too long"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Start `setxkbmap` without waiting for it (the session loop reaps it). Returns its pid.
pub fn spawn_setxkbmap(args: &[String]) -> io::Result<i32> {
    Command::new("setxkbmap")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .map(|c| c.id() as i32)
}

/// The key remaps of the keyboard settings app (`nfua-keybinder`):
/// `$XDG_CONFIG_HOME/nfua/keybinder/remaps.json`.
///
/// Kept in step with `store::remaps_file` of `nfua-keybinder-rs` by hand: that crate depends on
/// this one, so the path cannot be shared the other way round.
pub fn keybinder_remaps_file() -> std::path::PathBuf {
    nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Config)
        .join(nfua_common_rs::paths::ROOT)
        .join("keybinder/remaps.json")
}

/// The remaps file names at least one remap (`{"remaps": {"CAPS": "Menu", ...}}`). `setxkbmap`
/// drops them from the keymap, so they are loaded again after it.
pub fn has_keybinder_remaps(file: &Path) -> bool {
    let Ok(text) = fs::read_to_string(file) else { return false };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("remaps").and_then(|r| r.as_object()).map(|m| !m.is_empty()))
        .unwrap_or(false)
}

/// Set the layouts with `setxkbmap`. `Ok(false)` when the file leaves XKB alone.
pub fn apply(cfg: &KeyboardConfig, live: &LiveNames) -> Result<bool, String> {
    let Some(args) = setxkbmap_args(cfg, live) else { return Ok(false) };
    let mut cmd = Command::new("setxkbmap");
    cmd.args(&args);
    match run_bounded(cmd, SETXKBMAP_WAIT) {
        Ok(s) if s.success() => Ok(true),
        Ok(s) => Err(format!("setxkbmap {}: {s}", args.join(" "))),
        Err(e) => Err(format!("setxkbmap: {e}")),
    }
}

// ------------------------------------------------------------------------------ switcher

/// What a key is to the switcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyKind {
    Ctrl,
    Shift,
    Alt,
    Other,
}

const XK_SHIFT_L: u32 = 0xffe1;
const XK_SHIFT_R: u32 = 0xffe2;
const XK_CONTROL_L: u32 = 0xffe3;
const XK_CONTROL_R: u32 = 0xffe4;
const XK_ALT_L: u32 = 0xffe9;
const XK_ALT_R: u32 = 0xffea;

pub fn kind_of_keysym(sym: u32) -> KeyKind {
    match sym {
        XK_CONTROL_L | XK_CONTROL_R => KeyKind::Ctrl,
        XK_SHIFT_L | XK_SHIFT_R => KeyKind::Shift,
        XK_ALT_L | XK_ALT_R => KeyKind::Alt,
        _ => KeyKind::Other,
    }
}

/// Modifier keycodes from a keyboard mapping (`per` keysyms per keycode, starting at `min`). The first
/// keysym that is set decides.
pub fn modifier_codes(min: u8, per: usize, syms: &[u32]) -> HashMap<u32, KeyKind> {
    let per = per.max(1);
    syms.chunks(per)
        .enumerate()
        .filter_map(|(i, row)| {
            let first = row.iter().copied().find(|&s| s != 0)?;
            let kind = kind_of_keysym(first);
            (kind != KeyKind::Other).then(|| (u32::from(min) + i as u32, kind))
        })
        .collect()
}

/// Age (ms) after which a key that is no longer down counts as released.
pub const STALE_MS: u32 = 1000;

/// The release state machine, free of any X connection.
#[derive(Debug, Clone)]
pub struct ReleaseSwitch {
    pair: Pair,
    /// Keys down now, with what they are and the server time of their press.
    held: Vec<(u32, KeyKind, u32)>,
    armed: bool,
    dirty: bool,
}

impl ReleaseSwitch {
    pub fn new(pair: Pair) -> Self {
        Self { pair, held: Vec::new(), armed: false, dirty: false }
    }

    pub fn pair(&self) -> Pair {
        self.pair
    }

    pub fn armed(&self) -> bool {
        self.armed
    }

    pub fn dirty(&self) -> bool {
        self.dirty
    }

    fn is_trigger(&self, k: KeyKind) -> bool {
        match self.pair {
            Pair::CtrlShift => matches!(k, KeyKind::Ctrl | KeyKind::Shift),
            Pair::AltShift => matches!(k, KeyKind::Alt | KeyKind::Shift),
        }
    }

    fn holds(&self, k: KeyKind) -> bool {
        self.held.iter().any(|&(_, h, _)| h == k)
    }

    pub fn trigger_held(&self) -> bool {
        self.held.iter().any(|&(_, k, _)| self.is_trigger(k))
    }

    fn both_held(&self) -> bool {
        let first = match self.pair {
            Pair::CtrlShift => KeyKind::Ctrl,
            Pair::AltShift => KeyKind::Alt,
        };
        self.holds(first) && self.holds(KeyKind::Shift)
    }

    pub fn has_other_held(&self) -> bool {
        self.held.iter().any(|&(_, k, _)| !self.is_trigger(k))
    }

    /// Worth asking the server which keys are down: any held key has been down longer than [`STALE_MS`].
    pub fn has_stale(&self, now: u32) -> bool {
        self.held.iter().any(|&(_, _, t)| now.wrapping_sub(t) > STALE_MS)
    }

    pub fn is_held(&self, code: u32) -> bool {
        self.held.iter().any(|&(c, _, _)| c == code)
    }

    /// Forget keys that are no longer down although their release never arrived. Other keys go at once;
    /// Ctrl, Shift and Alt only after [`STALE_MS`], as their release may simply still be queued behind
    /// the press handled now. Keys confirmed still down refresh their timestamp to `now` so holding
    /// WASD > `STALE_MS` does not trigger a `QueryKeymap` round trip on every modifier tap.
    pub fn forget_stale(&mut self, now: u32, is_down: impl Fn(u32) -> bool) {
        let pair = self.pair;
        let trigger = |k| Self::new(pair).is_trigger(k);
        self.held.retain_mut(|(c, k, t)| {
            if is_down(*c) {
                *t = now;
                true
            } else {
                trigger(*k) && now.wrapping_sub(*t) <= STALE_MS
            }
        });
        if !self.trigger_held() {
            (self.armed, self.dirty) = (false, false);
        }
    }

    /// A key went down at server time `time`.
    pub fn press(&mut self, code: u32, kind: KeyKind, time: u32) {
        if self.is_held(code) {
            return; // auto-repeat
        }
        self.held.push((code, kind, time));
        if self.is_trigger(kind) {
            if self.both_held() && !self.dirty && !self.has_other_held() {
                self.armed = true;
            }
        } else if self.trigger_held() {
            // Ctrl+Shift+Esc, Ctrl+Shift+T, Alt+Shift+Tab…: a shortcut, not a switch.
            self.dirty = true;
            self.armed = false;
        }
    }

    /// Any mouse button while a trigger key is down spoils the switch (Ctrl+Shift+click).
    pub fn button(&mut self) {
        if self.trigger_held() {
            self.dirty = true;
            self.armed = false;
        }
    }

    /// A key was let go. `true`: switch to the next layout now.
    pub fn release(&mut self, code: u32) -> bool {
        let Some(at) = self.held.iter().position(|&(c, _, _)| c == code) else { return false };
        let (_, kind, _) = self.held.remove(at);
        let mut fire = false;
        if self.is_trigger(kind) && self.armed && !self.dirty {
            fire = true;
            // The second key's release must not switch again.
            self.armed = false;
        }
        if !self.trigger_held() {
            (self.armed, self.dirty) = (false, false);
        }
        fire
    }
}

/// The layout after `current` of `count`.
pub fn next_group(current: u8, count: u8) -> u8 {
    if count == 0 {
        0
    } else {
        (current.min(count - 1) + 1) % count
    }
}

/// Snapshot of the active XKB layout group and Num Lock latch state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XkbLiveState {
    pub group: u8,
    pub numlock: bool,
}

/// Clamp `group` into `0..num_groups` (or `None` when the keymap reports zero groups).
pub fn clamp_group(group: u8, num_groups: u8) -> Option<u8> {
    (num_groups > 0).then(|| group.min(num_groups - 1))
}

/// `(affect_mod_locks, mod_locks)` arguments for `xkb_latch_lock_state`.
pub fn numlock_lock_args(mask: ModMask, want: Option<bool>) -> (ModMask, ModMask) {
    match want {
        Some(true) => (mask, mask),
        Some(false) => (mask, ModMask::default()),
        None => (ModMask::default(), ModMask::default()),
    }
}

/// Switches layouts on the release of Ctrl+Shift or Alt+Shift, fed with raw XInput 2 events.
#[derive(Default)]
pub struct LayoutSwitcher {
    machine: Option<ReleaseSwitch>,
    codes: HashMap<u32, KeyKind>,
    /// A connection of its own for XKB: announcing XKB changes how the main connection's key events
    /// look, and the hotkeys need them as they are.
    xkb: Option<RustConnection>,
    pub switches: u64,
}

impl LayoutSwitcher {
    pub fn active(&self) -> bool {
        self.machine.is_some()
    }

    /// True while a trigger key of the active release switcher is currently held.
    pub fn trigger_held(&self) -> bool {
        self.machine.as_ref().is_some_and(ReleaseSwitch::trigger_held)
    }

    /// Turn the switcher on for `pair`, or off.
    pub fn set_mode(&mut self, pair: Option<Pair>) {
        if self.machine.as_ref().map(ReleaseSwitch::pair) != pair {
            self.machine = pair.map(ReleaseSwitch::new);
        }
    }

    /// Read the modifier keycodes again (at start and after a MappingNotify).
    pub fn refresh_codes(&mut self, conn: &RustConnection) -> Result<(), AnyError> {
        let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
        let count = max.checked_sub(min).and_then(|d| d.checked_add(1)).ok_or("bad keycode range")?;
        let kb = conn.get_keyboard_mapping(min, count)?.reply()?;
        self.codes = modifier_codes(min, usize::from(kb.keysyms_per_keycode), &kb.keysyms);
        Ok(())
    }

    fn kind(&self, code: u32) -> KeyKind {
        self.codes.get(&code).copied().unwrap_or(KeyKind::Other)
    }

    pub fn on_press(&mut self, conn: &RustConnection, code: u32, time: u32) {
        let kind = self.kind(code);
        let Some(m) = &mut self.machine else { return };
        if kind != KeyKind::Other && (m.has_stale(time) || m.has_other_held()) {
            // A round trip only when another key or a long-held one is on the list: was its release missed?
            if let Some(keys) = conn.query_keymap().ok().and_then(|c| c.reply().ok()) {
                m.forget_stale(time, |c| key_down(&keys.keys, c));
            }
        }
        m.press(code, kind, time);
    }

    pub fn on_button(&mut self) {
        if let Some(m) = &mut self.machine {
            m.button();
        }
    }

    /// `Ok(true)` when the layout was switched.
    pub fn on_release(&mut self, code: u32) -> Result<bool, AnyError> {
        let Some(m) = &mut self.machine else { return Ok(false) };
        if !m.release(code) {
            return Ok(false);
        }
        let first = self.lock_next();
        let done = match first {
            Ok(v) => v,
            Err(_) => {
                // The private connection may be stale: try once more with a fresh one.
                self.xkb = None;
                self.lock_next()?
            }
        };
        if done {
            self.switches += 1;
        }
        Ok(done)
    }

    fn ensure_xkb(&mut self) -> Result<&RustConnection, AnyError> {
        if self.xkb.is_none() {
            let (conn, _) = x11rb::connect(None)?;
            if !conn.xkb_use_extension(1, 0)?.reply()?.supported {
                return Err("the X server has no XKB".into());
            }
            self.xkb = Some(conn);
        }
        Ok(self.xkb.as_ref().expect("just initialized"))
    }

    /// Read current active layout group and Num Lock state over our dedicated XKB connection.
    pub fn read_xkb_state(&mut self) -> Option<XkbLiveState> {
        for attempt in 0..2 {
            let res: Result<XkbLiveState, AnyError> = (|| {
                let conn = self.ensure_xkb()?;
                let num_mask = crate::hotkeys::numlock_mod_mask(conn);
                let state = conn.xkb_get_state(USE_CORE_KEYBOARD)?.reply()?;
                Ok(XkbLiveState {
                    group: u8::from(state.locked_group) & 0x03,
                    numlock: (u16::from(state.locked_mods) & u16::from(num_mask)) != 0,
                })
            })();
            match res {
                Ok(st) => return Some(st),
                Err(_) if attempt == 0 => self.xkb = None,
                Err(_) => return None,
            }
        }
        None
    }

    /// Apply active layout group and/or Num Lock state via XKB `latch_lock_state`.
    pub fn apply_xkb_state(&mut self, group: Option<u8>, numlock: Option<bool>) -> Result<(), AnyError> {
        if group.is_none() && numlock.is_none() {
            return Ok(());
        }
        for attempt in 0..2 {
            let res: Result<(), AnyError> = (|| {
                let conn = self.ensure_xkb()?;
                let groups = conn.xkb_get_controls(USE_CORE_KEYBOARD)?.reply()?.num_groups;
                let num_mask = crate::hotkeys::numlock_mod_mask(conn);
                let (affect_mods, lock_mods) = numlock_lock_args(num_mask, numlock);
                let (lock_group, target_group) = match group.and_then(|g| clamp_group(g, groups)) {
                    Some(g) => (true, xkb::Group::from(g)),
                    None => (false, xkb::Group::from(0u8)),
                };
                if affect_mods == ModMask::default() && !lock_group {
                    return Ok(());
                }
                let none = ModMask::default();
                conn.xkb_latch_lock_state(
                    USE_CORE_KEYBOARD,
                    affect_mods,
                    lock_mods,
                    lock_group,
                    target_group,
                    none,
                    false,
                    0,
                )?
                .check()?;
                Ok(())
            })();
            match res {
                Ok(()) => return Ok(()),
                Err(_) if attempt == 0 => self.xkb = None,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn lock_next(&mut self) -> Result<bool, AnyError> {
        let conn = self.ensure_xkb()?;
        let groups = conn.xkb_get_controls(USE_CORE_KEYBOARD)?.reply()?.num_groups;
        if groups < 2 {
            return Ok(false);
        }
        let state = conn.xkb_get_state(USE_CORE_KEYBOARD)?.reply()?;
        let next = next_group(u8::from(state.locked_group), groups);
        let none = ModMask::default();
        conn.xkb_latch_lock_state(USE_CORE_KEYBOARD, none, none, true, xkb::Group::from(next), none, false, 0)?
            .check()?;
        Ok(true)
    }
}

fn key_down(bitmap: &[u8], code: u32) -> bool {
    let i = (code / 8) as usize;
    bitmap.get(i).is_some_and(|b| b & (1 << (code % 8)) != 0)
}

/// Whether the switcher should run: a release mode, at least two layouts (from the file or the X
/// server) and no `grp:` option in force that would switch as well.
pub fn switcher_pair(cfg: &KeyboardConfig, live: &LiveNames) -> Option<Pair> {
    let SwitchMode::Release(pair) = cfg.mode() else { return None };
    let layouts = if cfg.layouts.is_empty() { live.layouts.len() } else { cfg.layouts.len() };
    (layouts >= 2 && !live.has_grp()).then_some(pair)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(layouts: &[&str], switch: &str, options: Option<&[&str]>) -> KeyboardConfig {
        KeyboardConfig {
            layouts: layouts.iter().map(|s| s.to_string()).collect(),
            variants: Vec::new(),
            switch: switch.into(),
            options: options.map(|o| o.iter().map(|s| s.to_string()).collect()),
            model: String::new(),
        }
    }

    fn live(layouts: &str, options: &str) -> LiveNames {
        LiveNames::parse(format!("evdev\0pc105\0{layouts}\0\0{options}\0").as_bytes())
    }

    // ---------------------------------------------------------------- file

    #[test]
    fn the_file_round_trips_and_fills_defaults() {
        let dir = std::env::temp_dir().join(format!("nfua-session-kbd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("keyboard.json");
        assert_eq!(load(&path).unwrap(), None, "no file yet");
        let c = KeyboardConfig {
            layouts: vec!["us".into(), "ua".into()],
            variants: vec![String::new(), String::new()],
            switch: CTRL_SHIFT_RELEASE.into(),
            options: Some(vec!["compose:menu".into()]),
            model: String::new(),
        };
        save(&path, &c).unwrap();
        assert_eq!(load(&path).unwrap(), Some(c));
        fs::write(&path, r#"{"layouts": ["us", "ua"]}"#).unwrap();
        let d = load(&path).unwrap().unwrap();
        assert_eq!(d.switch, CTRL_SHIFT_RELEASE, "a missing switch means Ctrl+Shift on release");
        assert_eq!(d.variants, ["", ""]);
        assert_eq!(d.options, None);
        fs::write(&path, "{broken").unwrap();
        assert!(load(&path).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sanitizing_drops_what_setxkbmap_cannot_take() {
        let mut c = cfg(&["us", "-display", "ua", "de", "pl", "fr"], "grp:bad;rm", Some(&["compose:menu", "grp:caps_toggle", "compose:menu", "x y"]));
        c.variants = vec!["".into(), "".into(), "phonetic".into()];
        let s = c.sanitized();
        assert_eq!(s.layouts, ["us", "ua", "de", "pl"], "at most four, no flags");
        assert_eq!(s.variants, ["", "phonetic", "", ""]);
        assert_eq!(s.options, Some(vec!["compose:menu".into()]), "no grp:, no doubles, no junk");
        assert_eq!(s.switch, "", "an unknown switch is none");
        assert_eq!(SwitchMode::parse("ctrl_shift_release"), SwitchMode::Release(Pair::CtrlShift));
        assert_eq!(SwitchMode::parse("alt_shift_release"), SwitchMode::Release(Pair::AltShift));
        assert_eq!(SwitchMode::parse("grp:win_space_toggle"), SwitchMode::Xkb("grp:win_space_toggle".into()));
        assert_eq!(SwitchMode::parse(""), SwitchMode::None);
        assert_eq!(SwitchMode::parse("none"), SwitchMode::None);
        assert_eq!(SwitchMode::parse("grp:-x"), SwitchMode::None);
        assert_eq!(SwitchMode::parse("grp:"), SwitchMode::None);
    }

    // ---------------------------------------------------------------- old desktop

    const XML_HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<channel name="keyboard-layout" version="1.0">
  <property name="Default" type="empty">"#;
    const XML_TAIL: &str = "\n  </property>\n</channel>\n";

    fn xml(body: &str) -> String {
        format!("{XML_HEAD}{body}{XML_TAIL}")
    }

    #[test]
    fn old_layout_files_are_migrated() {
        let full = xml(r#"
    <property name="XkbDisable" type="bool" value="false"/>
    <property name="XkbModel" type="string" value="pc105"/>
    <property name="XkbLayout" type="string" value="us,ua"/>
    <property name="XkbVariant" type="string" value=",phonetic"/>
    <property name="XkbOptions" type="empty">
      <property name="Group" type="string" value="grp:ctrl_shift_toggle"/>
      <property name="Compose" type="string" value="compose:menu"/>
    </property>"#);
        let c = parse_legacy_layouts(&full).unwrap().unwrap();
        assert_eq!(c.layouts, ["us", "ua"]);
        assert_eq!(c.variants, ["", "phonetic"]);
        assert_eq!(c.switch, CTRL_SHIFT_RELEASE, "grp:ctrl_shift_toggle becomes the release switch");
        assert_eq!(c.options, Some(vec!["compose:menu".into()]));
        assert_eq!(c.model, "pc105");

        let alt = xml(r#"
    <property name="XkbLayout" type="string" value="us,de"/>
    <property name="XkbOptions" type="empty">
      <property name="Group" type="string" value="grp:alt_shift_toggle"/>
    </property>"#);
        let c = parse_legacy_layouts(&alt).unwrap().unwrap();
        assert_eq!((c.switch.as_str(), c.options.clone()), (ALT_SHIFT_RELEASE, None), "no options: the live ones stay");
        assert_eq!(c.variants, ["", ""]);

        let other = xml(r#"
    <property name="XkbLayout" type="string" value="us,pl"/>
    <property name="XkbOptions" type="empty">
      <property name="Group" type="string" value="grp:win_space_toggle,grp_led:scroll"/>
    </property>"#);
        let c = parse_legacy_layouts(&other).unwrap().unwrap();
        assert_eq!(c.switch, "grp:win_space_toggle", "other grp: options stay as they are");
        assert_eq!(c.options, Some(vec!["grp_led:scroll".into()]));

        let no_group = xml(r#"<property name="XkbLayout" type="string" value="us,ua"/>"#);
        assert_eq!(parse_legacy_layouts(&no_group).unwrap().unwrap().switch, CTRL_SHIFT_RELEASE);

        let disabled = xml(r#"
    <property name="XkbDisable" type="bool" value="true"/>
    <property name="XkbLayout" type="string" value="us,ua"/>"#);
        assert_eq!(parse_legacy_layouts(&disabled).unwrap(), None, "the system keeps the keyboard");
        assert_eq!(parse_legacy_layouts(&xml("")).unwrap(), None, "no layouts");
        assert!(parse_legacy_layouts("<nothing/>").is_err());
    }

    #[test]
    fn migration_runs_once_and_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("nfua-session-kbdmig-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (x, target) = (dir.join("keyboard-layout.xml"), dir.join("session/keyboard.json"));
        assert_eq!(migrate(&x, &target).unwrap(), None, "no old file");
        fs::write(&x, xml(r#"<property name="XkbLayout" type="string" value="us,ua"/>"#)).unwrap();
        let c = migrate(&x, &target).unwrap().unwrap();
        assert_eq!(load(&target).unwrap(), Some(c));
        fs::write(&target, r#"{"layouts": ["us"], "switch": ""}"#).unwrap();
        assert_eq!(migrate(&x, &target).unwrap(), None, "an existing file wins");
        assert_eq!(load(&target).unwrap().unwrap().layouts, ["us"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    // ---------------------------------------------------------------- setxkbmap

    #[test]
    fn setxkbmap_arguments() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(setxkbmap_args(&cfg(&[], CTRL_SHIFT_RELEASE, None), &live("us,ua", "")), None, "no layouts: XKB untouched");

        let mut c = cfg(&["us", "ua"], CTRL_SHIFT_RELEASE, Some(&["compose:menu"]));
        assert_eq!(
            setxkbmap_args(&c, &live("us", "grp:alt_shift_toggle,caps:menu")).unwrap(),
            s(&["-layout", "us,ua", "-variant", ",", "-option", "", "-option", "compose:menu"]),
            "release mode sets no grp: option, the file's options replace the live ones"
        );
        c.switch = "grp:win_space_toggle".into();
        c.model = "pc105".into();
        assert_eq!(
            setxkbmap_args(&c, &LiveNames::default()).unwrap(),
            s(&["-model", "pc105", "-layout", "us,ua", "-variant", ",", "-option", "", "-option", "compose:menu,grp:win_space_toggle"])
        );
        let keep = cfg(&["us", "ua"], ALT_SHIFT_RELEASE, None);
        assert_eq!(
            setxkbmap_args(&keep, &live("us,ua", "caps:menu,grp:ctrl_shift_toggle,compose:menu")).unwrap(),
            s(&["-layout", "us,ua", "-variant", ",", "-option", "", "-option", "caps:menu,compose:menu"]),
            "no options in the file: the live ones stay, without grp:"
        );
        let bare = cfg(&["us"], "", Some(&[]));
        assert_eq!(
            setxkbmap_args(&bare, &live("us", "caps:menu")).unwrap(),
            s(&["-layout", "us", "-variant", "", "-option", ""]),
            "an empty list clears every option"
        );
    }

    #[test]
    fn live_names_are_read_from_the_root_property() {
        let l = live("us,ua", "grp:alt_shift_toggle,compose:menu");
        assert_eq!(l.model, "pc105");
        assert_eq!(l.layouts, ["us", "ua"]);
        assert_eq!(l.options, ["grp:alt_shift_toggle", "compose:menu"]);
        assert!(l.has_grp());
        assert_eq!(LiveNames::parse(b""), LiveNames::default());
        assert!(!live("us", "").has_grp());
    }

    #[test]
    fn the_switcher_runs_only_when_nothing_else_switches() {
        let two = live("us,ua", "compose:menu");
        assert_eq!(switcher_pair(&cfg(&["us", "ua"], CTRL_SHIFT_RELEASE, None), &two), Some(Pair::CtrlShift));
        assert_eq!(switcher_pair(&cfg(&["us", "ua"], ALT_SHIFT_RELEASE, None), &two), Some(Pair::AltShift));
        assert_eq!(switcher_pair(&cfg(&["us"], CTRL_SHIFT_RELEASE, None), &two), None, "one layout in the file");
        assert_eq!(switcher_pair(&cfg(&[], CTRL_SHIFT_RELEASE, None), &two), Some(Pair::CtrlShift), "two live layouts");
        assert_eq!(switcher_pair(&cfg(&[], CTRL_SHIFT_RELEASE, None), &live("us", "")), None);
        assert_eq!(switcher_pair(&cfg(&["us", "ua"], "grp:caps_toggle", None), &two), None, "XKB switches");
        assert_eq!(switcher_pair(&cfg(&["us", "ua"], "", None), &two), None, "no switch key");
        let grp = live("us,ua", "grp:ctrl_shift_toggle");
        assert_eq!(switcher_pair(&cfg(&["us", "ua"], CTRL_SHIFT_RELEASE, None), &grp), None, "never twice");
        assert_eq!(switcher_pair(&KeyboardConfig::default(), &two), Some(Pair::CtrlShift), "no file at all");
    }

    // ---------------------------------------------------------------- switcher

    const CTRL_L: u32 = 37;
    const CTRL_R: u32 = 105;
    const SHIFT_L: u32 = 50;
    const SHIFT_R: u32 = 62;
    const ALT_L: u32 = 64;
    const ESC: u32 = 9;
    const KEY_T: u32 = 28;

    fn ctrl_shift() -> ReleaseSwitch {
        ReleaseSwitch::new(Pair::CtrlShift)
    }

    #[test]
    fn ctrl_shift_switches_once_on_release() {
        let mut m = ctrl_shift();
        m.press(CTRL_L, KeyKind::Ctrl, 0);
        assert!(!m.armed(), "one key is not the pair");
        m.press(SHIFT_L, KeyKind::Shift, 0);
        assert!(m.armed());
        assert!(m.release(SHIFT_L), "the first release switches");
        assert!(!m.armed());
        assert!(!m.release(CTRL_L), "the second release does not switch again");
        assert!(!m.armed() && !m.dirty());

        // Either order, either side.
        m.press(SHIFT_R, KeyKind::Shift, 0);
        m.press(CTRL_R, KeyKind::Ctrl, 0);
        assert!(m.release(CTRL_R));
        assert!(!m.release(SHIFT_R));
    }

    #[test]
    fn shortcuts_with_ctrl_shift_never_switch() {
        for other in [ESC, KEY_T, 54, 55] {
            let mut m = ctrl_shift();
            m.press(CTRL_L, KeyKind::Ctrl, 0);
            m.press(SHIFT_L, KeyKind::Shift, 0);
            m.press(other, KeyKind::Other, 0);
            assert!(m.dirty() && !m.armed());
            assert!(!m.release(other));
            assert!(!m.release(SHIFT_L));
            assert!(!m.release(CTRL_L));
            assert!(!m.dirty(), "clean again once both are up");
        }
        // The other key first, while only Ctrl is down.
        let mut m = ctrl_shift();
        m.press(CTRL_L, KeyKind::Ctrl, 0);
        m.press(KEY_T, KeyKind::Other, 0);
        m.release(KEY_T);
        m.press(SHIFT_L, KeyKind::Shift, 0);
        assert!(!m.armed(), "dirty since the T");
        assert!(!m.release(SHIFT_L) && !m.release(CTRL_L));
    }

    #[test]
    fn alt_spoils_ctrl_shift_and_ctrl_spoils_alt_shift() {
        let mut m = ctrl_shift();
        m.press(CTRL_L, KeyKind::Ctrl, 0);
        m.press(SHIFT_L, KeyKind::Shift, 0);
        m.press(ALT_L, KeyKind::Alt, 0);
        assert!(!m.armed());
        m.release(ALT_L);
        assert!(!m.release(SHIFT_L));
        m.release(CTRL_L);

        let mut a = ReleaseSwitch::new(Pair::AltShift);
        a.press(ALT_L, KeyKind::Alt, 0);
        a.press(SHIFT_L, KeyKind::Shift, 0);
        assert!(a.armed());
        assert!(a.release(ALT_L), "Alt+Shift switches");
        a.release(SHIFT_L);
        a.press(ALT_L, KeyKind::Alt, 0);
        a.press(SHIFT_L, KeyKind::Shift, 0);
        a.press(CTRL_L, KeyKind::Ctrl, 0);
        assert!(a.dirty(), "Ctrl+Alt+Shift is a shortcut");
        a.release(CTRL_L);
        assert!(!a.release(SHIFT_L) && !a.release(ALT_L));
        // Ctrl+Shift does nothing in Alt+Shift mode.
        a.press(CTRL_L, KeyKind::Ctrl, 0);
        a.press(SHIFT_L, KeyKind::Shift, 0);
        assert!(!a.release(SHIFT_L) && !a.release(CTRL_L));
    }

    #[test]
    fn a_mouse_button_spoils_the_switch() {
        let mut m = ctrl_shift();
        m.button();
        assert!(!m.dirty(), "a click alone changes nothing");
        m.press(CTRL_L, KeyKind::Ctrl, 0);
        m.press(SHIFT_L, KeyKind::Shift, 0);
        m.button();
        assert!(m.dirty() && !m.armed());
        assert!(!m.release(CTRL_L) && !m.release(SHIFT_L));
        m.press(CTRL_L, KeyKind::Ctrl, 0);
        m.press(SHIFT_L, KeyKind::Shift, 0);
        assert!(m.release(CTRL_L), "the next clean press works again");
        m.release(SHIFT_L);
    }

    #[test]
    fn repeats_unknown_releases_and_missed_releases() {
        let mut m = ctrl_shift();
        m.press(CTRL_L, KeyKind::Ctrl, 0);
        m.press(CTRL_L, KeyKind::Ctrl, 0);
        m.press(SHIFT_L, KeyKind::Shift, 0);
        m.press(SHIFT_L, KeyKind::Shift, 0);
        assert!(m.armed(), "auto-repeat is no other key");
        assert!(!m.release(KEY_T), "a release of a key never seen does nothing");
        assert!(m.armed());

        // The releases of Ctrl and T were missed (both are up now).
        let mut m = ctrl_shift();
        m.press(CTRL_L, KeyKind::Ctrl, 100);
        assert!(!m.has_stale(1100) && m.has_stale(1101));
        m.press(KEY_T, KeyKind::Other, 200);
        assert!(m.dirty());
        assert!(!m.has_stale(300), "a recently pressed non-trigger key (e.g. WASD) must not force a round trip");
        assert!(m.has_stale(1201), "stale once held longer than STALE_MS");
        m.forget_stale(300, |_| false);
        assert!(m.is_held(CTRL_L) && !m.is_held(KEY_T), "a young Ctrl stays: its release may be queued");
        assert!(m.dirty(), "still the same shortcut");
        m.forget_stale(5000, |c| c == SHIFT_L);
        assert!(!m.dirty() && !m.is_held(CTRL_L), "nothing is held any more");
        m.press(SHIFT_L, KeyKind::Shift, 5000);
        m.press(CTRL_L, KeyKind::Ctrl, 5010);
        assert!(m.armed());
        // Shift held for long and still down: it stays.
        m.forget_stale(9000, |c| c == SHIFT_L || c == CTRL_L);
        assert!(m.armed());
        assert!(m.release(SHIFT_L));
        // Server time wraps around.
        let mut w = ctrl_shift();
        w.press(CTRL_L, KeyKind::Ctrl, u32::MAX - 10);
        assert!(!w.has_stale(20), "30 ms across the wrap");
    }

    #[test]
    fn forget_stale_refreshes_confirmed_held_keys_to_avoid_query_keymap_storms() {
        let mut m = ctrl_shift();
        m.press(KEY_T, KeyKind::Other, 0);
        assert!(m.has_stale(1200));
        // Verified still down at t=1200: timestamp refreshes to 1200.
        m.forget_stale(1200, |c| c == KEY_T);
        assert!(m.is_held(KEY_T));
        m.press(SHIFT_L, KeyKind::Shift, 1200);
        assert!(!m.has_stale(1500), "confirmed held key must stay fresh for STALE_MS");
        assert!(!m.has_stale(2200));
        assert!(m.has_stale(2201));
    }

    #[test]
    fn both_ctrl_keys_and_a_shift() {
        let mut m = ctrl_shift();
        m.press(CTRL_L, KeyKind::Ctrl, 0);
        m.press(CTRL_R, KeyKind::Ctrl, 0);
        m.press(SHIFT_L, KeyKind::Shift, 0);
        assert!(m.armed());
        assert!(m.release(CTRL_R));
        assert!(!m.release(CTRL_L));
        assert!(!m.release(SHIFT_L));
    }

    #[test]
    fn re_pressing_while_one_is_held_switches_again() {
        let mut m = ctrl_shift();
        m.press(SHIFT_L, KeyKind::Shift, 0);
        m.press(CTRL_L, KeyKind::Ctrl, 0);
        assert!(m.release(CTRL_L));
        m.press(CTRL_L, KeyKind::Ctrl, 0);
        assert!(m.armed(), "Shift held, Ctrl tapped again");
        assert!(m.release(CTRL_L));
        assert!(!m.release(SHIFT_L));
    }

    #[test]
    fn groups_wrap_around() {
        assert_eq!(next_group(0, 2), 1);
        assert_eq!(next_group(1, 2), 0);
        assert_eq!(next_group(2, 4), 3);
        assert_eq!(next_group(3, 4), 0);
        assert_eq!(next_group(7, 3), 0, "an out-of-range group counts as the last");
        assert_eq!(next_group(0, 0), 0);
        assert_eq!(next_group(0, 1), 0);
    }

    #[test]
    fn modifier_keycodes_come_from_the_mapping() {
        // Keycodes 8.., two keysyms each.
        let syms = [
            0xff1b, 0, // 8 Escape
            0, XK_CONTROL_L, // 9: only the second column is set
            XK_SHIFT_L, 0, // 10
            XK_ALT_L, 0xffe7, // 11 Alt_L / Meta_L
            0xfe03, 0, // 12 ISO_Level3_Shift is not Alt
            XK_SHIFT_R, 0, // 13
            XK_CONTROL_R, 0, // 14
            0x61, 0x41, // 15 a A
        ];
        let m = modifier_codes(8, 2, &syms);
        assert_eq!(m.get(&9), Some(&KeyKind::Ctrl));
        assert_eq!(m.get(&10), Some(&KeyKind::Shift));
        assert_eq!(m.get(&11), Some(&KeyKind::Alt));
        assert_eq!(m.get(&13), Some(&KeyKind::Shift));
        assert_eq!(m.get(&14), Some(&KeyKind::Ctrl));
        assert_eq!(m.len(), 5, "Escape, Level3 and letters are other keys");
        assert!(key_down(&[0, 0b10], 9));
        assert!(!key_down(&[0, 0b10], 8));
        assert!(!key_down(&[0], 200));
    }

    #[test]
    fn xkb_group_clamp_and_numlock_args() {
        assert_eq!(clamp_group(2, 4), Some(2));
        assert_eq!(clamp_group(3, 2), Some(1));
        assert_eq!(clamp_group(0, 0), None);
        assert_eq!(numlock_lock_args(ModMask::M2, Some(true)), (ModMask::M2, ModMask::M2));
        assert_eq!(numlock_lock_args(ModMask::M2, Some(false)), (ModMask::M2, ModMask::default()));
        assert_eq!(numlock_lock_args(ModMask::M2, None), (ModMask::default(), ModMask::default()));
    }

    #[test]
    fn keybinder_remaps_are_found_only_when_there_are_some() {
        let dir = std::env::temp_dir().join(format!("nfua-session-remaps-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("remaps.json");
        assert!(!has_keybinder_remaps(&f), "no file");
        for (text, want) in [
            (r#"{"remaps": {"CAPS": "Menu"}}"#, true),
            (r#"{"remaps": {}}"#, false),
            (r#"{"other": 1}"#, false),
            ("{", false),
            ("[]", false),
        ] {
            fs::write(&f, text).unwrap();
            assert_eq!(has_keybinder_remaps(&f), want, "{text}");
        }
        assert!(keybinder_remaps_file().ends_with("nfua/keybinder/remaps.json"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fast_typing_rollover_still_switches() {
        let mut m = ctrl_shift();
        m.press(38, KeyKind::Other, 100); // 'a' down
        m.press(CTRL_L, KeyKind::Ctrl, 110);
        assert!(!m.dirty(), "pre-existing rollover key must not poison dirty");
        assert!(!m.release(38)); // 'a' up 10ms later
        m.press(SHIFT_L, KeyKind::Shift, 125);
        assert!(m.armed());
        assert!(m.release(CTRL_L));
        assert!(!m.release(SHIFT_L));
    }

    #[test]
    fn game_wasd_hold_never_switches_on_ctrl_shift() {
        let mut m = ctrl_shift();
        m.press(25, KeyKind::Other, 100); // 'w' down
        m.press(CTRL_L, KeyKind::Ctrl, 200);
        m.press(SHIFT_L, KeyKind::Shift, 220);
        assert!(!m.armed(), "holding W blocks arming");
        assert!(!m.release(CTRL_L));
        assert!(!m.release(SHIFT_L));
        assert!(!m.release(25));
    }

    #[test]
    fn chord_shortcuts_block_switch_even_after_key_release() {
        let mut m = ctrl_shift();
        m.press(CTRL_L, KeyKind::Ctrl, 100);
        m.press(54, KeyKind::Other, 110); // 'c' down while Ctrl held
        assert!(!m.release(54)); // 'c' up
        m.press(SHIFT_L, KeyKind::Shift, 120);
        assert!(!m.armed(), "Ctrl+C then Shift must not switch");
        assert!(!m.release(CTRL_L));
        assert!(!m.release(SHIFT_L));

        let mut m2 = ctrl_shift();
        m2.press(CTRL_L, KeyKind::Ctrl, 100);
        m2.press(SHIFT_L, KeyKind::Shift, 110);
        m2.press(54, KeyKind::Other, 120); // 'c' down
        assert!(!m2.release(54));
        assert!(!m2.release(CTRL_L));
        assert!(!m2.release(SHIFT_L));
    }

    #[test]
    fn phantom_other_key_under_stale_ms_evicted_before_switch() {
        let mut m = ctrl_shift();
        m.press(38, KeyKind::Other, 100); // 'a' down, release missed
        assert!(m.has_other_held());
        assert!(!m.has_stale(150), "50 ms is well below STALE_MS");
        // On Ctrl press at t=150, query_keymap reports 'a' is NOT physically down.
        m.forget_stale(150, |_| false);
        assert!(!m.has_other_held());
        m.press(CTRL_L, KeyKind::Ctrl, 150);
        m.press(SHIFT_L, KeyKind::Shift, 170);
        assert!(m.armed());
        assert!(m.release(SHIFT_L));
        assert!(!m.release(CTRL_L));
    }

    #[test]
    fn all_ctrl_shift_side_and_order_combinations_switch_once() {
        for (first, k1, second, k2) in [
            (CTRL_L, KeyKind::Ctrl, SHIFT_L, KeyKind::Shift),
            (CTRL_R, KeyKind::Ctrl, SHIFT_R, KeyKind::Shift),
            (SHIFT_L, KeyKind::Shift, CTRL_L, KeyKind::Ctrl),
        ] {
            let mut m = ctrl_shift();
            m.press(first, k1, 0);
            m.press(second, k2, 10);
            assert!(m.armed());
            assert!(m.release(first));
            assert!(!m.release(second));
        }
    }
}
