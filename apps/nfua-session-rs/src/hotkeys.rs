//! Global hotkeys: accelerator parser, `hotkeys.json`, the importer for old shortcut files and
//! the passive `XGrabKey` engine.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use nfua_common_rs::{config as store, paths, session};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, KeyPressEvent, ModMask, Window};
use x11rb::rust_connection::RustConnection;

use crate::keysyms::keysym_from_name;
use crate::rawkeys::RawKeys;

pub const MOD_SHIFT: u8 = 1;
pub const MOD_CTRL: u8 = 1 << 1;
pub const MOD_ALT: u8 = 1 << 2;
pub const MOD_SUPER: u8 = 1 << 3;
pub const MOD_META: u8 = 1 << 4;
pub const MOD_HYPER: u8 = 1 << 5;

const XK_NUM_LOCK: u32 = 0xff7f;
const XK_SCROLL_LOCK: u32 = 0xff14;
const XK_DELETE: u32 = 0xffff;
const XK_KP_DELETE: u32 = 0xff9f;
/// What Ctrl+Alt+Del runs, whatever `hotkeys.json` says.
const SECURITY_COMMAND: [&str; 2] = ["nfua-cad", "--show"];
/// Hotkeys that work over fullscreen programs without `"raw": true`.
///
/// The screen snip key is one of them: snipping an open popup (combobox dropdown, context menu)
/// is the point, and such a popup holds an active keyboard grab that blocks every passive grab, so
/// the first press used to vanish into the popup.
const DEFAULT_RAW: &[&str] = &[
    "<Primary><Shift>Escape",
    "<Super><Shift>s",
    "<Super>l",
    "<Alt>z",
    "XF86AudioRaiseVolume",
    "XF86AudioLowerVolume",
    "XF86AudioMute",
    "XF86MonBrightnessUp",
    "XF86MonBrightnessDown",
    "XF86KbdBrightnessUp",
    "XF86KbdBrightnessDown",
    "XF86AudioPlay",
    "XF86AudioPause",
    "XF86AudioStop",
    "XF86AudioNext",
    "XF86AudioPrev",
    "XF86TouchpadToggle",
    "XF86RFKill",
    "XF86Display",
    "Menu",
    "<Alt>grave",
    "<Alt>comma",
    "<Alt>q",
    "<Alt>Pause",
];
const MODIFIER_NAMES: &[(u8, &str)] = &[
    (MOD_CTRL, "<Primary>"),
    (MOD_SHIFT, "<Shift>"),
    (MOD_ALT, "<Alt>"),
    (MOD_SUPER, "<Super>"),
    (MOD_META, "<Meta>"),
    (MOD_HYPER, "<Hyper>"),
];

/// A parsed accelerator such as `<Primary><Alt>Delete`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Accel {
    /// `MOD_*` bits.
    pub mods: u8,
    /// Fixed `Mod1..Mod5` bits written literally in the accelerator.
    pub raw_mods: u16,
    pub keysym: u32,
    pub key: String,
}

impl Accel {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut rest = text.trim();
        let (mut mods, mut raw_mods) = (0u8, 0u16);
        while let Some(open) = rest.strip_prefix('<') {
            // A bare "<" is the key itself.
            let Some((name, tail)) = open.split_once('>') else { break };
            match name.to_ascii_lowercase().as_str() {
                "primary" | "control" | "ctrl" | "ctl" => mods |= MOD_CTRL,
                "shift" | "shft" => mods |= MOD_SHIFT,
                "alt" => mods |= MOD_ALT,
                "super" => mods |= MOD_SUPER,
                "meta" => mods |= MOD_META,
                "hyper" => mods |= MOD_HYPER,
                "mod1" => raw_mods |= 1 << 3,
                "mod2" => raw_mods |= 1 << 4,
                "mod3" => raw_mods |= 1 << 5,
                "mod4" => raw_mods |= 1 << 6,
                "mod5" => raw_mods |= 1 << 7,
                _ => return Err(format!("unknown modifier <{name}> in {text:?}")),
            }
            rest = tail;
        }
        if rest.is_empty() {
            return Err(format!("no key in {text:?}"));
        }
        let mut keysym = keysym_from_name(rest).ok_or_else(|| format!("unknown key {rest:?}"))?;
        // Letters are grabbed by their unshifted keysym: <Super>S and <Super>s are the same key.
        if (0x41..=0x5a).contains(&keysym) {
            keysym += 0x20;
        }
        let key = if (0x61..=0x7a).contains(&keysym) {
            char::from(keysym as u8).to_string()
        } else {
            rest.to_string()
        };
        Ok(Self { mods, raw_mods, keysym, key })
    }

    /// Text form with the modifiers in a fixed order.
    pub fn canonical(&self) -> String {
        let mut out = String::new();
        for (bit, name) in MODIFIER_NAMES {
            if self.mods & bit != 0 {
                out.push_str(name);
            }
        }
        for n in 1..=5 {
            if self.raw_mods & (1 << (n + 2)) != 0 {
                out.push_str(&format!("<Mod{n}>"));
            }
        }
        out.push_str(&self.key);
        out
    }

    pub fn same_combo(&self, other: &Self) -> bool {
        (self.mods, self.raw_mods, self.keysym) == (other.mods, other.raw_mods, other.keysym)
    }

    /// Ctrl+Alt+Del in any spelling: the keypad's Delete, Alt as Meta or Mod1, lock keys on top.
    pub fn is_security_chord(&self) -> bool {
        let alt = u16::from(ModMask::M1);
        let real = self.raw_mods & !u16::from(ModMask::M2 | ModMask::M3);
        matches!(self.keysym, XK_DELETE | XK_KP_DELETE)
            && self.mods & MOD_CTRL != 0
            && self.mods & !(MOD_CTRL | MOD_ALT | MOD_META) == 0
            && real & !alt == 0
            && (self.mods & (MOD_ALT | MOD_META) != 0 || real == alt)
    }

    /// A modifier on its own would swallow every combination that starts with it.
    fn is_lone_modifier(&self) -> bool {
        (0xffe1..=0xffee).contains(&self.keysym) && !(0xffe5..=0xffe6).contains(&self.keysym)
    }

    /// Keys where holding the key down should repeat the command.
    fn repeats(&self) -> bool {
        matches!(
            self.key.as_str(),
            "XF86AudioRaiseVolume" | "XF86AudioLowerVolume" | "XF86MonBrightnessUp"
                | "XF86MonBrightnessDown" | "XF86KbdBrightnessUp" | "XF86KbdBrightnessDown"
        )
    }
}

fn yes() -> bool {
    true
}

/// One entry of `hotkeys.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    pub accel: String,
    pub command: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub comment: String,
    /// Also works while a fullscreen program holds the keyboard. [`is_default_raw`] ones always do.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub raw: bool,
}

impl Hotkey {
    pub fn new(accel: &str, command: &str, comment: &str) -> Self {
        Self {
            accel: accel.into(),
            command: command.into(),
            enabled: true,
            comment: comment.into(),
            raw: false,
        }
    }
}

/// Keys of the system that have to work over every game.
pub fn is_default_raw(accel: &Accel) -> bool {
    DEFAULT_RAW.iter().any(|a| Accel::parse(a).is_ok_and(|a| a.same_combo(accel)))
}

/// Used in memory while there is no `hotkeys.json`.
pub fn default_hotkeys() -> Vec<Hotkey> {
    [
        ("<Primary><Alt>Delete", "nfua-cad --show", "Security page"),
        ("<Super>l", "loginctl lock-session", "Lock"),
        ("<Primary>Escape", "nfua-startmenu", "Start menu"),
        ("<Primary><Shift>Escape", "nfua-taskmgr --show", "Task manager"),
        ("<Super>e", "nfua-explorer", "Files"),
        ("<Super>r", "nfua-run", "Run"),
        ("<Super>s", "nfua-search", "Search"),
        ("<Super>v", "nfua-clipboard", "Clipboard history"),
        ("<Super>a", "nfua-actioncenter", "Action center"),
        ("<Super>x", "nfua-taskbar --winx", "Power menu"),
        ("<Super>i", "nfua-settings", "Settings"),
        ("<Super>g", "nfua-gamemode --toggle", "Game Mode"),
        ("<Super>period", "nfua-clipboard --emoji", "Emoji picker"),
        ("<Super>semicolon", "nfua-clipboard --emoji", "Emoji picker"),
        ("<Primary><Alt>t", "nfua-terminal", "Terminal"),
        ("<Super>p", "nfua-settings --project", "Display switcher"),
        ("XF86AudioRaiseVolume", "nfua-osd volume up", "Volume up"),
        ("XF86AudioLowerVolume", "nfua-osd volume down", "Volume down"),
        ("XF86AudioMute", "nfua-osd volume mute", "Mute"),
        ("XF86MonBrightnessUp", "nfua-osd brightness up", "Brightness up"),
        ("XF86MonBrightnessDown", "nfua-osd brightness down", "Brightness down"),
        ("XF86KbdBrightnessUp", "nfua-osd kbd-brightness up", "Keyboard brightness up"),
        ("XF86KbdBrightnessDown", "nfua-osd kbd-brightness down", "Keyboard brightness down"),
        ("XF86AudioPlay", "nfua-osd media play", "Play / pause"),
        ("XF86AudioPause", "nfua-osd media pause", "Pause"),
        ("XF86AudioStop", "nfua-osd media stop", "Stop"),
        ("XF86AudioNext", "nfua-osd media next", "Next track"),
        ("XF86AudioPrev", "nfua-osd media prev", "Previous track"),
        ("XF86TouchpadToggle", "nfua-osd touchpad toggle", "Toggle touchpad"),
        ("XF86TouchpadOn", "nfua-osd touchpad on", "Touchpad on"),
        ("XF86TouchpadOff", "nfua-osd touchpad off", "Touchpad off"),
        ("XF86RFKill", "nfua-osd airplane key", "Airplane mode"),
        ("XF86Display", "nfua-settings --project", "Display switcher"),
        ("<Super><Shift>s", "nfua-snip", "Screen snip"),
        // The guarded shutdown: a 5 s notice with Cancel focused, one instance at a time.
        ("<Alt>Pause", "nfua-power --countdown", "Shut down with notice"),
    ]
    .iter()
    .map(|(a, c, n)| Hotkey::new(a, c, n))
    .chain(CAPTURE_HOTKEYS.iter().map(|(a, c, n)| Hotkey {
        raw: true,
        ..Hotkey::new(a, c, n)
    }))
    .collect()
}

