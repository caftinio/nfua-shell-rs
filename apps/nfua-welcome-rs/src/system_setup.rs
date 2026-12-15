//! Step 1 "Display & Power": the Day-1 settings people tune on a fresh install.
//!
//! - Monitor refresh rate (`xrandr --query`) and display scale (`shell/scale.json`).
//! - Screen off / sleep / lock presets (`power/config.json`, `lockscreen/config.json`).
//! - Wheel scroll speed (`nfua-scroll --set lines=N`), cursor size and NumLock at sign-in
//!   (`session/config.json`, the keys `nfua-sessiond` and Settings use).
//! - Default sound output (`pactl`).
//!
//! Mouse acceleration is not offered here: NFUA OS keeps it flat by default.
//! Reading is free; every change goes through [`apply`], which is refused from an automation
//! session and fenced inside a test harness (see `safety`).

use crate::safety::{self, Refused};
use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

/// Display scale choices in percent.
pub const SCALES: &[u32] = &[100, 125, 150, 175, 200];
/// "Turn off screen" choices in minutes (0 = Never).
pub const SCREEN_OFF_TIMES: &[u32] = &[0, 5, 10, 15, 30, 60];
/// "Put PC to sleep" choices in minutes (0 = Never).
pub const SLEEP_TIMES: &[u32] = &[0, 15, 30, 60, 120];
/// Lock choices: (id, label).
#[cfg(test)]
pub const LOCK_MODES: &[(&str, &str)] = &[
    ("never", "Never"),
    ("sleep", "On sleep"),
    ("screen-off", "When screen turns off"),
];
/// Power presets: (id, label).
pub const POWER_PRESETS: &[(&str, &str)] = &[
    ("always-on", "Always On (Gaming PC)"),
    ("balanced", "Balanced (Laptop)"),
    ("custom", "Custom"),
];
/// Wheel lines per notch: (value, label).
pub const SCROLL_LINES: &[(u32, &str)] = &[(3, "3 lines (Classic)"), (5, "5 lines"), (8, "8 lines")];
/// Cursor sizes in logical pixels: (value, label).
pub const CURSOR_SIZES: &[(u32, &str)] = &[(24, "Small (24)"), (32, "Normal (32)"), (48, "Large (48)")];
/// Sound files tried by the Test button (first that exists wins).
pub const TEST_SOUNDS: &[&str] = &[
    "/usr/share/sounds/freedesktop/stereo/audio-test-signal.oga",
    "/usr/share/sounds/freedesktop/stereo/front-center.oga",
    "/usr/share/sounds/freedesktop/stereo/bell.oga",
    "/usr/share/sounds/freedesktop/stereo/complete.oga",
    "/usr/share/sounds/alsa/Front_Center.wav",
];

// ------------------------------------------------------------------------------------ xrandr

/// One mode line of `xrandr --query`: a resolution and its refresh rates.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct XrMode {
    pub width: u32,
    pub height: u32,
    pub rates: Vec<f64>,
    /// Rate marked `*` (in use), if on this line.
    pub current: Option<f64>,
}

/// One output (connector) of `xrandr --query`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct XrOutput {
    pub name: String,
    pub connected: bool,
    pub primary: bool,
    /// Shows a picture now (has a `WxH+X+Y` geometry).
    pub active: bool,
    pub modes: Vec<XrMode>,
}

/// The monitor Welcome offers to tune: where it is, what it runs, and what else it can run.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub output: String,
    pub width: u32,
    pub height: u32,
    pub rate: f64,
    /// Every rate of the active resolution, highest first.
    pub rates: Vec<f64>,
}

fn parse_resolution(tok: &str) -> Option<(u32, u32)> {
    let (w, h) = tok.split_once('x')?;
    // Interlaced modes are written `1920x1080i`.
    let h = h.trim_end_matches(|c: char| !c.is_ascii_digit());
    let w: u32 = w.parse().ok()?;
    let h: u32 = h.parse().ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

/// Parse `xrandr --query` (pure; locale-independent: xrandr does not translate its output).
pub fn parse_xrandr(text: &str) -> Vec<XrOutput> {
    let mut outs: Vec<XrOutput> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() || line.starts_with("Screen ") {
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            let toks: Vec<&str> = line.split_whitespace().collect();
            if toks.len() < 2 {
                continue;
            }
            let connected = toks[1] == "connected";
            let primary = toks.contains(&"primary");
            let active = toks.iter().skip(2).take(2).any(|t| {
                t.split_once('+')
                    .is_some_and(|(res, _)| parse_resolution(res).is_some())
            });
            outs.push(XrOutput {
                name: toks[0].to_string(),
                connected,
                primary,
                active,
                modes: Vec::new(),
            });
            continue;
        }
        let Some(out) = outs.last_mut() else { continue };
        let mut toks = line.split_whitespace();
        let Some((w, h)) = toks.next().and_then(parse_resolution) else {
            continue;
        };
        let mut mode = XrMode { width: w, height: h, ..Default::default() };
        for t in toks {
            let num: String = t.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
            let Ok(r) = num.parse::<f64>() else { continue };
            if !(r.is_finite() && r > 0.0) {
                continue;
            }
            if t.contains('*') {
                mode.current = Some(r);
            }
            if !mode.rates.iter().any(|x| (x - r).abs() < 0.005) {
                mode.rates.push(r);
            }
        }
        out.modes.push(mode);
    }
    outs
}

/// The monitor to tune: the primary active one, else the first active connected one.
pub fn pick_display(outs: &[XrOutput]) -> Option<DisplayInfo> {
    let out = outs
        .iter()
        .find(|o| o.connected && o.active && o.primary)
        .or_else(|| outs.iter().find(|o| o.connected && o.active))?;
    let cur = out.modes.iter().find(|m| m.current.is_some())?;
    let rate = cur.current?;
    let mut rates: Vec<f64> = Vec::new();
    for m in out.modes.iter().filter(|m| m.width == cur.width && m.height == cur.height) {
        for &r in &m.rates {
            if !rates.iter().any(|x| (x - r).abs() < 0.005) {
                rates.push(r);
            }
        }
    }
    rates.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
    Some(DisplayInfo {
        output: out.name.clone(),
        width: cur.width,
        height: cur.height,
        rate,
        rates,
    })
}

/// `60.00 -> "60 Hz"`, `59.94 -> "59.94 Hz"`.
pub fn rate_label(r: f64) -> String {
    if (r - r.round()).abs() < 0.02 {
        format!("{} Hz", r.round() as i64)
    } else {
        format!("{r:.2} Hz")
    }
}

/// `HDMI-1 · 2560×1440 @ 60 Hz`.
pub fn display_line(d: &DisplayInfo) -> String {
    format!("{} \u{b7} {}\u{d7}{} @ {}", d.output, d.width, d.height, rate_label(d.rate))
}

/// The highest rate when it beats the one in use (`Max 160 Hz available`).
pub fn max_rate_hint(d: &DisplayInfo) -> Option<(f64, String)> {
    let max = d.rates.first().copied()?;
    (max > d.rate + 0.5).then(|| (max, format!("Max {} available", rate_label(max))))
}

fn query_display() -> (Option<DisplayInfo>, Option<String>) {
    match safety::run(&["xrandr", "--query"], 5, true) {
        Ok(r) if r.code == 0 => match pick_display(&parse_xrandr(&r.stdout)) {
            Some(d) => (Some(d), None),
            None => (None, Some("No active monitor was found.".into())),
        },
        Ok(r) => (None, Some(r.stderr.trim().lines().last().unwrap_or("xrandr failed").to_string())),
        Err(e) => (None, Some(e.0)),
    }
}

// ------------------------------------------------------------------------------- scale

fn config_file(app: &str, name: &str) -> PathBuf {
    paths::xdg_base(XdgKind::Config).join(paths::ROOT).join(app).join(name)
}

pub fn scale_file() -> PathBuf {
    paths::shell_file("scale.json")
}

/// The scale step (percent) nearest to `scale` (e.g. `1.5 -> 150`).
pub fn snap_scale_percent(scale: f64) -> u32 {
    let pct = scale * 100.0;
    *SCALES
        .iter()
        .min_by(|a, b| {
            ((**a as f64) - pct)
                .abs()
                .partial_cmp(&((**b as f64) - pct).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(&100)
}

/// Scale in `scale.json` (`{"scale": 1.25}`), as percent.
pub fn read_scale_percent_from(path: &Path) -> Option<u32> {
    nfua_common_rs::monitor_scale::shell_scale_of(&config::read(path)).map(snap_scale_percent)
}

// ------------------------------------------------------------------------- power / lock

pub fn power_file() -> PathBuf {
    config_file("power", "config.json")
}

pub fn lockscreen_file() -> PathBuf {
    config_file("lockscreen", "config.json")
}

/// Plans whose per-plan overrides (`plan_timeouts.<plan>.<key>`) win over the top-level keys.
const POWER_PLANS: &[&str] = &["balanced", "power-saver", "performance", "max-performance"];
const POWER_TIMEOUT_KEYS: &[&str] = &["display_off", "sleep_after", "display_off_battery", "sleep_after_battery"];

/// Laptop = a battery in `<root>/class/power_supply/BAT*` (type Battery) or a portable chassis
/// in `<root>/class/dmi/id/chassis_type`. `root` is `/sys` outside tests.
pub fn is_laptop_in(sys_root: &Path) -> bool {
    if let Ok(rd) = fs::read_dir(sys_root.join("class/power_supply")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let kind = fs::read_to_string(e.path().join("type")).unwrap_or_default();
            let scope = fs::read_to_string(e.path().join("scope")).unwrap_or_default();
            // A wireless mouse or headset battery has `scope` Device: not this PC's own.
            let battery = kind.trim() == "Battery" || (kind.trim().is_empty() && name.starts_with("BAT"));
            if battery && scope.trim() != "Device" {
                return true;
            }
        }
    }
    // SMBIOS chassis: 8 portable, 9 laptop, 10 notebook, 11 hand held, 14 sub notebook,
    // 30 tablet, 31 convertible, 32 detachable.
    fs::read_to_string(sys_root.join("class/dmi/id/chassis_type"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .is_some_and(|t| matches!(t, 8 | 9 | 10 | 11 | 14 | 30 | 31 | 32))
}

/// What a power choice writes, in `nfua-power`'s and the lock screen's own key names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerValues {
    pub display_off: u32,
    pub display_off_battery: u32,
    pub sleep_after: u32,
    pub sleep_after_battery: u32,
    /// `power/config.json` `lock_on_idle`.
    pub lock_on_idle: bool,
    /// `power/config.json` `wakeup_password` (lock before the PC sleeps).
    pub wakeup_password: bool,
    /// `lockscreen/config.json` `idle_minutes` (0 = never lock on idle).
    pub lock_idle_minutes: u32,
}

/// The preset (or custom) choice of the Screen off, Sleep & Lock card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerChoice {
    /// `always-on`, `balanced` or `custom`.
    pub preset: String,
    /// Custom only: minutes, one of [`SCREEN_OFF_TIMES`].
    #[serde(default)]
    pub screen_off: u32,
    /// Custom only: minutes, one of [`SLEEP_TIMES`].
    #[serde(default)]
    pub sleep: u32,
    /// Custom only: `never`, `sleep` or `screen-off`.
    #[serde(default)]
    pub lock: String,
}

impl PowerChoice {
    pub fn preset(id: &str) -> Self {
        PowerChoice { preset: id.to_string(), screen_off: 0, sleep: 0, lock: String::new() }
    }
}

/// Preset picked for this PC before the user touches anything.
pub fn auto_preset(laptop: bool) -> &'static str {
    if laptop { "balanced" } else { "always-on" }
}

/// Validated values of a power choice.
pub fn power_values(c: &PowerChoice) -> Result<PowerValues, String> {
    match c.preset.as_str() {
        // Gaming PC: never blank, never sleep, no idle lock; a manual sleep still locks first.
        "always-on" => Ok(PowerValues {
            display_off: 0,
            display_off_battery: 0,
            sleep_after: 0,
            sleep_after_battery: 0,
            lock_on_idle: false,
            wakeup_password: true,
            lock_idle_minutes: 0,
        }),
        "balanced" => Ok(PowerValues {
            display_off: 10,
            display_off_battery: 5,
            sleep_after: 30,
            sleep_after_battery: 15,
            lock_on_idle: false,
            wakeup_password: true,
            lock_idle_minutes: 0,
        }),
        "custom" => {
            if !SCREEN_OFF_TIMES.contains(&c.screen_off) {
                return Err(format!("screen off must be one of {SCREEN_OFF_TIMES:?} minutes"));
            }
            if !SLEEP_TIMES.contains(&c.sleep) {
                return Err(format!("sleep must be one of {SLEEP_TIMES:?} minutes"));
            }
            let (lock_on_idle, wakeup_password, idle) = match c.lock.as_str() {
                "never" => (false, false, 0),
                "sleep" => (false, true, 0),
                "screen-off" => (true, true, c.screen_off),
                _ => return Err("lock must be one of: never, sleep, screen-off".into()),
            };
            Ok(PowerValues {
                display_off: c.screen_off,
                display_off_battery: c.screen_off,
                sleep_after: c.sleep,
                sleep_after_battery: c.sleep,
                lock_on_idle,
                wakeup_password,
                lock_idle_minutes: idle,
            })
        }
        other => Err(format!("unknown power preset {other:?} (always-on, balanced, custom)")),
    }
}

/// `0 -> "Never"`, `60 -> "1 hour"`, `120 -> "2 hours"`, `10 -> "10 min"`.
pub fn minutes_label(m: u32) -> String {
    match m {
        0 => "Never".into(),
        60 => "1 hour".into(),
        m if m % 60 == 0 => format!("{} hours", m / 60),
        m => format!("{m} min"),
    }
}

#[cfg(test)]
pub fn lock_label(id: &str) -> &'static str {
    LOCK_MODES.iter().find(|(k, _)| *k == id).map(|(_, l)| *l).unwrap_or("Never")
}