/// NFUA Capture's keys, exactly as a new account gets them (`/etc/skel`): they work over games.
/// Alt+Z opens the Capture Bar; the retired desktop overlay is never a default again.
const CAPTURE_HOTKEYS: &[(&str, &str, &str)] = &[
    ("<Alt>z", "nfua-capture-ctl menu", "nfua-capture: Capture Bar (in game)"),
    ("<Alt>F10", "nfua-capture-ctl save", "nfua-capture: Save Instant Replay"),
    ("<Alt>F9", "nfua-capture-ctl record toggle", "nfua-capture: Start / Stop Recording"),
    ("<Alt><Shift>F10", "nfua-capture-ctl replay toggle", "nfua-capture: Instant Replay On / Off"),
    ("<Alt>F11", "nfua-capture-ctl shot", "nfua-capture: Lossless Screenshot"),
];

/// The packaged hotkey list a new account starts with.
pub const SKEL_HOTKEYS: &str = "/etc/skel/.config/nfua/session/hotkeys.json";

/// How `hotkeys.json` read for use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyList {
    pub list: Vec<Hotkey>,
    /// Set when the file could not be used and the defaults stand in for it.
    pub problem: Option<String>,
}

/// Where a broken `hotkeys.json` is kept.
pub fn bad_copy_path(path: &Path) -> std::path::PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bad");
    path.with_file_name(name)
}

/// Parse a hotkey list; a list where not one entry has a usable key combination is as broken
/// as a cut-off file (every key off is the `"hotkeys": false` flag, never such a list).
fn parse_hotkey_list(bytes: &[u8]) -> Result<Vec<Hotkey>, String> {
    let list: Vec<Hotkey> = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if !list.is_empty() && !list.iter().any(|h| Accel::parse(&h.accel).is_ok()) {
        return Err("no entry has a usable key combination".into());
    }
    Ok(list)
}

/// What a broken or unreadable `hotkeys.json` falls back to: the packaged list at `skel` when it
/// is usable, else the built-in one.
pub fn fallback_hotkeys(skel: &Path) -> Vec<Hotkey> {
    fs::read(skel)
        .ok()
        .and_then(|b| parse_hotkey_list(&b).ok())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(default_hotkeys)
}

/// Read `hotkeys.json` for use; never fails and never changes anything. Missing or `[]` gives
/// the built-in list (see [`effective_hotkeys`]); a broken or unreadable file gives the defaults
/// plus the reason, so no reader ever ends up with zero hotkeys.
pub fn read_for_use(path: &Path, skel: &Path) -> HotkeyList {
    let problem = match fs::read(path) {
        Ok(bytes) => match parse_hotkey_list(&bytes) {
            Ok(list) => {
                return HotkeyList {
                    list: effective_hotkeys(Some(list)),
                    problem: None,
                }
            }
            Err(e) => format!("{} is broken ({e}); the default hotkeys are in use", path.display()),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return HotkeyList {
                list: default_hotkeys(),
                problem: None,
            }
        }
        Err(e) => format!("{} cannot be read ({e}); the default hotkeys are in use", path.display()),
    };
    HotkeyList {
        list: fallback_hotkeys(skel),
        problem: Some(problem),
    }
}

/// Move a broken `hotkeys.json` aside to `hotkeys.json.bad` (an older copy there is replaced)
/// and put the defaults in its place, so every key works again at once. The file is re-read
/// right before it is moved: one that is fine by now (a save that just finished) is kept.
/// Never fails: a read-only folder leaves the file where it is and the defaults still apply.
pub fn recover_broken(path: &Path, skel: &Path) -> HotkeyList {
    let read = read_for_use(path, skel);
    let Some(why) = read.problem else { return read };
    let bad = bad_copy_path(path);
    let moved = if fs::read(path).is_err() {
        Err("the file cannot be read".to_string())
    } else {
        fs::rename(path, &bad).map_err(|e| e.to_string())
    };
    let note = match moved {
        Ok(()) => match save_hotkeys(path, &read.list) {
            Ok(()) => format!("{why}; the broken file is kept as {} and the defaults were restored", bad.display()),
            Err(e) => format!("{why}; the broken file is kept as {} (defaults not saved: {e})", bad.display()),
        },
        Err(e) => format!("{why}; the file was left in place ({e})"),
    };
    HotkeyList {
        list: read.list,
        problem: Some(note),
    }
}

/// Notices for the hotkey list: a broken file in use right now, or a broken file that was
/// replaced by the defaults and still waits in `hotkeys.json.bad` (delete it to dismiss).
pub fn hotkey_notices(path: &Path, skel: &Path) -> Vec<String> {
    let mut out: Vec<String> = read_for_use(path, skel).problem.into_iter().collect();
    let bad = bad_copy_path(path);
    if bad.exists() {
        out.push(format!(
            "a broken hotkey list was replaced by the defaults; it is kept as {} (delete it to dismiss this notice)",
            bad.display()
        ));
    }
    out
}

/// The list to grab for what [`load_hotkeys`] read: a missing `hotkeys.json` and an empty `[]`
/// both mean the built-in defaults. Turning every hotkey off is the `"hotkeys": false` flag, and a
/// single hotkey is switched off with `"enabled": false`; an empty file never means "none".
pub fn effective_hotkeys(loaded: Option<Vec<Hotkey>>) -> Vec<Hotkey> {
    loaded.filter(|v| !v.is_empty()).unwrap_or_else(default_hotkeys)
}

/// Read `hotkeys.json`. `Ok(None)` when the file does not exist.
pub fn load_hotkeys(path: &Path) -> Result<Option<Vec<Hotkey>>, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn save_hotkeys(path: &Path, list: &[Hotkey]) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
    text.push('\n');
    store::atomic_write_text(path, &text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Split a command line into arguments (quotes and backslashes as in a shell, nothing is ever
/// evaluated). A leading `~/` becomes the home folder.
pub fn split_command(line: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur: Option<String> = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => out.extend(cur.take()),
            '\'' => {
                let word = cur.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err("unclosed ' in the command".into()),
                    }
                }
            }
            '"' => {
                let word = cur.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => word.push(c),
                            Some(c) => word.extend(['\\', c]),
                            None => return Err("unclosed \" in the command".into()),
                        },
                        Some(c) => word.push(c),
                        None => return Err("unclosed \" in the command".into()),
                    }
                }
            }
            '\\' => match chars.next() {
                Some(c) => cur.get_or_insert_with(String::new).push(c),
                None => return Err("the command ends with a backslash".into()),
            },
            '~' if cur.is_none() && matches!(chars.peek(), Some('/')) => {
                cur = Some(paths::home_dir().to_string_lossy().into_owned());
            }
            c => cur.get_or_insert_with(String::new).push(c),
        }
    }
    out.extend(cur);
    match out.first() {
        Some(p) if !p.is_empty() => Ok(out),
        _ => Err("empty command".into()),
    }
}

/// Whether `command` opens the security screen.
pub fn is_security_command(command: &str) -> bool {
    split_command(command).is_ok_and(|argv| {
        argv[0].rsplit('/').next() == Some(SECURITY_COMMAND[0]) && argv[1..] == SECURITY_COMMAND[1..]
    })
}

/// Commands that may run while the session is locked: they only lock it or show the security
/// page, which enforces the lock itself.
pub fn allowed_while_locked(argv: &[String]) -> bool {
    let Some(program) = argv.first() else { return false };
    let base = program.rsplit('/').next().unwrap_or(program);
    let args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
    matches!(
        (base, args.as_slice()),
        ("nfua-cad", ["--show"]) | ("nfua-lockscreen", ["--lock"]) | ("loginctl", ["lock-session"])
    )
}

// ------------------------------------------------------------------ import of old shortcuts

/// What [`import_legacy_xfce_shortcuts`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub hotkeys: Vec<Hotkey>,
    /// Window manager actions (`accel`, `action`): they belong to the window manager.
    pub window_manager: Vec<(String, String)>,
    /// Entries that could not be used, with the reason.
    pub skipped: Vec<(String, String)>,
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        let Some(end) = rest.find(';') else { break };
        let name = &rest[1..end];
        let ch = match name {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => name.strip_prefix('#').and_then(|n| {
                n.strip_prefix(['x', 'X'])
                    .map_or_else(|| n.parse().ok(), |h| u32::from_str_radix(h, 16).ok())
                    .and_then(char::from_u32)
            }),
        };
        match ch {
            Some(c) => out.push(c),
            None => out.push_str(&rest[..=end]),
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Attributes of a start tag body (`property name="x" type='y'`).
fn xml_attr(tag: &str, wanted: &str) -> Option<String> {
    let mut rest = tag.split_once(char::is_whitespace)?.1;
    while let Some((name, after)) = rest.split_once('=') {
        let after = after.trim_start();
        let quote = after.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let (value, tail) = after[1..].split_once(quote)?;
        if name.trim() == wanted {
            return Some(xml_unescape(value));
        }
        rest = tail;
    }
    None
}

pub(crate) struct XmlProp {
    pub(crate) path: Vec<String>,
    pub(crate) kind: String,
    pub(crate) value: String,
}

/// Flatten the nested `<property>` elements of a settings channel file.
pub(crate) fn xml_properties(text: &str) -> Result<Vec<XmlProp>, String> {
    let mut out = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut rest = text;
    let mut seen_channel = false;
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            let end = comment.find("-->").ok_or("unclosed comment")?;
            rest = &comment[end + 3..];
            continue;
        }
        // A ">" inside a quoted attribute does not end the tag.
        let mut quote = None;
        let end = rest
            .char_indices()
            .find(|(_, c)| match quote {
                Some(q) => {
                    if *c == q {
                        quote = None;
                    }
                    false
                }
                None if matches!(c, '"' | '\'') => {
                    quote = Some(*c);
                    false
                }
                None => *c == '>',
            })
            .map(|(i, _)| i)
            .ok_or("unclosed tag")?;
        let tag = &rest[..end];
        rest = &rest[end + 1..];
        let name = tag
            .trim_end_matches('/')
            .split_whitespace()
            .next()
            .unwrap_or("");
        match name {
            "channel" => seen_channel = true,
            "/property" => {
                stack.pop().ok_or("unbalanced </property>")?;
            }
            "property" => {
                let mut path = stack.clone();
                path.push(xml_attr(tag, "name").ok_or("a property without a name")?);
                if !tag.ends_with('/') {
                    stack = path.clone();
                }
                out.push(XmlProp {
                    path,
                    kind: xml_attr(tag, "type").unwrap_or_default(),
                    value: xml_attr(tag, "value").unwrap_or_default(),
                });
            }
            _ => {}
        }
    }
    if !seen_channel {
        return Err("not a settings channel file".into());
    }
    if !stack.is_empty() {
        return Err("the file ends inside a property".into());
    }
    Ok(out)
}