/// One-line summary of what a power choice does (`Screen off 10 min (5 on battery) · ...`).
pub fn power_summary(v: &PowerValues) -> String {
    let both = |ac: u32, bat: u32| {
        if ac == bat {
            minutes_label(ac)
        } else {
            format!("{} ({} on battery)", minutes_label(ac), minutes_label(bat))
        }
    };
    let lock = if v.lock_on_idle {
        "when the screen turns off"
    } else if v.wakeup_password {
        "on sleep"
    } else {
        "never"
    };
    format!(
        "Screen off: {} \u{b7} Sleep: {} \u{b7} Lock: {}",
        both(v.display_off, v.display_off_battery),
        both(v.sleep_after, v.sleep_after_battery),
        lock
    )
}

/// Keys written to `power/config.json`, plus the per-plan overrides removed so the new
/// top-level timeouts are the ones `nfua-power` uses on every plan.
pub fn power_config_changes(v: &PowerValues, existing: &Map<String, Value>) -> (Map<String, Value>, Vec<String>) {
    let mut set = Map::new();
    set.insert("display_off".into(), json!(v.display_off));
    set.insert("display_off_battery".into(), json!(v.display_off_battery));
    set.insert("sleep_after".into(), json!(v.sleep_after));
    set.insert("sleep_after_battery".into(), json!(v.sleep_after_battery));
    set.insert("lock_on_idle".into(), json!(v.lock_on_idle));
    set.insert("wakeup_password".into(), json!(v.wakeup_password));
    let mut remove = Vec::new();
    if let Some(per) = existing.get("plan_timeouts").and_then(Value::as_object) {
        for plan in POWER_PLANS {
            if let Some(pm) = per.get(*plan).and_then(Value::as_object) {
                for k in POWER_TIMEOUT_KEYS {
                    if pm.contains_key(*k) {
                        remove.push(format!("plan_timeouts.{plan}.{k}"));
                    }
                }
            }
        }
    }
    (set, remove)
}

// --------------------------------------------------------------- scroll / cursor / numlock

pub fn session_file() -> PathBuf {
    config_file("session", "config.json")
}

pub fn scroll_file() -> PathBuf {
    config_file("scroll", "config.json")
}

/// `lines` from `nfua-scroll --status` JSON (`{"settings": {"lines": 3}}`).
pub fn parse_scroll_status(text: &str) -> Option<u32> {
    let v: Value = serde_json::from_str(text).ok()?;
    let n = v.get("settings")?.get("lines")?.as_u64()?;
    (1..=20).contains(&n).then_some(n as u32)
}

/// NumLock at sign-in from the session settings (`numlock`: bool or `on`/`off`); default on.
pub fn numlock_from(session: &Map<String, Value>) -> bool {
    match session.get("numlock") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !matches!(s.trim().to_ascii_lowercase().as_str(), "off" | "false" | "no" | "0"),
        _ => true,
    }
}

/// Pointer size written to `cursor_size`: `nfua-sessiond` takes physical pixels, so the logical
/// size is multiplied by the display scale (32 at 200 % = 64).
pub fn cursor_pixels(logical: u32, scale_percent: u32) -> u32 {
    ((logical as u64 * scale_percent.max(100) as u64 + 50) / 100) as u32
}

/// The logical size (24/32/48) a saved `cursor_size` stands for at this scale, if any.
#[cfg(test)]
pub fn cursor_logical_from(px: u32, scale_percent: u32) -> Option<u32> {
    CURSOR_SIZES
        .iter()
        .map(|(v, _)| *v)
        .find(|v| cursor_pixels(*v, scale_percent) == px)
}

// -------------------------------------------------------------------------------- audio

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AudioSink {
    pub name: String,
    pub description: String,
}

/// `pactl -f json list sinks`.
pub fn parse_pactl_sinks_json(text: &str) -> Option<Vec<AudioSink>> {
    let v: Value = serde_json::from_str(text).ok()?;
    let arr = v.as_array()?;
    Some(
        arr.iter()
            .filter_map(|s| {
                let name = s.get("name")?.as_str()?.trim().to_string();
                if name.is_empty() {
                    return None;
                }
                let description = s
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .unwrap_or(&name)
                    .to_string();
                Some(AudioSink { name, description })
            })
            .collect(),
    )
}

/// `pactl list sinks` (plain text; `Name:` / `Description:` lines of each `Sink #N` block).
pub fn parse_pactl_sinks_text(text: &str) -> Vec<AudioSink> {
    let mut out: Vec<AudioSink> = Vec::new();
    let mut cur: Option<AudioSink> = None;
    for line in text.lines() {
        if !line.starts_with(char::is_whitespace) && !line.trim().is_empty() {
            if let Some(s) = cur.take().filter(|s| !s.name.is_empty()) {
                out.push(s);
            }
            cur = Some(AudioSink::default());
            continue;
        }
        let Some(s) = cur.as_mut() else { continue };
        let t = line.trim();
        if let Some(v) = t.strip_prefix("Name:") {
            if s.name.is_empty() {
                s.name = v.trim().to_string();
            }
        } else if let Some(v) = t.strip_prefix("Description:") {
            if s.description.is_empty() {
                s.description = v.trim().to_string();
            }
        }
    }
    if let Some(s) = cur.filter(|s| !s.name.is_empty()) {
        out.push(s);
    }
    for s in &mut out {
        if s.description.is_empty() {
            s.description = s.name.clone();
        }
    }
    out
}

fn query_sinks() -> (Vec<AudioSink>, Option<String>) {
    let sinks = match safety::run(&["pactl", "-f", "json", "list", "sinks"], 4, true) {
        Ok(r) if r.code == 0 => parse_pactl_sinks_json(&r.stdout),
        _ => None,
    }
    .unwrap_or_else(|| match safety::run(&["pactl", "list", "sinks"], 4, true) {
        Ok(r) if r.code == 0 => parse_pactl_sinks_text(&r.stdout),
        _ => Vec::new(),
    });
    let default = match safety::run(&["pactl", "get-default-sink"], 4, true) {
        Ok(r) if r.code == 0 => Some(r.stdout.trim().to_string()).filter(|s| !s.is_empty()),
        _ => None,
    };
    (sinks, default)
}

pub fn test_sound_file() -> Option<&'static str> {
    TEST_SOUNDS.iter().copied().find(|p| Path::new(p).is_file())
}