/// Read the keyboard shortcut file of the previous desktop (`xfce4-keyboard-shortcuts.xml`).
/// The `custom` commands count; the `default` ones only when `custom` does not override them.
pub fn import_legacy_xfce_shortcuts(xml_path: &Path) -> Result<ImportReport, String> {
    let text = fs::read_to_string(xml_path).map_err(|e| format!("{}: {e}", xml_path.display()))?;
    parse_legacy_shortcuts(&text).map_err(|e| format!("{}: {e}", xml_path.display()))
}

/// The parser behind [`import_legacy_xfce_shortcuts`].
pub fn parse_legacy_shortcuts(text: &str) -> Result<ImportReport, String> {
    let props = xml_properties(text)?;
    let overrides = |area: &str| {
        props
            .iter()
            .any(|p| p.path == [area, "custom", "override"] && p.value == "true")
    };
    let mut report = ImportReport::default();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for section in ["custom", "default"] {
        for p in &props {
            let [area, sec, accel] = p.path.as_slice() else { continue };
            let commands = area == "commands";
            if sec != section
                || accel == "override"
                || !(commands || area == "xfwm4")
                || (section == "default" && overrides(area))
            {
                continue;
            }
            // An empty custom entry switches the default one off, so it counts as seen too.
            if !seen.insert((area.clone(), accel.clone())) || p.kind != "string" {
                continue;
            }
            if p.value.trim().is_empty() {
                report.skipped.push((accel.clone(), "no command".into()));
            } else if !commands {
                report.window_manager.push((accel.clone(), p.value.clone()));
            } else if let Err(why) = Accel::parse(accel).and_then(|_| split_command(&p.value)) {
                report.skipped.push((accel.clone(), why));
            } else {
                report.hotkeys.push(Hotkey::new(accel, &p.value, "imported"));
            }
        }
    }
    Ok(report)
}

/// Import `xml` into `target`. Combinations already in `target` keep their own command.
pub fn import_into(xml: &Path, target: &Path) -> Result<Value, String> {
    let report = import_legacy_xfce_shortcuts(xml)?;
    let existing = load_hotkeys(target)?;
    let existed = existing.is_some();
    let mut list = existing.unwrap_or_default();
    let mut combos: Vec<Accel> = list.iter().filter_map(|h| Accel::parse(&h.accel).ok()).collect();
    let mut added = 0;
    for h in &report.hotkeys {
        let Ok(accel) = Accel::parse(&h.accel) else { continue };
        if !combos.iter().any(|c| c.same_combo(&accel)) {
            combos.push(accel);
            list.push(h.clone());
            added += 1;
        }
    }
    // An empty `[]` would replace the built-in defaults with nothing at all.
    if existed || !list.is_empty() {
        save_hotkeys(target, &list)?;
    }
    Ok(json!({
        "imported": added,
        "already_present": report.hotkeys.len() - added,
        "window_manager": report.window_manager,
        "skipped": report.skipped,
        "file": target.to_string_lossy(),
    }))
}

// ---------------------------------------------------------------------------- grab engine

/// Modifier mask (`Mod2` fallback) currently holding `XK_NUM_LOCK`.
pub(crate) fn numlock_mod_mask(conn: &RustConnection) -> ModMask {
    let bits = Keymap::load(conn)
        .map(|km| km.numlock_bits())
        .unwrap_or_else(|_| u16::from(ModMask::M2));
    for (bit, m) in [
        (1 << 3, ModMask::M1),
        (1 << 4, ModMask::M2),
        (1 << 5, ModMask::M3),
        (1 << 6, ModMask::M4),
        (1 << 7, ModMask::M5),
    ] {
        if bits & bit != 0 {
            return m;
        }
    }
    ModMask::M2
}

/// Every combination of the lock modifiers in `locks`, each once.
pub fn lock_permutations(locks: &[u16]) -> Vec<u16> {
    let mut out = vec![0u16];
    for &bit in locks {
        for i in 0..out.len() {
            if bit != 0 && !out.contains(&(out[i] | bit)) {
                out.push(out[i] | bit);
            }
        }
    }
    out
}

/// Snapshot of the server's keyboard and modifier mapping.
struct Keymap {
    min: u8,
    per: usize,
    syms: Vec<u32>,
    alt: u16,
    superr: u16,
    meta: u16,
    hyper: u16,
    locks: Vec<u16>,
    mod_bits: [u16; 256],
}

impl Keymap {
    fn load(conn: &RustConnection) -> Result<Self, Box<dyn std::error::Error>> {
        let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
        // A server that sends min > max (or the full 0..=255 range) gets no wrap-around here.
        let count = max.checked_sub(min).and_then(|d| d.checked_add(1)).ok_or("bad keycode range")?;
        let kb = conn.get_keyboard_mapping(min, count)?.reply()?;
        let mm = conn.get_modifier_mapping()?.reply()?;
        let mut km = Self {
            min,
            per: usize::from(kb.keysyms_per_keycode).max(1),
            syms: kb.keysyms,
            alt: 0,
            superr: 0,
            meta: 0,
            hyper: 0,
            locks: Vec::new(),
            mod_bits: [0; 256],
        };
        let per_mod = usize::from(mm.keycodes_per_modifier()).max(1);
        let find = |wanted: &[u32]| -> u16 {
            mm.keycodes
                .chunks(per_mod)
                .enumerate()
                .skip(3)
                .find(|(_, codes)| {
                    codes
                        .iter()
                        .any(|&c| c != 0 && km.row(c).iter().any(|s| wanted.contains(s)))
                })
                .map_or(0, |(i, _)| 1 << i)
        };
        let or = |found: u16, usual: ModMask| if found == 0 { u16::from(usual) } else { found };
        let alt = or(find(&[0xffe9, 0xffea]), ModMask::M1);
        let superr = or(find(&[0xffeb, 0xffec]), ModMask::M4);
        let meta = or(find(&[0xffe7, 0xffe8]), ModMask::M1);
        let hyper = or(find(&[0xffed, 0xffee]), ModMask::M4);
        let locks = vec![
            u16::from(ModMask::LOCK),
            find(&[XK_NUM_LOCK]),
            find(&[XK_SCROLL_LOCK]),
        ];
        (km.alt, km.superr, km.meta, km.hyper, km.locks) = (alt, superr, meta, hyper, locks);
        let lock_mask = km.lock_mask();
        for (i, codes) in mm.keycodes.chunks(per_mod).enumerate().take(8) {
            let bit = (1u16 << i) & !lock_mask;
            if bit == 0 {
                continue;
            }
            for &c in codes {
                if c != 0 {
                    km.mod_bits[usize::from(c)] |= bit;
                }
            }
        }
        Ok(km)
    }

    fn row(&self, code: u8) -> &[u32] {
        let start = usize::from(code.saturating_sub(self.min)) * self.per;
        self.syms.get(start..start + self.per).unwrap_or(&[])
    }

    fn lock_mask(&self) -> u16 {
        self.locks.iter().fold(0, |a, b| a | b)
    }

    fn numlock_bits(&self) -> u16 {
        self.locks.get(1).copied().filter(|&b| b != 0).unwrap_or_else(|| u16::from(ModMask::M2))
    }

    /// Keycodes producing `keysym` and whether Shift is part of it. Unshifted keys of the first
    /// layout win, so hotkeys stay on the same physical key in every layout.
    fn codes(&self, keysym: u32) -> (Vec<u8>, bool) {
        let in_columns = |cols: std::ops::Range<usize>| -> Vec<u8> {
            (0..self.syms.len() / self.per)
                .map_while(|i| u8::try_from(usize::from(self.min) + i).ok())
                .filter(|&c| {
                    let row = self.row(c);
                    cols.clone().any(|n| row.get(n) == Some(&keysym))
                })
                .collect()
        };
        let plain = in_columns(0..1);
        if !plain.is_empty() {
            return (plain, false);
        }
        let shifted = in_columns(1..2);
        if !shifted.is_empty() {
            return (shifted, true);
        }
        (in_columns(2..self.per.max(2)), false)
    }

    fn mask(&self, accel: &Accel, shifted: bool) -> u16 {
        let mut m = accel.raw_mods;
        for (bit, mask) in [
            (MOD_SHIFT, u16::from(ModMask::SHIFT)),
            (MOD_CTRL, u16::from(ModMask::CONTROL)),
            (MOD_ALT, self.alt),
            (MOD_SUPER, self.superr),
            (MOD_META, self.meta),
            (MOD_HYPER, self.hyper),
        ] {
            if accel.mods & bit != 0 {
                m |= mask;
            }
        }
        if shifted {
            m |= u16::from(ModMask::SHIFT);
        }
        m
    }
}