/// Play a short test sound on `sink` without waiting for it (gated like every other action).
pub fn play_test(sink: &str) -> Result<String, String> {
    if !valid_sink(sink) {
        return Err("Unknown sound device.".into());
    }
    let Some(file) = test_sound_file() else {
        return Err("No test sound is installed; play any video or song to check this device.".into());
    };
    let Some(prog) = safety::which("paplay") else {
        return Err("The sound test needs the paplay program.".into());
    };
    safety::spawn_detached(&[
        prog.to_string_lossy().to_string(),
        format!("--device={sink}"),
        file.to_string(),
    ])?;
    Ok("Playing a test sound...".into())
}

// ------------------------------------------------------------------------- state & choice

/// Everything the Display & Power step shows (read-only snapshot).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemState {
    pub display: Option<DisplayInfo>,
    pub display_error: Option<String>,
    /// Scale in percent (snapped to [`SCALES`]).
    pub scale_percent: u32,
    pub laptop: bool,
    /// `lines` now (3 when unknown).
    pub scroll_lines: u32,
    pub scroll_tool: bool,
    /// `cursor_size` in session/config.json (0 = automatic).
    pub cursor_size: u32,
    pub numlock: bool,
    pub sinks: Vec<AudioSink>,
    pub default_sink: Option<String>,
    pub sound_test: bool,
}

pub fn now() -> SystemState {
    let (display, display_error) = query_display();
    let scale_percent = read_scale_percent_from(&scale_file()).unwrap_or_else(|| {
        let s = nfua_common_rs::shm_surface::detect_scale_strict(None, 0);
        snap_scale_percent(f64::from(s))
    });
    let session = config::read(&session_file());
    let scroll_tool = safety::which("nfua-scroll").is_some();
    let scroll_lines = if scroll_tool {
        safety::run(&["nfua-scroll", "--status"], 4, true)
            .ok()
            .filter(|r| r.code == 0)
            .and_then(|r| parse_scroll_status(&r.stdout))
    } else {
        None
    }
    .or_else(|| {
        config::read(&scroll_file())
            .get("lines")
            .and_then(Value::as_u64)
            .filter(|n| (1..=20).contains(n))
            .map(|n| n as u32)
    })
    .unwrap_or(3);
    let (sinks, default_sink) = query_sinks();
    SystemState {
        display,
        display_error,
        scale_percent,
        laptop: is_laptop_in(Path::new("/sys")),
        scroll_lines,
        scroll_tool,
        cursor_size: session.get("cursor_size").and_then(Value::as_u64).unwrap_or(0) as u32,
        numlock: numlock_from(&session),
        sinks,
        default_sink,
        sound_test: test_sound_file().is_some() && safety::which("paplay").is_some(),
    }
}

/// A refresh rate for one monitor at its resolution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayChoice {
    pub output: String,
    pub width: u32,
    pub height: u32,
    pub rate: f64,
}

/// What Finish changes on this step; `None` fields are left as they are.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SystemChoice {
    pub display: Option<DisplayChoice>,
    /// Percent, one of [`SCALES`].
    pub scale: Option<u32>,
    pub power: Option<PowerChoice>,
    /// Lines per notch, one of [`SCROLL_LINES`].
    pub scroll_lines: Option<u32>,
    /// Logical pixels, one of [`CURSOR_SIZES`].
    pub cursor_size: Option<u32>,
    pub numlock: Option<bool>,
    pub audio_sink: Option<String>,
}

impl SystemChoice {
    pub fn is_empty(&self) -> bool {
        self == &SystemChoice::default()
    }
}