/// One enabled hotkey and what became of it.
pub struct Binding {
    pub accel: String,
    pub argv: Vec<String>,
    /// Why the hotkey cannot work at all (bad accelerator, duplicate, no such key). A grab another
    /// program holds is not such an error: see `conflicts`.
    pub error: Option<String>,
    /// Also taken from raw events.
    pub raw: bool,
    parsed: Option<Accel>,
    codes: Vec<u8>,
    mask: u16,
    /// Passive grabs (keycode and modifier combinations) this hotkey needs.
    tuples: usize,
    /// Of those, the ones another program holds.
    conflicts: usize,
}

impl Binding {
    /// `cad_free` = root released Ctrl+Alt+Del. Otherwise it opens the security screen here too.
    fn new(h: &Hotkey, cad_free: bool) -> Self {
        let mut b = Self {
            accel: h.accel.clone(),
            argv: Vec::new(),
            error: None,
            raw: false,
            parsed: None,
            codes: Vec::new(),
            mask: 0,
            tuples: 0,
            conflicts: 0,
        };
        let command = |a: &Accel| {
            if !cad_free && a.is_security_chord() {
                return Ok(SECURITY_COMMAND.map(String::from).to_vec());
            }
            split_command(&h.command)
        };
        match Accel::parse(&h.accel).and_then(|a| command(&a).map(|argv| (a, argv))) {
            Ok((a, _)) if a.is_lone_modifier() => {
                b.error = Some("a modifier key alone cannot be a hotkey".into());
            }
            Ok((a, argv)) => {
                b.accel = a.canonical();
                b.raw = h.raw || is_default_raw(&a);
                b.parsed = Some(a);
                b.argv = argv;
            }
            Err(why) => b.error = Some(why),
        }
        b
    }

    /// The accelerator and the command to run.
    pub fn job(&self) -> (String, Vec<String>) {
        (self.accel.clone(), self.argv.clone())
    }

    /// Raw presses count for every usable raw hotkey, whatever happened to its passive grabs: the
    /// system keys must work over fullscreen programs even when one of them grabbed a combination
    /// (or a lock-state variant of it) passively.
    fn takes_raw(&self) -> bool {
        self.raw && self.parsed.is_some() && self.error.is_none() && !self.codes.is_empty()
    }

    /// Why the hotkey does not fully work, for `--status`.
    fn problem(&self) -> Option<String> {
        if let Some(e) = &self.error {
            return Some(e.clone());
        }
        (self.conflicts > 0).then(|| {
            if self.conflicts < self.tuples {
                format!(
                    "another program has grabbed these keys in {} of {} lock states",
                    self.conflicts, self.tuples
                )
            } else {
                "another program has grabbed these keys".to_string()
            }
        })
    }
}

/// First pause before grabs another program held are asked for again; it doubles each time.
const GRAB_RETRY_BASE: Duration = Duration::from_secs(2);
/// Timed retries after one change (reload or keyboard mapping); then only the next change retries.
const GRAB_RETRY_LIMIT: u32 = 6;

/// When the timed retry number `attempt` (0-based) is due after `now`.
pub fn grab_retry_at(now: Instant, attempt: u32) -> Option<Instant> {
    (attempt < GRAB_RETRY_LIMIT).then(|| now + GRAB_RETRY_BASE.saturating_mul(1 << attempt))
}

/// Keycodes held down, as seen in the raw event stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct KeySet([u64; 4]);

impl KeySet {
    fn has(&self, code: u8) -> bool {
        self.0[usize::from(code >> 6)] & (1u64 << (code & 63)) != 0
    }
    /// Mark `code` down; `true` when it was down already.
    fn insert(&mut self, code: u8) -> bool {
        let was = self.has(code);
        self.0[usize::from(code >> 6)] |= 1u64 << (code & 63);
        was
    }
    fn remove(&mut self, code: u8) {
        self.0[usize::from(code >> 6)] &= !(1u64 << (code & 63));
    }
}

/// Passive key grabs on the root window.
pub struct HotkeyEngine {
    root: Window,
    bindings: Vec<Binding>,
    lock_mask: u16,
    /// Non-lock modifier bits per keycode from `GetModifierMapping`.
    mod_bits: [u16; 256],
    /// Bitset of modifier keycodes currently held down.
    held_mod_codes: [u64; 4],
    /// Cached OR of `mod_bits[c]` for all keycodes in `held_mod_codes`.
    held_mods: u16,
    /// Keycode and modifiers of every grab the server gave us.
    held: HashSet<(u8, u16)>,
    /// Keycode, modifiers and time of the last key release.
    last_release: Option<(u8, u16, u32)>,
    /// Keys down in the raw event stream: a raw press of a key that is down already is a repeat.
    raw_down: KeySet,
    /// True after a lone Super press with no other modifier held, cleared on any other key or click.
    super_tap_armed: bool,
    /// Keycode and time of the last raw release (a repeat can come as a release and a press).
    last_raw_release: Option<(u8, u32)>,
    raw: RawKeys,
    /// When grabs another program held are asked for again, and how often that happened already.
    retry_at: Option<Instant>,
    retries: u32,
}

impl HotkeyEngine {
    pub fn new(root: Window) -> Self {
        Self {
            root,
            bindings: Vec::new(),
            lock_mask: 0,
            mod_bits: [0; 256],
            held_mod_codes: [0; 4],
            held_mods: 0,
            held: HashSet::new(),
            last_release: None,
            raw_down: KeySet::default(),
            super_tap_armed: false,
            last_raw_release: None,
            raw: RawKeys::default(),
            retry_at: None,
            retries: 0,
        }
    }

    pub fn bindings(&self) -> &[Binding] {
        &self.bindings
    }

    /// Replace all hotkeys and grab them.
    pub fn set_hotkeys(&mut self, conn: &RustConnection, list: &[Hotkey]) -> Result<(), Box<dyn std::error::Error>> {
        self.bindings = Vec::new();
        let cad_free = session::cad_rebind_allowed();
        for h in list.iter().filter(|h| h.enabled) {
            let mut b = Binding::new(h, cad_free);
            if let Some(a) = &b.parsed {
                if self.bindings.iter().any(|o| o.parsed.as_ref().is_some_and(|p| p.same_combo(a))) {
                    b.error = Some("the same keys are already used above".into());
                    b.parsed = None;
                }
            }
            self.bindings.push(b);
        }
        self.retries = 0;
        self.regrab(conn)
    }

    /// Bring the grabs in line with the hotkeys and the keyboard mapping. Only differences are
    /// sent: the server reports a new mapping whenever another keyboard is used, and a grab
    /// that is let go for a moment would lose the key being pressed.
    ///
    /// Ownership is kept per (keycode, modifiers) grab: when another program holds one lock-state
    /// variant, the other variants stay ours and the held one is asked for again later.
    pub fn regrab(&mut self, conn: &RustConnection) -> Result<(), Box<dyn std::error::Error>> {
        self.regrab_at(conn, Instant::now())
    }

    fn regrab_at(&mut self, conn: &RustConnection, now: Instant) -> Result<(), Box<dyn std::error::Error>> {
        let km = Keymap::load(conn)?;
        self.lock_mask = km.lock_mask();
        let locks = lock_permutations(&km.locks);
        let mut wanted: Vec<(usize, (u8, u16))> = Vec::new();
        for (i, b) in self.bindings.iter_mut().enumerate() {
            b.tuples = 0;
            b.conflicts = 0;
            let Some(accel) = &b.parsed else { continue };
            let (codes, shifted) = km.codes(accel.keysym);
            b.mask = km.mask(accel, shifted) & !self.lock_mask;
            b.error = codes
                .is_empty()
                .then(|| "this keyboard has no such key".to_string());
            for &code in &codes {
                wanted.extend(locks.iter().map(|extra| (i, (code, b.mask | extra))));
            }
            b.tuples = codes.len() * locks.len();
            b.codes = codes;
        }
        let keep: HashSet<(u8, u16)> = wanted.iter().map(|(_, g)| *g).collect();
        for &(code, mask) in self.held.difference(&keep) {
            conn.ungrab_key(code, self.root, ModMask::from(mask))?;
        }
        self.held.retain(|g| keep.contains(g));
        // All requests go out first; checking the replies afterwards costs one round trip.
        let mut cookies = Vec::new();
        for (i, (code, mask)) in wanted {
            if !self.held.contains(&(code, mask)) {
                let cookie = conn.grab_key(
                    false,
                    self.root,
                    ModMask::from(mask),
                    code,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?;
                cookies.push((i, (code, mask), cookie));
            }
        }
        for (i, grab, cookie) in cookies {
            if cookie.check().is_ok() {
                self.held.insert(grab);
            } else {
                self.bindings[i].conflicts += 1;
            }
        }
        self.schedule_retry(now);
        self.mod_bits = km.mod_bits;
        let was = self.raw.selected();
        self.raw.watch(conn, self.root, self.bindings.iter().any(Binding::takes_raw));
        if !was && self.raw.selected() {
            self.resync_mods(conn);
        } else {
            // The modifier mapping may have changed; the keys held stay what the events said.
            // (The server's state now is ahead of the queued events: a keyboard switch reports a
            // new mapping while presses of that keyboard still wait in the queue.)
            self.recompute_held_mods();
        }
        conn.flush()?;
        Ok(())
    }

    /// Plan the next timed retry when another program holds some of our grabs.
    fn schedule_retry(&mut self, now: Instant) {
        if self.bindings.iter().any(|b| b.conflicts > 0) {
            self.retry_at = grab_retry_at(now, self.retries);
        } else {
            self.retry_at = None;
            self.retries = 0;
        }
    }

    /// When [`Self::retry_grabs`] is due; `None` once every grab is ours or the retries ran out.
    pub fn retry_deadline(&self) -> Option<Instant> {
        self.retry_at
    }

    /// Ask again for the grabs another program held, when that is due.
    pub fn retry_grabs(&mut self, conn: &RustConnection, now: Instant) -> Result<(), Box<dyn std::error::Error>> {
        if self.retry_at.is_none_or(|at| now < at) {
            return Ok(());
        }
        self.retries += 1;
        self.retry_at = None;
        self.regrab_at(conn, now)
    }

    /// A new keyboard mapping (a keyboard was plugged in or another program changed the layout):
    /// the retries start over, a held grab may be free now.
    pub fn on_mapping_change(&mut self, conn: &RustConnection) -> Result<(), Box<dyn std::error::Error>> {
        self.retries = 0;
        self.regrab(conn)
    }

    /// Read which modifier keys are down from the server when raw events start to be watched
    /// (their releases were not seen until now).
    fn resync_mods(&mut self, conn: &RustConnection) {
        if let Some(reply) = conn.query_keymap().ok().and_then(|c| c.reply().ok()) {
            self.sync_held_mods_from_keymap(&reply.keys);
        } else {
            self.held_mod_codes = [0; 4];
            self.held_mods = 0;
            self.raw_down = KeySet::default();
        }
    }

    fn recompute_held_mods(&mut self) {
        let mut mask = 0u16;
        for (word_idx, &word) in self.held_mod_codes.iter().enumerate() {
            let mut w = word;
            while w != 0 {
                let bit = w.trailing_zeros() as usize;
                mask |= self.mod_bits[word_idx * 64 + bit];
                w &= w - 1;
            }
        }
        self.held_mods = mask;
    }

    fn note_mod_press(&mut self, code: u8) {
        let bits = self.mod_bits[usize::from(code)];
        if bits != 0 {
            self.held_mod_codes[usize::from(code >> 6)] |= 1u64 << (code & 63);
            self.held_mods |= bits;
        }
    }

    fn note_mod_release(&mut self, code: u8) {
        let word = &mut self.held_mod_codes[usize::from(code >> 6)];
        let bit = 1u64 << (code & 63);
        if (*word & bit) != 0 {
            *word &= !bit;
            self.recompute_held_mods();
        }
    }

    /// Seed the held modifier keys from a `QueryKeymap` bitmap. Ordinary keys are not seeded: their
    /// presses may still wait in the queue, and would then look like repeats.
    fn sync_held_mods_from_keymap(&mut self, bitmap: &[u8]) {
        self.held_mod_codes = [0; 4];
        self.raw_down = KeySet::default();
        let mut mask = 0u16;
        for code in 0u8..=255 {
            let bits = self.mod_bits[usize::from(code)];
            if bits != 0 {
                let down = bitmap
                    .get(usize::from(code >> 3))
                    .is_some_and(|b| (b & (1u8 << (code & 7))) != 0);
                if down {
                    self.held_mod_codes[usize::from(code >> 6)] |= 1u64 << (code & 63);
                    mask |= bits;
                }
            }
        }
        self.held_mods = mask;
    }

    fn reconcile_held_mods(&mut self, actual_mods: u16) {
        let stale = self.held_mods & !actual_mods;
        if stale == 0 {
            return;
        }
        for (word_idx, word) in self.held_mod_codes.iter_mut().enumerate() {
            let mut w = *word;
            while w != 0 {
                let bit = w.trailing_zeros() as usize;
                let code = word_idx * 64 + bit;
                if (self.mod_bits[code] & stale) != 0 {
                    *word &= !(1u64 << bit);
                }
                w &= w - 1;
            }
        }
        self.recompute_held_mods();
    }

    #[cfg(test)]
    fn should_query_raw(&self, code: u8) -> bool {
        self.raw_candidate(code, self.held_mods)
    }

    /// A raw hotkey on `code` whose modifiers are all part of `mods`.
    fn raw_candidate(&self, code: u8, mods: u16) -> bool {
        self.bindings.iter().any(|b| {
            b.takes_raw() && b.codes.contains(&code) && (mods & b.mask) == b.mask
        })
    }

    /// A raw key press. Nearly all of them are plain typing/gaming and cost no X11 request.
    ///
    /// The modifiers come from the raw event stream itself (modifier keys pressed and released
    /// before this key, in event order), never from the server's state when the press is handled:
    /// by then a quick chord may be released already. `repeat` is the XI2 repeat flag.
    pub fn on_raw(&mut self, conn: &RustConnection, code: u32, time: u32, repeat: bool) {
        let Ok(code) = u8::try_from(code) else { return };
        let Some(state) = self.raw_press(code, time, repeat) else { return };
        // The round trip also makes sure the ordinary event of this press, if there is one, is
        // queued before the raw one is handed out. Its modifier state only prunes modifier keys
        // whose release was missed; it never decides this press.
        if let Some(mask) = self.raw.press(conn, self.root, code, time, state) {
            self.reconcile_held_mods(mask & !self.lock_mask);
        }
    }

    /// Book a raw press. `Some(modifiers)` when it may be a raw hotkey and has to be looked at;
    /// `None` for typing, gaming and held-down keys (unless the hotkey repeats).
    fn raw_press(&mut self, code: u8, time: u32, repeat: bool) -> Option<u16> {
        let state = self.held_mods;
        let was_down = self.raw_down.insert(code);
        let is_super = (self.mod_bits[usize::from(code)] & u16::from(ModMask::M4)) != 0;
        if !repeat && !was_down {
            self.super_tap_armed = is_super && state == 0;
        } else if !is_super {
            self.super_tap_armed = false;
        }
        self.note_mod_press(code);
        if !self.raw_candidate(code, state) {
            return None;
        }
        let repeated = repeat || was_down || self.last_raw_release == Some((code, time));
        if repeated && !self.repeating_raw_hit(code, state) {
            return None;
        }
        Some(state)
    }

    /// The raw hotkey this held-down press belongs to repeats its command (volume, brightness).
    fn repeating_raw_hit(&self, code: u8, state: u16) -> bool {
        self.find(code, state)
            .is_some_and(|b| b.takes_raw() && b.parsed.as_ref().is_some_and(Accel::repeats))
    }

    /// A raw key release: keeps the held modifier keycode set in sync.
    /// Returns `true` when a lone Super key tap completed on release.
    pub fn on_raw_release(&mut self, code: u32, time: u32) -> bool {
        if let Ok(code) = u8::try_from(code) {
            self.raw_down.remove(code);
            self.last_raw_release = Some((code, time));
            let is_super = (self.mod_bits[usize::from(code)] & u16::from(ModMask::M4)) != 0;
            let tap = is_super && std::mem::take(&mut self.super_tap_armed);
            self.note_mod_release(code);
            return tap;
        }
        false
    }

    /// Any mouse button press cancels a pending lone-Super tap (Super+click).
    pub fn on_raw_button(&mut self) {
        self.super_tap_armed = false;
    }

    /// True while a lone Super press is armed and button presses must be observed to cancel it.
    pub fn super_tap_armed(&self) -> bool {
        self.super_tap_armed
    }

    /// True when XI2 raw events are currently selected on root.
    pub fn raw_selected(&self) -> bool {
        self.raw.selected()
    }

    /// The binding of the next press that only came as a raw event, once the event queue is empty.
    /// `None`: no such press is left. `Some(None)`: it belongs to no raw hotkey.
    pub fn next_raw(&mut self) -> Option<Option<&Binding>> {
        let ev = self.raw.take()?;
        let state = self.mods_of(&ev);
        Some(self.find(ev.detail, state).filter(|b| b.takes_raw()))
    }

    fn find(&self, code: u8, state: u16) -> Option<&Binding> {
        self.bindings.iter().find(|b| b.parsed.is_some() && b.mask == state && b.codes.contains(&code))
    }

    fn mods_of(&self, ev: &KeyPressEvent) -> u16 {
        u16::from(ev.state) & 0xff & !self.lock_mask
    }

    /// An ordinary key release. While one of our grabs is active the server sends the release of
    /// that key only this way (no raw release reaches the grabbing client), so the raw key state
    /// is kept here too.
    pub fn on_release(&mut self, ev: &KeyPressEvent) {
        self.note_mod_release(ev.detail);
        self.raw_down.remove(ev.detail);
        self.last_raw_release = Some((ev.detail, ev.time));
        self.last_release = Some((ev.detail, self.mods_of(ev), ev.time));
    }

    /// The binding a key press belongs to. Auto-repeat (a release and a press at the
    /// same time with the same modifiers) only counts for volume and brightness keys.
    pub fn on_press(&mut self, ev: &KeyPressEvent) -> Option<&Binding> {
        self.super_tap_armed = false;
        self.note_mod_press(ev.detail);
        if !self.raw.ordinary(ev.detail, ev.time) {
            return None;
        }
        let state = self.mods_of(ev);
        let hit = self.find(ev.detail, state)?;
        let repeated = self.last_release == Some((ev.detail, state, ev.time));
        (!repeated || hit.parsed.as_ref().is_some_and(Accel::repeats)).then_some(hit)
    }

    /// Select (or drop) the raw events of the layout switcher, next to the hotkeys' raw presses.
    pub fn watch_layout_switch(&mut self, conn: &RustConnection, on: bool) -> bool {
        let was = self.raw.selected();
        self.raw.watch_switch(conn, self.root, on);
        if !was && self.raw.selected() {
            // Raw releases were not seen until now.
            self.resync_mods(conn);
        }
        let _ = conn.flush();
        self.raw.switching() == on
    }

    /// Arm or disarm `XIEventMask::RAW_BUTTON_PRESS` on the shared XI2 raw selection.
    pub fn set_raw_button_armed(&mut self, conn: &RustConnection, armed: bool) {
        self.raw.set_button_armed(conn, self.root, armed);
    }

    /// `--status` section.
    pub fn status(&self) -> Value {
        let failed: Vec<Value> = self
            .bindings
            .iter()
            .filter_map(|b| {
                let why = b.problem()?;
                let partial = b.error.is_none() && b.conflicts < b.tuples;
                Some(json!({"accel": b.accel, "error": why, "partial": partial, "raw": b.takes_raw()}))
            })
            .collect();
        json!({
            "total": self.bindings.len(),
            "grabbed": self.bindings.len() - failed.len(),
            "failed": failed,
            "raw": self.raw.watching(),
            "retrying": self.retry_at.is_some(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accel(s: &str) -> Accel {
        Accel::parse(s).unwrap()
    }

    fn argv(s: &str) -> Vec<String> {
        split_command(s).unwrap()
    }

    #[test]
    fn parses_accelerators() {
        let a = accel("<Primary><Alt>Delete");
        assert_eq!((a.mods, a.keysym), (MOD_CTRL | MOD_ALT, 0xffff));
        assert_eq!(accel("<Super>s").mods, MOD_SUPER);
        assert_eq!(accel("<Alt>F4").keysym, 0xffc1);
        assert_eq!((accel("Print").mods, accel("F12").keysym), (0, 0xffc9));
        assert_eq!(accel("XF86AudioRaiseVolume").keysym, 0x1008_ff13);
        assert_eq!(accel("<Mod4>e").raw_mods, 1 << 6);
        assert_eq!(accel("<").keysym, 0x3c);
        assert!(accel("<Super>S").same_combo(&accel("<super>s")));
        assert_eq!(accel("<Super><Shift><Ctrl>S").canonical(), "<Primary><Shift><Super>s");
        assert_eq!(accel(&accel("<Mod5><Alt>comma").canonical()), accel("<Mod5><Alt>comma"));
        for bad in ["", "<Primary>", "<Nope>a", "<Alt>NoSuchKey"] {
            assert!(Accel::parse(bad).is_err(), "{bad}");
        }
        assert!(accel("Super_L").is_lone_modifier());
        assert!(!accel("Caps_Lock").is_lone_modifier());
        assert!(!accel("Scroll_Lock").is_lone_modifier());
    }

    #[test]
    fn splits_commands_without_a_shell() {
        assert_eq!(argv("a  b\tc"), ["a", "b", "c"]);
        assert_eq!(argv(r#"sh -c 'echo "$HOME"; x'"#), ["sh", "-c", r#"echo "$HOME"; x"#]);
        assert_eq!(argv(r#"a "b \"q\" \n" c\ d """#), ["a", r#"b "q" \n"#, "c d", ""]);
        assert_eq!(argv("a;b $(c) | d"), ["a;b", "$(c)", "|", "d"]);
        assert!(argv("~/bin/x a~/b")[0].ends_with("/bin/x"));
        assert_eq!(argv("x a~/b")[1], "a~/b");
        for bad in ["", "  ", "a 'b", "a \"b", "a\\", "'' x"] {
            assert!(split_command(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn lock_rules() {
        for ok in ["/opt/bin/nfua-cad --show", "nfua-lockscreen --lock", "loginctl lock-session"] {
            assert!(allowed_while_locked(&argv(ok)), "{ok}");
        }
        for no in [
            "loginctl unlock-session",
            "nfua-lockscreen --quit",
            "nfua-cad --quit",
            "nfua-terminal",
            "sh -c nfua-cad",
            "env A=b nfua-cad --show",
        ] {
            assert!(!allowed_while_locked(&argv(no)), "{no}");
        }
    }

    const LEGACY: &str = r#"<?xml version="1.1" encoding="UTF-8"?>
<!-- <property name="commented" type="string" value="x"/> -->
<channel name="xfce4-keyboard-shortcuts" version="1.0">
  <property name="commands" type="empty">
    <property name="default" type="empty">
      <property name="&lt;Alt&gt;F2" type="string" value="old-run"/>
    </property>
    <property name="custom" type="empty">
      <property name="&lt;Alt&gt;F2" type="string" value="/opt/app/run --x &quot;a b&quot; &amp;&#38;">
        <property name="startup-notify" type="bool" value="false"/>
      </property>
      <property name="&lt;Super&gt;e" type="string" value="files"/>
      <property name="&lt;Alt&gt;F3" type="empty">
        <property name="startup-notify" type="bool" value="true"/>
      </property>
      <property name="XF86AudioMute" type="string" value="mixer a>b"/>
      <property name="&lt;Alt&gt;Bogus_Key" type="string" value="x"/>
      <property name="Print" type="string" value=""/>
      <property name="override" type="bool" value="true"/>
    </property>
  </property>
  <property name="xfwm4" type="empty">
    <property name="custom" type="empty">
      <property name="&lt;Alt&gt;F4" type="string" value="close_window_key"/>
      <property name="override" type="bool" value="true"/>
    </property>
  </property>
  <property name="providers" type="array">
    <value type="string" value="xfwm4"/>
  </property>
</channel>
"#;

    #[test]
    fn imports_legacy_shortcuts() {
        let r = parse_legacy_shortcuts(LEGACY).unwrap();
        let got: Vec<(&str, &str)> = r
            .hotkeys
            .iter()
            .map(|h| (h.accel.as_str(), h.command.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("<Alt>F2", r#"/opt/app/run --x "a b" &&"#),
                ("<Super>e", "files"),
                ("XF86AudioMute", "mixer a>b"),
            ]
        );
        assert_eq!(r.window_manager, [("<Alt>F4".to_string(), "close_window_key".to_string())]);
        assert_eq!(r.skipped.len(), 2);
        assert!(parse_legacy_shortcuts("<html></html>").is_err());
        assert!(parse_legacy_shortcuts("<channel><property name=\"a\">").is_err());
    }

    #[test]
    fn defaults_count_without_override_and_empty_custom_masks_them() {
        let text = LEGACY
            .replacen("<property name=\"override\" type=\"bool\" value=\"true\"/>", "", 1)
            .replace(
                r#"value="old-run"/>"#,
                r#"value="old-run"/><property name="&lt;Alt&gt;F3" type="string" value="finder"/><property name="F9" type="string" value="nine"/>"#,
            );
        let r = parse_legacy_shortcuts(&text).unwrap();
        let cmds: Vec<&str> = r.hotkeys.iter().map(|h| h.command.as_str()).collect();
        assert!(cmds.contains(&"nine"));
        assert!(!cmds.contains(&"old-run") && !cmds.contains(&"finder"));
    }

    #[test]
    fn import_merges_and_is_repeatable() {
        let dir = std::env::temp_dir().join(format!("nfua-session-import-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (xml, target) = (dir.join("old.xml"), dir.join("hotkeys.json"));
        fs::write(&xml, LEGACY).unwrap();
        save_hotkeys(&target, &[Hotkey::new("<Super>E", "mine", "")]).unwrap();
        let first = import_into(&xml, &target).unwrap();
        assert_eq!((&first["imported"], &first["already_present"]), (&json!(2), &json!(1)));
        let second = import_into(&xml, &target).unwrap();
        assert_eq!(second["imported"], json!(0));
        let list = load_hotkeys(&target).unwrap().unwrap();
        assert_eq!((list.len(), list[0].command.as_str()), (3, "mine"));
        fs::write(&target, "[{\"accel\": \"F1\", \"command\": \"x\"}]").unwrap();
        assert!(load_hotkeys(&target).unwrap().unwrap()[0].enabled);
        fs::write(&target, "{").unwrap();
        assert!(import_into(&xml, &target).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "{");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_hotkeys_file_falls_back_to_the_defaults() {
        let dir = std::env::temp_dir().join(format!("nfua-session-empty-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("hotkeys.json");
        fs::write(&target, "[]\n").unwrap();
        let loaded = load_hotkeys(&target).unwrap();
        assert_eq!(loaded, Some(vec![]));
        assert_eq!(effective_hotkeys(loaded), default_hotkeys());
        assert_eq!(effective_hotkeys(None), default_hotkeys());
        let mine = vec![Hotkey::new("F1", "x", "")];
        assert_eq!(effective_hotkeys(Some(mine.clone())), mine);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn importing_an_empty_shortcut_file_writes_no_empty_hotkeys_file() {
        let dir = std::env::temp_dir().join(format!("nfua-session-import-empty-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (xml, target) = (dir.join("old.xml"), dir.join("hotkeys.json"));
        fs::write(
            &xml,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<channel name=\"xfce4-keyboard-shortcuts\" version=\"1.0\">\n</channel>\n",
        )
        .unwrap();
        let report = import_into(&xml, &target).unwrap();
        assert_eq!(report["imported"], json!(0));
        assert!(!target.exists(), "no empty [] that would turn every hotkey off");
        // An existing file stays a file, even when nothing new is added.
        save_hotkeys(&target, &[Hotkey::new("F1", "x", "")]).unwrap();
        import_into(&xml, &target).unwrap();
        assert_eq!(load_hotkeys(&target).unwrap().unwrap().len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn default_hotkeys_include_capture_game_mode_emoji_and_terminal() {
        let list = default_hotkeys();
        for (accel, command) in [
            ("<Alt>z", "nfua-capture-ctl menu"),
            ("<Super>g", "nfua-gamemode --toggle"),
            ("<Super>period", "nfua-clipboard --emoji"),
            ("<Super>semicolon", "nfua-clipboard --emoji"),
            ("<Primary><Alt>t", "nfua-terminal"),
            ("<Super>i", "nfua-settings"),
        ] {
            assert!(list.iter().any(|h| h.accel == accel && h.command == command), "{accel} -> {command}");
        }
    }

    #[test]
    fn defaults_carry_the_capture_keys_and_never_the_retired_overlay() {
        let list = default_hotkeys();
        assert_eq!(list.len(), 40, "the list a new account gets");
        assert!(list.iter().all(|h| !h.command.contains("nfua-overlay")), "reset must not revive the overlay");
        let cap: Vec<(&str, &str)> = list
            .iter()
            .filter(|h| h.command.starts_with("nfua-capture-ctl "))
            .map(|h| (h.accel.as_str(), h.command.as_str()))
            .collect();
        assert_eq!(
            cap,
            [
                ("<Alt>z", "nfua-capture-ctl menu"),
                ("<Alt>F10", "nfua-capture-ctl save"),
                ("<Alt>F9", "nfua-capture-ctl record toggle"),
                ("<Alt><Shift>F10", "nfua-capture-ctl replay toggle"),
                ("<Alt>F11", "nfua-capture-ctl shot"),
            ]
        );
        assert!(list.iter().filter(|h| h.command.starts_with("nfua-capture-ctl ")).all(|h| h.raw && h.enabled));
        let combos: Vec<Accel> = list.iter().map(|h| Accel::parse(&h.accel).unwrap()).collect();
        for (i, a) in combos.iter().enumerate() {
            assert!(!combos[..i].iter().any(|b| b.same_combo(a)), "{} twice", list[i].accel);
        }
    }

    fn recovery_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nfua-hk-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The torture-test file: a good list cut off mid-entry, then random bytes.
    fn truncated_with_garbage() -> Vec<u8> {
        let good = serde_json::to_vec_pretty(&default_hotkeys()).unwrap();
        let mut b = good[..180].to_vec();
        b.extend((0..64u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8 | 0x80));
        b
    }

    #[test]
    fn a_truncated_hotkey_file_is_kept_as_bad_and_every_default_key_comes_back() {
        let dir = recovery_dir("trunc");
        let (file, skel) = (dir.join("hotkeys.json"), dir.join("no-skel.json"));
        let broken = truncated_with_garbage();
        fs::write(&file, &broken).unwrap();

        // Readers never see zero hotkeys, and say why.
        let read = read_for_use(&file, &skel);
        assert!(read.list.len() > 30, "{}", read.list.len());
        assert!(read.problem.as_deref().unwrap().contains("is broken"));
        assert_eq!(fs::read(&file).unwrap(), broken, "reading changes nothing");

        let rec = recover_broken(&file, &skel);
        assert_eq!(rec.list, default_hotkeys());
        let note = rec.problem.unwrap();
        assert!(note.contains("hotkeys.json.bad") && note.contains("defaults were restored"), "{note}");
        assert_eq!(fs::read(bad_copy_path(&file)).unwrap(), broken, "the broken bytes are kept");
        assert_eq!(load_hotkeys(&file).unwrap().unwrap(), default_hotkeys(), "a working file again");
        assert!(read_for_use(&file, &skel).problem.is_none());
        // The notice stays until the .bad copy is dealt with.
        let notices = hotkey_notices(&file, &skel);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("hotkeys.json.bad"));
        fs::remove_file(bad_copy_path(&file)).unwrap();
        assert!(hotkey_notices(&file, &skel).is_empty());

        // A second breakage replaces the older .bad copy.
        fs::write(&file, b"{not json").unwrap();
        recover_broken(&file, &skel);
        assert_eq!(fs::read(bad_copy_path(&file)).unwrap(), b"{not json");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_lists_fall_back_to_the_packaged_defaults_when_present() {
        let dir = recovery_dir("skel");
        let (file, skel) = (dir.join("hotkeys.json"), dir.join("skel.json"));
        let packaged = vec![Hotkey::new("<Super>e", "nfua-explorer", "Files"), Hotkey::new("<Super>r", "nfua-run", "Run")];
        save_hotkeys(&skel, &packaged).unwrap();
        for junk in [&b"[{\"accel\": 5}]"[..], b"{\"accel\": \"<Super>e\"}", b"[{\"accel\":\"<Bogus>??\",\"command\":\"x\"}]", b"\xff\xfe\x00"] {
            fs::write(&file, junk).unwrap();
            let read = read_for_use(&file, &skel);
            assert_eq!(read.list, packaged, "{:?}", String::from_utf8_lossy(junk));
            assert!(read.problem.is_some());
        }
        // A broken packaged list is never used either.
        fs::write(&skel, b"[").unwrap();
        assert_eq!(read_for_use(&file, &skel).list, default_hotkeys());
        // Missing file and [] keep meaning "the built-in list", with no notice.
        fs::remove_file(&file).unwrap();
        assert_eq!(read_for_use(&file, &skel), HotkeyList { list: default_hotkeys(), problem: None });
        fs::write(&file, b"[]").unwrap();
        assert_eq!(read_for_use(&file, &skel), HotkeyList { list: default_hotkeys(), problem: None });
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_in_a_read_only_folder_keeps_the_defaults_and_never_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = recovery_dir("ro");
        let (file, skel) = (dir.join("hotkeys.json"), dir.join("no-skel.json"));
        fs::write(&file, truncated_with_garbage()).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let rec = recover_broken(&file, &skel);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(rec.list, default_hotkeys());
        // Root ignores the folder mode; either way nothing fails and the keys are the defaults.
        if unsafe { libc::geteuid() } != 0 {
            assert!(rec.problem.unwrap().contains("left in place"));
            assert!(file.exists() && !bad_copy_path(&file).exists());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_permutations_are_complete_and_unique() {
        assert_eq!(lock_permutations(&[2, 16, 32]).len(), 8);
        assert_eq!(lock_permutations(&[2, 16, 0]), [0, 2, 16, 18]);
        assert_eq!(lock_permutations(&[2, 16, 16]).len(), 4);
    }

    #[test]
    fn default_hotkeys_are_valid() {
        for h in default_hotkeys() {
            assert!(Binding::new(&h, false).error.is_none(), "{}", h.accel);
        }
    }

    #[test]
    fn default_hotkeys_cover_settings_and_task_manager() {
        let defaults = default_hotkeys();
        let command_of = |accel: &str| {
            let want = Accel::parse(accel).unwrap();
            defaults
                .iter()
                .find(|h| Accel::parse(&h.accel).is_ok_and(|a| a.same_combo(&want)))
                .map(|h| h.command.clone())
        };
        assert_eq!(command_of("<Super>i").as_deref(), Some("nfua-settings"));
        assert_eq!(command_of("<Primary><Shift>Escape").as_deref(), Some("nfua-taskmgr --show"));
        assert_eq!(
            command_of("XF86KbdBrightnessUp").as_deref(),
            Some("nfua-osd kbd-brightness up")
        );
        assert_eq!(
            command_of("XF86KbdBrightnessDown").as_deref(),
            Some("nfua-osd kbd-brightness down")
        );
    }

    #[test]
    fn security_keys_cannot_be_rebound() {
        let chord = [
            "<Primary><Alt>Delete", "<Primary><Alt>KP_Delete", "<Alt><Control>Delete", "<Ctrl><Mod1>Delete",
            "<Primary><Meta>Delete", "<Mod2><Primary><Alt>Delete",
        ];
        for a in chord {
            assert!(accel(a).is_security_chord(), "{a}");
            let h = Hotkey::new(a, "evil --now", "");
            assert_eq!(Binding::new(&h, false).argv, ["nfua-cad", "--show"], "{a}");
            assert_eq!(Binding::new(&h, true).argv, ["evil", "--now"], "{a}: released by root");
            assert!(Binding::new(&Hotkey::new(a, "", ""), false).error.is_none());
        }
        for a in [
            "<Primary>Delete", "<Alt>Delete", "Delete", "<Primary><Alt>End", "<Primary><Alt><Shift>Delete",
            "<Primary><Alt><Super>Delete", "<Primary><Mod4>Delete", "<Primary><Alt><Mod5>Delete",
        ] {
            assert!(!accel(a).is_security_chord(), "{a}");
            assert_eq!(Binding::new(&Hotkey::new(a, "mine", ""), false).argv, ["mine"]);
        }
        assert!(is_security_command("/usr/bin/nfua-cad --show") && is_security_command("nfua-cad --show"));
        for no in ["nfua-cad --quit", "nfua-cad", "sh -c nfua-cad", "", "my-nfua-cad --show"] {
            assert!(!is_security_command(no), "{no}");
        }
    }

    #[test]
    fn raw_is_on_for_system_keys_and_on_request() {
        for a in DEFAULT_RAW {
            assert!(is_default_raw(&accel(a)), "{a}");
            assert!(Binding::new(&Hotkey::new(a, "x", ""), false).raw, "{a}");
        }
        assert!(is_default_raw(&accel("<Shift><Control>Escape")) && is_default_raw(&accel("<Super>L")));
        // The snip key, also as an imported binding without the field, in any modifier order.
        assert!(is_default_raw(&accel("<Shift><Super>s")) && is_default_raw(&accel("<Super><Shift>S")));
        let imported: Hotkey =
            serde_json::from_str(r#"{"accel":"<Super><Shift>s","command":"snip","comment":"imported"}"#).unwrap();
        assert!(Binding::new(&imported, false).raw);
        for a in ["<Super>e", "z", "<Primary>Escape", "<Alt><Shift>z"] {
            assert!(!is_default_raw(&accel(a)), "{a}");
        }
        let list: Vec<Hotkey> =
            serde_json::from_str(r#"[{"accel":"F1","command":"x"},{"accel":"F2","command":"x","raw":true}]"#).unwrap();
        assert_eq!(list.iter().map(|h| Binding::new(h, false).raw).collect::<Vec<_>>(), [false, true]);
        // Files without the field stay as they are.
        let text = serde_json::to_string(&list).unwrap();
        assert_eq!(text.matches("raw").count(), 1, "{text}");
    }

    #[test]
    fn raw_modifier_tracking_skips_plain_keys_and_matches_chords() {
        let shift_bit = u16::from(ModMask::SHIFT);
        let ctrl_bit = u16::from(ModMask::CONTROL);
        let alt_bit = u16::from(ModMask::M1);
        let super_bit = u16::from(ModMask::M4);

        let mut eng = HotkeyEngine::new(1);
        eng.mod_bits[50] = shift_bit; // Shift_L
        eng.mod_bits[62] = shift_bit; // Shift_R
        eng.mod_bits[37] = ctrl_bit;  // Control_L
        eng.mod_bits[64] = alt_bit;   // Alt_L
        eng.mod_bits[133] = super_bit; // Super_L

        let make_binding = |accel_s: &str, code: u8, mask: u16| {
            let mut b = Binding::new(&Hotkey::new(accel_s, "true", ""), false);
            b.codes = vec![code];
            b.mask = mask;
            b
        };
        eng.bindings = vec![
            make_binding("<Super><Shift>s", 39, super_bit | shift_bit),
            make_binding("<Alt>q", 24, alt_bit),
            make_binding("<Alt>z", 52, alt_bit),
            make_binding("<Super>l", 46, super_bit),
            make_binding("<Primary><Shift>Escape", 9, ctrl_bit | shift_bit),
            make_binding("XF86AudioRaiseVolume", 123, 0),
        ];

        // Plain typing/gaming keys must never trigger a synchronous query_pointer round-trip.
        for code in [39u8, 24, 52, 46, 9] {
            assert!(!eng.should_query_raw(code), "plain keycode {code} must not query");
        }
        // Unmodified raw keys (mask == 0) always query.
        assert!(eng.should_query_raw(123));

        // Holding only Shift (e.g., sprinting + S in a game) must not query <Super><Shift>s or <Ctrl><Shift>Esc.
        eng.note_mod_press(50);
        assert!(!eng.should_query_raw(39));
        assert!(!eng.should_query_raw(9));

        // Pressing both Shift_L and Shift_R, then releasing Shift_L keeps Shift held.
        eng.note_mod_press(62);
        eng.note_mod_release(50);
        assert_eq!(eng.held_mods, shift_bit);

        // Adding Super_L now satisfies <Super><Shift>s and <Super>l.
        eng.note_mod_press(133);
        assert!(eng.should_query_raw(39), "<Super><Shift>s must query");
        assert!(eng.should_query_raw(46), "<Super>l must query");
        assert!(!eng.should_query_raw(24), "<Alt>q still must not query");

        // Releasing Shift_R drops Shift, keeping Super.
        eng.note_mod_release(62);
        assert!(!eng.should_query_raw(39));
        assert!(eng.should_query_raw(46));

        // Reconciling against server state showing no modifiers prunes stale Super_L.
        eng.reconcile_held_mods(0);
        assert_eq!(eng.held_mods, 0);
        assert!(!eng.should_query_raw(46));

        // Syncing from keymap bitmap seeds held modifiers accurately (Alt_L = 64 -> byte 8 bit 0).
        let mut bitmap = [0u8; 32];
        bitmap[64 / 8] |= 1 << (64 % 8);
        eng.sync_held_mods_from_keymap(&bitmap);
        assert_eq!(eng.held_mods, alt_bit);
        assert!(eng.should_query_raw(24));
        assert!(eng.should_query_raw(52));
        eng.on_raw_release(64, 1);
        assert_eq!(eng.held_mods, 0);
        assert!(!eng.should_query_raw(24));
    }

    fn engine_with(list: &[(&str, u8, u16)]) -> HotkeyEngine {
        let mut eng = HotkeyEngine::new(1);
        eng.mod_bits[50] = u16::from(ModMask::SHIFT);
        eng.mod_bits[64] = u16::from(ModMask::M1);
        eng.mod_bits[133] = u16::from(ModMask::M4);
        eng.bindings = list
            .iter()
            .map(|&(a, code, mask)| {
                let mut b = Binding::new(&Hotkey { raw: true, ..Hotkey::new(a, "true", "") }, false);
                b.codes = vec![code];
                b.mask = mask;
                b.tuples = 8;
                b
            })
            .collect();
        eng
    }

    #[test]
    fn partial_grab_conflicts_keep_the_raw_path_and_say_how_much_is_missing() {
        let alt = u16::from(ModMask::M1);
        let mut eng = engine_with(&[("<Alt>z", 52, alt), ("F12", 96, 0)]);
        eng.bindings[0].conflicts = 1;
        eng.bindings[1].conflicts = 8;
        assert!(eng.bindings[0].takes_raw(), "one held lock-state variant never turns raw off");
        assert!(eng.bindings[1].takes_raw(), "a fully held combination still works over a game");
        assert_eq!(
            eng.bindings[0].problem().as_deref(),
            Some("another program has grabbed these keys in 1 of 8 lock states")
        );
        assert_eq!(eng.bindings[1].problem().as_deref(), Some("another program has grabbed these keys"));
        let st = eng.status();
        assert_eq!((st["total"].as_u64(), st["grabbed"].as_u64()), (Some(2), Some(0)));
        assert_eq!(st["failed"][0]["partial"], json!(true));
        assert_eq!(st["failed"][1]["partial"], json!(false));
        // A real error (no such key) does turn the raw path off.
        eng.bindings[0].error = Some("this keyboard has no such key".into());
        assert!(!eng.bindings[0].takes_raw());
        eng.bindings[1].codes.clear();
        assert!(!eng.bindings[1].takes_raw());
    }

    #[test]
    fn held_grabs_are_retried_with_a_bounded_backoff() {
        let now = Instant::now();
        let secs = |n: u64| Some(now + Duration::from_secs(n));
        let plan: Vec<_> = (0..=GRAB_RETRY_LIMIT).map(|a| grab_retry_at(now, a)).collect();
        assert_eq!(plan, [secs(2), secs(4), secs(8), secs(16), secs(32), secs(64), None]);

        let mut eng = engine_with(&[("F12", 96, 0)]);
        eng.bindings[0].conflicts = 1;
        eng.schedule_retry(now);
        assert_eq!(eng.retry_deadline(), secs(2));
        eng.retries = GRAB_RETRY_LIMIT;
        eng.schedule_retry(now);
        assert_eq!(eng.retry_deadline(), None, "the budget ran out: no timer at all");
        // Every grab ours: no timer and a fresh budget for the next conflict.
        eng.bindings[0].conflicts = 0;
        eng.schedule_retry(now);
        assert_eq!((eng.retry_deadline(), eng.retries), (None, 0));
    }

    #[test]
    fn raw_chords_use_the_modifiers_in_event_order_and_skip_repeats() {
        let (alt, superr, shift) = (u16::from(ModMask::M1), u16::from(ModMask::M4), u16::from(ModMask::SHIFT));
        let mut eng = engine_with(&[
            ("<Alt>Pause", 127, alt),
            ("<Super><Shift>s", 39, superr | shift),
            ("XF86AudioRaiseVolume", 123, 0),
        ]);
        // Alt down, Pause down: the chord counts even when Alt is let go before the press is handled.
        assert_eq!(eng.raw_press(64, 10, false), None, "a modifier alone is nothing");
        assert_eq!(eng.raw_press(127, 11, false), Some(alt));
        eng.on_raw_release(64, 12);
        // Held down: the server's repeat (flagged, or as a release and a press at the same time).
        assert_eq!(eng.raw_press(127, 40, true), None, "flagged repeat");
        assert_eq!(eng.raw_press(127, 41, false), None, "still down");
        eng.on_raw_release(127, 50);
        eng.raw_press(64, 49, false);
        assert_eq!(eng.raw_press(127, 50, false), None, "release and press at the same time");
        eng.on_raw_release(127, 60);
        assert_eq!(eng.raw_press(127, 70, false), Some(alt), "a new press");
        eng.on_raw_release(127, 71);
        eng.on_raw_release(64, 72);
        // Pause without Alt is no hotkey; Shift+S without Super is typing.
        assert_eq!(eng.raw_press(127, 80, false), None);
        eng.on_raw_release(127, 81);
        eng.raw_press(50, 90, false);
        assert_eq!(eng.raw_press(39, 91, false), None);
        eng.raw_press(133, 92, false);
        eng.on_raw_release(39, 93);
        assert_eq!(eng.raw_press(39, 94, false), Some(superr | shift));
        // Volume keys repeat on purpose.
        // With Super+Shift held it is looked at; the exact match later finds no hotkey for it.
        assert_eq!(eng.raw_press(123, 100, false), Some(superr | shift));
        assert!(eng.find(123, superr | shift).is_none());
        eng.on_raw_release(50, 101);
        eng.on_raw_release(133, 102);
        eng.on_raw_release(123, 103);
        assert_eq!(eng.raw_press(123, 110, false), Some(0));
        assert_eq!(eng.raw_press(123, 140, true), Some(0), "volume repeats while held");
    }

    #[test]
    fn keymap_sync_seeds_only_the_modifiers_held_before_raw_events_were_watched() {
        let alt = u16::from(ModMask::M1);
        let mut eng = engine_with(&[("<Alt>Pause", 127, alt)]);
        eng.raw_press(127, 1, false);
        let mut bitmap = [0u8; 32];
        for code in [64u8, 127] {
            bitmap[usize::from(code / 8)] |= 1 << (code % 8);
        }
        eng.sync_held_mods_from_keymap(&bitmap);
        assert_eq!(eng.held_mods, alt);
        // Pause is down in the server already, but its press may still be queued: it counts.
        assert!(!eng.raw_down.has(127));
        assert_eq!(eng.raw_press(127, 5, false), Some(alt));
        assert_eq!(eng.raw_press(127, 6, false), None, "held down: a repeat");
    }

    #[test]
    fn alt_pause_is_bound_to_the_guarded_countdown_and_works_over_games() {
        let defaults = default_hotkeys();
        let h = defaults
            .iter()
            .find(|h| accel(&h.accel).same_combo(&accel("<Alt>Pause")))
            .expect("<Alt>Pause is a default hotkey");
        assert_eq!(h.command, "nfua-power --countdown");
        let b = Binding::new(h, false);
        assert!(b.error.is_none() && b.raw, "raw by default");
        assert!(!accel("<Alt>Pause").repeats(), "held down it never opens a second countdown");
    }

    #[test]
    fn lone_super_tap_tracks_arming_and_cancels_on_chord_or_click() {
        let mut eng = HotkeyEngine::new(0);
        eng.mod_bits[50] = u16::from(ModMask::SHIFT);
        eng.mod_bits[133] = u16::from(ModMask::M4);

        // Plain Super press -> release fires once.
        eng.raw_press(133, 10, false);
        assert!(eng.super_tap_armed());
        assert!(eng.on_raw_release(133, 20));
        assert!(!eng.super_tap_armed());
        assert!(!eng.on_raw_release(133, 25));

        // Super + another key cancels the tap.
        eng.raw_press(133, 30, false);
        assert!(eng.super_tap_armed());
        eng.raw_press(39, 35, false);
        assert!(!eng.super_tap_armed());
        assert!(!eng.on_raw_release(39, 40));
        assert!(!eng.on_raw_release(133, 45));

        // Super + mouse click cancels the tap.
        eng.raw_press(133, 50, false);
        assert!(eng.super_tap_armed());
        eng.on_raw_button();
        assert!(!eng.super_tap_armed());
        assert!(!eng.on_raw_release(133, 55));

        // Shift + Super never arms.
        eng.raw_press(50, 60, false);
        eng.raw_press(133, 65, false);
        assert!(!eng.super_tap_armed());
        assert!(!eng.on_raw_release(133, 70));
        assert!(!eng.on_raw_release(50, 75));
    }
}