fn valid_output(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

fn valid_sink(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && !name.starts_with('-')
        && name.chars().all(|c| c.is_ascii_graphic())
}

/// Validate a choice; a display choice without an output is filled in from the live monitor
/// (the CLI's `--refresh-rate HZ`).
pub fn normal(c: &SystemChoice) -> Result<SystemChoice, String> {
    let mut out = c.clone();
    if let Some(ref mut d) = out.display {
        if d.output.is_empty() {
            let (info, err) = query_display();
            let Some(info) = info else {
                return Err(format!("refresh rate: {}", err.unwrap_or_else(|| "no monitor".into())));
            };
            let Some(r) = info.rates.iter().copied().find(|r| (r - d.rate).abs() < 0.6) else {
                let all: Vec<String> = info.rates.iter().map(|r| rate_label(*r)).collect();
                return Err(format!("{} cannot run at {} (it offers {})", info.output, rate_label(d.rate), all.join(", ")));
            };
            *d = DisplayChoice { output: info.output, width: info.width, height: info.height, rate: r };
        }
        if !valid_output(&d.output) {
            return Err(format!("bad monitor name {:?}", d.output));
        }
        if !(d.rate.is_finite() && (1.0..=1000.0).contains(&d.rate)) || d.width == 0 || d.height == 0 {
            return Err("refresh rate must be between 1 and 1000 Hz".into());
        }
    }
    if let Some(s) = out.scale {
        if !SCALES.contains(&s) {
            return Err("display scale must be one of: 100, 125, 150, 175, 200".into());
        }
    }
    if let Some(ref mut p) = out.power {
        p.preset = p.preset.trim().to_ascii_lowercase();
        if p.preset != "custom" {
            *p = PowerChoice::preset(&p.preset);
        }
        power_values(p)?;
    }
    if let Some(n) = out.scroll_lines {
        if !SCROLL_LINES.iter().any(|(v, _)| *v == n) {
            return Err("scroll speed must be one of: 3, 5, 8 lines".into());
        }
    }
    if let Some(n) = out.cursor_size {
        if !CURSOR_SIZES.iter().any(|(v, _)| *v == n) {
            return Err("cursor size must be one of: 24, 32, 48".into());
        }
    }
    if let Some(ref s) = out.audio_sink {
        if !valid_sink(s) {
            return Err(format!("bad sound device name {s:?}"));
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------------------- plan

/// One thing Finish does on this step: a program to run, or keys to merge into a JSON file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub what: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove: Vec<String>,
    /// A failure is noted but does not fail the step (helpers that may be missing).
    #[serde(default)]
    pub best_effort: bool,
    /// Started in the background (not waited for): a helper that may ask for a password.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub detach: bool,
}

fn argv_step(what: String, argv: &[&str], best_effort: bool) -> Step {
    Step { what, argv: argv.iter().map(|s| s.to_string()).collect(), best_effort, ..Default::default() }
}

fn file_step(what: String, file: &Path, set: Map<String, Value>, remove: Vec<String>) -> Step {
    Step { what, file: Some(file.to_string_lossy().to_string()), set: Some(set), remove, ..Default::default() }
}

/// Files the plan reads to work out its changes (tests point them into a temp folder).
#[derive(Debug, Clone)]
pub struct Files {
    pub scale: PathBuf,
    pub power: PathBuf,
    pub lockscreen: PathBuf,
    pub session: PathBuf,
    pub scroll: PathBuf,
    pub display_mode: PathBuf,
}

impl Files {
    pub fn live() -> Self {
        Files {
            scale: scale_file(),
            power: power_file(),
            lockscreen: lockscreen_file(),
            session: session_file(),
            scroll: scroll_file(),
            display_mode: config_file("settings", "display-mode.json"),
        }
    }
}

/// `display-mode.json` keys that make the new rate stick at the next sign-in
/// (`nfua-settings --apply-display-mode` restores it).
pub fn display_mode_changes(d: &DisplayChoice, existing: &Map<String, Value>) -> Map<String, Value> {
    let rate = (d.rate * 100.0).round() / 100.0;
    let mut set = Map::new();
    if let Some(list) = existing.get("monitors").and_then(Value::as_array) {
        let mut hit = false;
        let new_list: Vec<Value> = list
            .iter()
            .map(|m| {
                let mut m = m.clone();
                if m.get("output").and_then(Value::as_str) == Some(d.output.as_str()) {
                    m["w"] = json!(d.width);
                    m["h"] = json!(d.height);
                    m["rate"] = json!(rate);
                    hit = true;
                }
                m
            })
            .collect();
        if hit {
            set.insert("monitors".into(), Value::Array(new_list));
        }
    }
    let top_is_this = existing.get("output").and_then(Value::as_str).is_none_or(|o| o == d.output);
    if top_is_this {
        set.insert("output".into(), json!(d.output));
        set.insert("w".into(), json!(d.width));
        set.insert("h".into(), json!(d.height));
        set.insert("rate".into(), json!(rate));
        if !existing.contains_key("backend") {
            set.insert("backend".into(), json!("xrandr"));
        }
    }
    set
}

/// What Finish would do for this step (pure apart from reading `files`).
pub fn plan_with(c: &SystemChoice, files: &Files, scroll_tool: bool) -> Vec<Step> {
    let mut steps = Vec::new();
    if let Some(ref d) = c.display {
        let mode = format!("{}x{}", d.width, d.height);
        let rate = format!("{:.2}", d.rate);
        steps.push(argv_step(
            format!("refresh rate: {} at {}\u{d7}{} -> {}", d.output, d.width, d.height, rate_label(d.rate)),
            &["xrandr", "--output", &d.output, "--mode", &mode, "--rate", &rate],
            false,
        ));
        let set = display_mode_changes(d, &config::read(&files.display_mode));
        if !set.is_empty() {
            steps.push(file_step("keep this refresh rate at every sign-in".into(), &files.display_mode, set, Vec::new()));
        }
        // Copy the saved mode into the Xorg start-up snippet so the login screen and the first
        // frame after a restart already use it. Runs in the background: the system helper may ask
        // for a password, and Finish must not wait on that.
        let mut sync = argv_step(
            "start Xorg in this mode (display initializer)".into(),
            &["nfua-settings", "--sync-display-xorg"],
            true,
        );
        sync.detach = true;
        steps.push(sync);
    }
    if let Some(s) = c.scale {
        let mut set = Map::new();
        set.insert("scale".into(), json!(f64::from(s) / 100.0));
        steps.push(file_step(format!("display scale: {s}% (new apps and the next sign-in)"), &files.scale, set, Vec::new()));
    }
    if let Some(ref p) = c.power {
        if let Ok(v) = power_values(p) {
            let label = POWER_PRESETS.iter().find(|(k, _)| *k == p.preset).map(|(_, l)| *l).unwrap_or("Custom");
            let (set, remove) = power_config_changes(&v, &config::read(&files.power));
            steps.push(file_step(format!("power: {label} \u{2014} {}", power_summary(&v)), &files.power, set, remove));
            let mut lock = Map::new();
            lock.insert("idle_minutes".into(), json!(v.lock_idle_minutes));
            steps.push(file_step(
                format!("lock screen on idle: {}", if v.lock_idle_minutes == 0 { "off".to_string() } else { format!("after {}", minutes_label(v.lock_idle_minutes)) }),
                &files.lockscreen,
                lock,
                Vec::new(),
            ));
            if v.display_off == 0 {
                steps.push(argv_step(
                    "screen never blanks: X screen saver and DPMS off (xset)".into(),
                    &["xset", "-dpms", "s", "off", "s", "noblank"],
                    true,
                ));
            }
        }
    }
    if let Some(n) = c.scroll_lines {
        if scroll_tool {
            steps.push(argv_step(format!("wheel scroll speed: {n} lines per notch"), &["nfua-scroll", "--set", &format!("lines={n}")], false));
        } else {
            let mut set = Map::new();
            set.insert("lines".into(), json!(n));
            steps.push(file_step(format!("wheel scroll speed: {n} lines per notch (used when the scroll helper starts)"), &files.scroll, set, Vec::new()));
        }
    }
    let mut sess = Map::new();
    let mut sess_what = Vec::new();
    if let Some(n) = c.cursor_size {
        let scale = c.scale.unwrap_or_else(|| read_scale_percent_from(&files.scale).unwrap_or(100));
        let px = cursor_pixels(n, scale);
        sess.insert("cursor_size".into(), json!(px));
        sess_what.push(format!("cursor size {n} ({px} px at {scale}%)"));
    }
    if let Some(on) = c.numlock {
        sess.insert("numlock".into(), json!(on));
        sess_what.push(format!("NumLock at sign-in {}", if on { "on" } else { "off" }));
    }
    if !sess.is_empty() {
        let had_cursor = sess.contains_key("cursor_size");
        steps.push(file_step(sess_what.join(", "), &files.session, sess, Vec::new()));
        if had_cursor {
            steps.push(argv_step("tell the session (new pointer size)".into(), &["nfua-sessiond", "--reload-xsettings"], true));
        }
    }
    if let Some(ref sink) = c.audio_sink {
        steps.push(argv_step(format!("default sound output: {sink}"), &["pactl", "set-default-sink", sink], false));
    }
    steps
}

pub fn plan(c: &SystemChoice) -> Value {
    let steps = plan_with(c, &Files::live(), safety::which("nfua-scroll").is_some());
    json!({ "steps": steps })
}

/// Run one planned step. File steps are fenced (`safety::check_write`); program steps go
/// through `safety::run`, which is refused from an automation session.
pub fn run_step(st: &Step) -> Result<(), String> {
    if let (Some(file), Some(set)) = (&st.file, &st.set) {
        let p = PathBuf::from(file);
        safety::check_write(&p).map_err(|e| e.0)?;
        let rm: Vec<&str> = st.remove.iter().map(String::as_str).collect();
        return config::merge_write(&p, set, &rm, true).map(|_| ());
    }
    if st.detach {
        let Some((first, rest)) = st.argv.split_first() else {
            return Err("empty command".to_string());
        };
        let prog = safety::app_command(first).ok_or_else(|| format!("{first} is not installed"))?;
        let mut argv = vec![prog.to_string_lossy().into_owned()];
        argv.extend(rest.iter().cloned());
        return safety::spawn_detached(&argv);
    }
    let argv: Vec<&str> = st.argv.iter().map(String::as_str).collect();
    match safety::run(&argv, 20, false) {
        Ok(r) if r.code == 0 => Ok(()),
        Ok(r) => Err(r.stderr.trim().lines().last().unwrap_or("failed").to_string()),
        Err(e) => Err(e.0),
    }
}

pub(crate) fn apply_steps_with<F, R>(steps: &[Step], mut note: F, mut run_fn: R) -> Value
where
    F: FnMut(&str),
    R: FnMut(&Step) -> Result<(), String>,
{
    let mut done = Vec::new();
    let mut failed = Vec::new();
    let mut warnings = Vec::new();
    let mut xrandr_failed = false;
    for st in steps {
        let is_xrandr = st.argv.first().map(String::as_str) == Some("xrandr");
        let is_display_follow = st
            .file
            .as_deref()
            .is_some_and(|f| Path::new(f).file_name().and_then(|n| n.to_str()) == Some("display-mode.json"))
            || (st.argv.first().map(String::as_str) == Some("nfua-settings")
                && st.argv.iter().any(|a| a == "--sync-display-xorg"));
        if xrandr_failed && is_display_follow {
            warnings.push(json!({
                "what": st.what,
                "error": "Skipped because the requested display refresh rate failed."
            }));
            continue;
        }
        note(&format!("Display & Power: {}...", st.what));
        match run_fn(st) {
            Ok(()) => done.push(st.what.clone()),
            Err(e) if st.best_effort => warnings.push(json!({ "what": st.what, "error": e })),
            Err(e) => {
                if is_xrandr {
                    xrandr_failed = true;
                }
                failed.push(json!({ "what": st.what, "error": e }));
            }
        }
    }
    json!({
        "ok": failed.is_empty(),
        "done": done,
        "failed": failed,
        "warnings": warnings,
    })
}

/// Do the plan. Refused from an automation session; fenced in a test harness.
pub fn apply<F: FnMut(&str)>(c: &SystemChoice, note: F) -> Result<Value, Refused> {
    safety::require()?;
    let steps = plan_with(c, &Files::live(), safety::which("nfua-scroll").is_some());
    Ok(apply_steps_with(&steps, note, run_step))
}

#[cfg(test)]
mod tests {
    use super::*;

    const XRANDR: &str = "\
Screen 0: minimum 8 x 8, current 4480 x 1440, maximum 32767 x 32767
DP-1 disconnected (normal left inverted right x axis y axis)
HDMI-1 connected primary 2560x1440+0+0 (normal left inverted right x axis y axis) 697mm x 392mm
   2560x1440     60.00*+ 144.00   165.00   59.95
   2560x1440     120.00
   1920x1080     60.00    50.00    59.94
   1920x1080i    60.00    50.00
DP-2 connected 1920x1080+2560+0 (normal left inverted right x axis y axis) 527mm x 296mm
   1920x1080     60.00 +  74.97*
";

    #[test]
    fn xrandr_modes_parse_and_pick_the_primary_monitor() {
        let outs = parse_xrandr(XRANDR);
        assert_eq!(outs.len(), 3);
        assert!(!outs[0].connected && !outs[0].active);
        let hdmi = &outs[1];
        assert!(hdmi.connected && hdmi.primary && hdmi.active);
        assert_eq!(hdmi.modes.len(), 4);
        assert_eq!(hdmi.modes[0].current, Some(60.0));
        assert_eq!(hdmi.modes[0].rates, vec![60.0, 144.0, 165.0, 59.95]);
        assert_eq!((hdmi.modes[3].width, hdmi.modes[3].height), (1920, 1080), "interlaced mode keeps its size");
        assert_eq!(outs[2].modes[0].current, Some(74.97), "a separate '+' token is not a rate");
        assert_eq!(outs[2].modes[0].rates, vec![60.0, 74.97]);

        let d = pick_display(&outs).unwrap();
        assert_eq!(d.output, "HDMI-1");
        assert_eq!((d.width, d.height, d.rate), (2560, 1440, 60.0));
        assert_eq!(d.rates, vec![165.0, 144.0, 120.0, 60.0, 59.95], "every rate of the active size, highest first");
        assert_eq!(display_line(&d), "HDMI-1 \u{b7} 2560\u{d7}1440 @ 60 Hz");
        assert_eq!(max_rate_hint(&d), Some((165.0, "Max 165 Hz available".to_string())));

        // Already at the top: no hint
        let top = DisplayInfo { rate: 165.0, ..d.clone() };
        assert_eq!(max_rate_hint(&top), None);
    }

    #[test]
    fn xrandr_without_primary_or_active_output() {
        let no_primary = XRANDR.replace(" primary", "");
        assert_eq!(pick_display(&parse_xrandr(&no_primary)).unwrap().output, "HDMI-1", "first active one");
        let off = "Screen 0: minimum 8 x 8\nHDMI-1 connected (normal left)\n   1920x1080     60.00 +\n";
        assert_eq!(pick_display(&parse_xrandr(off)), None, "connected but showing nothing");
        assert!(parse_xrandr("").is_empty());
        assert!(parse_xrandr("garbage\n  not a mode line\n").iter().all(|o| o.modes.is_empty()));
    }

    #[test]
    fn rate_and_minute_labels() {
        assert_eq!(rate_label(60.0), "60 Hz");
        assert_eq!(rate_label(143.998), "144 Hz");
        assert_eq!(rate_label(59.94), "59.94 Hz");
        assert_eq!(minutes_label(0), "Never");
        assert_eq!(minutes_label(5), "5 min");
        assert_eq!(minutes_label(60), "1 hour");
        assert_eq!(minutes_label(120), "2 hours");
        assert_eq!(lock_label("screen-off"), "When screen turns off");
    }

    #[test]
    fn power_presets_map_to_the_power_and_lock_keys() {
        let on = power_values(&PowerChoice::preset("always-on")).unwrap();
        assert_eq!((on.display_off, on.sleep_after, on.display_off_battery, on.sleep_after_battery), (0, 0, 0, 0));
        assert!(!on.lock_on_idle);
        assert_eq!(on.lock_idle_minutes, 0);

        let bal = power_values(&PowerChoice::preset("balanced")).unwrap();
        assert_eq!((bal.display_off, bal.display_off_battery), (10, 5));
        assert_eq!((bal.sleep_after, bal.sleep_after_battery), (30, 15));
        assert!(bal.wakeup_password, "Balanced locks on sleep");
        assert_eq!(
            power_summary(&bal),
            "Screen off: 10 min (5 min on battery) \u{b7} Sleep: 30 min (15 min on battery) \u{b7} Lock: on sleep"
        );

        let custom = PowerChoice { preset: "custom".into(), screen_off: 15, sleep: 60, lock: "screen-off".into() };
        let c = power_values(&custom).unwrap();
        assert_eq!((c.display_off, c.display_off_battery, c.sleep_after), (15, 15, 60));
        assert!(c.lock_on_idle && c.wakeup_password);
        assert_eq!(c.lock_idle_minutes, 15);
        let never = power_values(&PowerChoice { lock: "never".into(), ..custom.clone() }).unwrap();
        assert!(!never.lock_on_idle && !never.wakeup_password);

        assert!(power_values(&PowerChoice { screen_off: 7, ..custom.clone() }).is_err());
        assert!(power_values(&PowerChoice { sleep: 45, ..custom.clone() }).is_err());
        assert!(power_values(&PowerChoice { lock: "maybe".into(), ..custom.clone() }).is_err());
        assert!(power_values(&PowerChoice::preset("turbo")).is_err());
        assert_eq!(auto_preset(true), "balanced");
        assert_eq!(auto_preset(false), "always-on");
    }

    #[test]
    fn power_config_serialization_clears_per_plan_overrides() {
        let existing: Map<String, Value> = serde_json::from_str(
            r#"{"plan":"balanced","button":"ask","plan_timeouts":{"balanced":{"display_off":3,"sleep_after":9},"performance":{"sleep_after_battery":60},"odd":{"display_off":1}}}"#,
        )
        .unwrap();
        let v = power_values(&PowerChoice::preset("always-on")).unwrap();
        let (set, mut remove) = power_config_changes(&v, &existing);
        assert_eq!(
            Value::Object(set),
            json!({
                "display_off": 0, "display_off_battery": 0, "sleep_after": 0, "sleep_after_battery": 0,
                "lock_on_idle": false, "wakeup_password": true
            })
        );
        remove.sort();
        assert_eq!(
            remove,
            vec![
                "plan_timeouts.balanced.display_off",
                "plan_timeouts.balanced.sleep_after",
                "plan_timeouts.performance.sleep_after_battery",
            ],
            "only real plans' timeout keys"
        );
        assert!(power_config_changes(&v, &Map::new()).1.is_empty());
    }

    #[test]
    fn laptop_detection_from_sysfs() {
        let dir = std::env::temp_dir().join(format!("nfua-welcome-sys-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ps = dir.join("class/power_supply");
        fs::create_dir_all(ps.join("AC")).unwrap();
        fs::write(ps.join("AC/type"), "Mains\n").unwrap();
        assert!(!is_laptop_in(&dir), "mains alone = desktop");
        fs::create_dir_all(ps.join("hidpp_battery_0")).unwrap();
        fs::write(ps.join("hidpp_battery_0/type"), "Battery\n").unwrap();
        fs::write(ps.join("hidpp_battery_0/scope"), "Device\n").unwrap();
        assert!(!is_laptop_in(&dir), "a wireless mouse battery is not the PC's");
        fs::create_dir_all(ps.join("BAT0")).unwrap();
        fs::write(ps.join("BAT0/type"), "Battery\n").unwrap();
        assert!(is_laptop_in(&dir));
        fs::remove_dir_all(ps.join("BAT0")).unwrap();
        fs::create_dir_all(dir.join("class/dmi/id")).unwrap();
        fs::write(dir.join("class/dmi/id/chassis_type"), "3\n").unwrap();
        assert!(!is_laptop_in(&dir), "chassis 3 = desktop");
        fs::write(dir.join("class/dmi/id/chassis_type"), "10\n").unwrap();
        assert!(is_laptop_in(&dir), "chassis 10 = notebook");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scale_scroll_cursor_and_numlock_readers() {
        assert_eq!(snap_scale_percent(1.0), 100);
        assert_eq!(snap_scale_percent(1.24), 125);
        assert_eq!(snap_scale_percent(2.0), 200);
        assert_eq!(snap_scale_percent(3.0), 200);
        let dir = std::env::temp_dir().join(format!("nfua-welcome-scale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("scale.json");
        assert_eq!(read_scale_percent_from(&f), None);
        fs::write(&f, r#"{"scale": 1.5}"#).unwrap();
        assert_eq!(read_scale_percent_from(&f), Some(150));
        fs::write(&f, r#"{"scale": "1.75"}"#).unwrap();
        assert_eq!(read_scale_percent_from(&f), Some(175));
        fs::write(&f, r#"{"scale": 9}"#).unwrap();
        assert_eq!(read_scale_percent_from(&f), None);
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(parse_scroll_status(r#"{"running":true,"settings":{"enabled":true,"lines":5}}"#), Some(5));
        assert_eq!(parse_scroll_status(r#"{"settings":{"lines":99}}"#), None);
        assert_eq!(parse_scroll_status("not json"), None);

        assert_eq!(cursor_pixels(32, 100), 32);
        assert_eq!(cursor_pixels(32, 200), 64);
        assert_eq!(cursor_pixels(24, 125), 30);
        assert_eq!(cursor_logical_from(64, 200), Some(32));
        assert_eq!(cursor_logical_from(0, 200), None, "0 = automatic");

        let m = |t: &str| serde_json::from_str::<Map<String, Value>>(t).unwrap();
        assert!(numlock_from(&Map::new()), "on by default");
        assert!(!numlock_from(&m(r#"{"numlock": false}"#)));
        assert!(!numlock_from(&m(r#"{"numlock": "off"}"#)));
        assert!(numlock_from(&m(r#"{"numlock": "on"}"#)));
    }

    #[test]
    fn pactl_sink_parsers() {
        let js = r#"[{"index":52,"name":"alsa_output.pci-0000_0b_00.4.analog-stereo","description":"Speakers"},
                     {"index":60,"name":"bluez_output.headset","description":""},{"name":""}]"#;
        let sinks = parse_pactl_sinks_json(js).unwrap();
        assert_eq!(sinks.len(), 2);
        assert_eq!(sinks[0].description, "Speakers");
        assert_eq!(sinks[1].description, "bluez_output.headset", "no description -> the name");
        assert!(parse_pactl_sinks_json("Sink #1").is_none());

        let txt = "Sink #52\n\tState: SUSPENDED\n\tName: alsa_output.analog-stereo\n\tDescription: Built-in Audio Analog Stereo\n\tDriver: module-alsa-card.c\n\tProperties:\n\t\tdevice.description = \"x\"\n\nSink #61\n\tName: hdmi.stereo\n";
        let sinks = parse_pactl_sinks_text(txt);
        assert_eq!(sinks.len(), 2);
        assert_eq!(sinks[0], AudioSink { name: "alsa_output.analog-stereo".into(), description: "Built-in Audio Analog Stereo".into() });
        assert_eq!(sinks[1].description, "hdmi.stereo");
    }

    #[test]
    fn choice_validation() {
        let ok = SystemChoice {
            display: Some(DisplayChoice { output: "HDMI-1".into(), width: 2560, height: 1440, rate: 144.0 }),
            scale: Some(125),
            power: Some(PowerChoice { preset: "Balanced".into(), screen_off: 7, sleep: 1, lock: "x".into() }),
            scroll_lines: Some(5),
            cursor_size: Some(48),
            numlock: Some(false),
            audio_sink: Some("alsa_output.analog-stereo".into()),
        };
        let n = normal(&ok).unwrap();
        assert_eq!(n.power, Some(PowerChoice::preset("balanced")), "preset ignores custom fields");
        let bad = |f: fn(&mut SystemChoice)| {
            let mut c = ok.clone();
            f(&mut c);
            normal(&c).is_err()
        };
        assert!(bad(|c| c.scale = Some(110)));
        assert!(bad(|c| c.scroll_lines = Some(4)));
        assert!(bad(|c| c.cursor_size = Some(40)));
        assert!(bad(|c| c.audio_sink = Some("--help".into())));
        assert!(bad(|c| c.audio_sink = Some("two words".into())));
        assert!(bad(|c| c.display.as_mut().unwrap().output = "HDMI;rm".into()));
        assert!(bad(|c| c.display.as_mut().unwrap().rate = 0.0));
        assert!(bad(|c| c.power = Some(PowerChoice { preset: "custom".into(), screen_off: 5, sleep: 15, lock: "".into() })));
        assert!(SystemChoice::default().is_empty());
    }

    fn files_in(dir: &Path) -> Files {
        Files {
            scale: dir.join("shell/scale.json"),
            power: dir.join("power/config.json"),
            lockscreen: dir.join("lockscreen/config.json"),
            session: dir.join("session/config.json"),
            scroll: dir.join("scroll/config.json"),
            display_mode: dir.join("settings/display-mode.json"),
        }
    }

    #[test]
    fn plan_steps_cover_every_setting() {
        let dir = std::env::temp_dir().join(format!("nfua-welcome-sysplan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let files = files_in(&dir);
        fs::create_dir_all(dir.join("settings")).unwrap();
        fs::write(
            &files.display_mode,
            r#"{"backend":"xrandr","output":"HDMI-1","w":2560,"h":1440,"rate":60.0,
                "monitors":[{"output":"HDMI-1","w":2560,"h":1440,"rate":60.0,"scale":1.0,"x":0,"y":0},
                            {"output":"DP-2","w":1920,"h":1080,"rate":60.0,"scale":1.0,"x":2560,"y":0}]}"#,
        )
        .unwrap();
        let c = SystemChoice {
            display: Some(DisplayChoice { output: "HDMI-1".into(), width: 2560, height: 1440, rate: 143.998 }),
            scale: Some(200),
            power: Some(PowerChoice::preset("always-on")),
            scroll_lines: Some(5),
            cursor_size: Some(32),
            numlock: Some(false),
            audio_sink: Some("alsa_output.analog-stereo".into()),
        };
        let steps = plan_with(&c, &files, true);
        let argvs: Vec<Vec<String>> = steps.iter().map(|s| s.argv.clone()).filter(|a| !a.is_empty()).collect();
        assert!(argvs.contains(&["xrandr", "--output", "HDMI-1", "--mode", "2560x1440", "--rate", "144.00"].map(String::from).to_vec()));
        assert!(argvs.contains(&["xset", "-dpms", "s", "off", "s", "noblank"].map(String::from).to_vec()), "Never = no blanking");
        assert!(argvs.contains(&["nfua-scroll", "--set", "lines=5"].map(String::from).to_vec()));
        assert!(argvs.contains(&["nfua-sessiond", "--reload-xsettings"].map(String::from).to_vec()));
        assert!(argvs.contains(&["pactl", "set-default-sink", "alsa_output.analog-stereo"].map(String::from).to_vec()));
        let sync = steps
            .iter()
            .find(|s| s.argv == ["nfua-settings", "--sync-display-xorg"])
            .expect("a refresh-rate choice also syncs the Xorg start-up snippet");
        assert!(sync.detach && sync.best_effort, "the display initializer runs in the background, best effort");
        let xr = steps.iter().position(|s| s.argv.first().map(String::as_str) == Some("xrandr")).unwrap();
        let sy = steps.iter().position(|s| s.argv.first().map(String::as_str) == Some("nfua-settings")).unwrap();
        let dmi = steps.iter().position(|s| s.file.as_deref() == Some(files.display_mode.to_str().unwrap())).unwrap();
        assert!(xr < dmi && dmi < sy, "sync runs after the mode is set and saved");

        let file_set = |f: &Path| {
            steps
                .iter()
                .find(|s| s.file.as_deref() == Some(f.to_str().unwrap()))
                .and_then(|s| s.set.clone())
                .unwrap_or_else(|| panic!("no step for {}", f.display()))
        };
        let dm = file_set(&files.display_mode);
        assert_eq!(dm["rate"], json!(144.0));
        assert_eq!(dm["monitors"][0]["rate"], json!(144.0));
        assert_eq!(dm["monitors"][1]["rate"], json!(60.0), "the other monitor is kept");
        assert_eq!(file_set(&files.scale)["scale"], json!(2.0));
        assert_eq!(file_set(&files.power)["display_off"], json!(0));
        assert_eq!(file_set(&files.lockscreen)["idle_minutes"], json!(0));
        let sess = file_set(&files.session);
        assert_eq!(sess["cursor_size"], json!(64), "32 logical at 200 %");
        assert_eq!(sess["numlock"], json!(false));

        // Without the scroll helper the value waits in its config file; no xset when the
        // screen does turn off; nothing chosen -> nothing to do.
        let c2 = SystemChoice { scroll_lines: Some(8), power: Some(PowerChoice::preset("balanced")), ..Default::default() };
        let steps2 = plan_with(&c2, &files, false);
        assert!(steps2.iter().all(|s| s.argv.first().map(String::as_str) != Some("xset")));
        assert!(steps2.iter().any(|s| s.file.as_deref() == Some(files.scroll.to_str().unwrap())));
        assert!(plan_with(&SystemChoice::default(), &files, true).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn display_mode_written_fresh_when_missing() {
        let d = DisplayChoice { output: "DP-1".into(), width: 1920, height: 1080, rate: 239.76 };
        let set = display_mode_changes(&d, &Map::new());
        assert_eq!(Value::Object(set), json!({"backend": "xrandr", "output": "DP-1", "w": 1920, "h": 1080, "rate": 239.76}));
        // Another monitor at the top level and no list entry: nothing to rewrite there
        let other: Map<String, Value> = serde_json::from_str(r#"{"output":"HDMI-0","w":3840,"h":2160,"rate":60.0}"#).unwrap();
        assert!(display_mode_changes(&d, &other).is_empty());
    }
}
