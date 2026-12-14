//! Per-monitor scale: the table the window manager publishes and the per-window push that tells an
//! app which scale its window is shown at.
//!
//! Two tiers, so nothing wakes up that does not have to:
//!
//! * Root `_NFUA_MONITOR_SCALES` (`UTF8_STRING`), written only by `nfua-wm` and only when it changes:
//!   `v1 gen=<n> mode=<native|uniform> legacy=<pct>;<name>=<x>,<y>,<w>,<h>,<pct>[,p];…`
//!   Entry order is the WM's monitor order (primary first). Shell surfaces that already listen to the
//!   root read it; normal apps never do.
//! * `_NFUA_WINDOW_SCALE` (`CARDINAL[3] = [pct, gen, monitor]`) on each window that set
//!   `_NFUA_DPI_AWARE = [2, created_pct]` before it was mapped. The WM writes it on the one window whose
//!   home monitor changed, followed by the new size, in one flush.
//!
//! Without `nfua-wm` (greeter, other WM, test rigs) neither property exists and everything falls back
//! to [`crate::shm_surface::detect_scale_strict`], exactly as before.
//!
//! Scales never come from EDID millimetres. No RandR transform is ever involved: every monitor scans
//! out 1:1 and each window is drawn for the monitor it is on.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde_json::{Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub const ATOM_MONITOR_SCALES: &str = "_NFUA_MONITOR_SCALES";
pub const ATOM_DPI_AWARE: &str = "_NFUA_DPI_AWARE";
pub const ATOM_WINDOW_SCALE: &str = "_NFUA_WINDOW_SCALE";
/// Protocol version an app announces in `_NFUA_DPI_AWARE[0]`.
pub const DPI_AWARE_VERSION: u32 = 2;
/// Scales a monitor can have, in percent. All are multiples of 25, so every pct is exact.
pub const ALLOWED_PCTS: [u16; 8] = [100, 125, 150, 175, 200, 225, 250, 300];
/// Longest table accepted from the root window (8 monitors fit in well under 1 KiB).
const MAX_TABLE: usize = 4096;

/// What a `scale.json` `"scale"` may hold to be used at all: 50 %..300 % (below 100 % the desktop
/// draws at 100 %). Anything else (`99.0`, `0`, negative, NaN, not a number) is ignored by every
/// reader alike, so the session falls back to 100 % (`Xft.dpi: 96`) everywhere instead of one part
/// clamping it to 400 % while another stays at 96 DPI.
pub const SHELL_SCALE_ACCEPTED: std::ops::RangeInclusive<f64> = 0.5..=3.0;

/// The session scale a `scale.json` `"scale"` value stands for (number or numeric string), or
/// `None` when it is outside [`SHELL_SCALE_ACCEPTED`]. The result is always within 1.0..=3.0.
pub fn shell_scale_value(v: &Value) -> Option<f64> {
    let s = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(t) => t.trim().replace(',', ".").parse::<f64>().ok()?,
        _ => return None,
    };
    (s.is_finite() && SHELL_SCALE_ACCEPTED.contains(&s)).then(|| s.clamp(1.0, *SHELL_SCALE_ACCEPTED.end()))
}

/// [`shell_scale_value`] of a parsed `scale.json`.
pub fn shell_scale_of(map: &Map<String, Value>) -> Option<f64> {
    map.get("scale").and_then(shell_scale_value)
}

/// The session scale from `~/.config/nfua/shell/scale.json` when it holds a usable one.
pub fn read_shell_scale() -> Option<f64> {
    shell_scale_of(&crate::config::read(&crate::paths::shell_file("scale.json")))
}

/// `~/.config/nfua/shell/display-scales.json`: the per-monitor scales a person picked.
pub fn scales_file() -> PathBuf {
    crate::paths::shell_file("display-scales.json")
}

/// The allowed pct closest to `scale` (`1.3` → 125, `2.0` → 200). Anything not finite is 100.
pub fn pct_of(scale: f64) -> u16 {
    if !scale.is_finite() {
        return 100;
    }
    let want = scale * 100.0;
    ALLOWED_PCTS
        .into_iter()
        .min_by(|a, b| (f64::from(*a) - want).abs().total_cmp(&(f64::from(*b) - want).abs()))
        .unwrap_or(100)
}

pub fn scale_of_pct(pct: u16) -> f32 {
    f32::from(pct) / 100.0
}

/// Monitor rectangle in root coordinates.
///
/// The edges are computed in `i64`, so no rectangle (not even a hostile one from a property) can
/// overflow; [`ScaleMap::parse`] also rejects anything outside the X11 coordinate range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct MonRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl MonRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> i64 {
        i64::from(self.x) + i64::from(self.w)
    }

    pub fn bottom(self) -> i64 {
        i64::from(self.y) + i64::from(self.h)
    }

    /// Half-open: the pixel column `x + w` belongs to the next monitor.
    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && i64::from(x) < self.right() && y >= self.y && i64::from(y) < self.bottom()
    }

    /// `o` lies completely inside (or equals) this rectangle.
    pub fn contains_rect(self, o: MonRect) -> bool {
        o.x >= self.x && o.y >= self.y && o.right() <= self.right() && o.bottom() <= self.bottom()
    }

    pub fn centre(self) -> (i32, i32) {
        let mid = |a: i32, len: i32| (i64::from(a) + i64::from(len) / 2).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        (mid(self.x, self.w), mid(self.y, self.h))
    }

    pub fn overlap(self, o: MonRect) -> i64 {
        let w = (self.right().min(o.right()) - i64::from(self.x.max(o.x))).max(0);
        let h = (self.bottom().min(o.bottom()) - i64::from(self.y.max(o.y))).max(0);
        w.saturating_mul(h)
    }

    /// Squared distance from `(x, y)` to the nearest pixel of the rectangle.
    pub fn dist2(self, x: i32, y: i32) -> i64 {
        let (x, y) = (i64::from(x), i64::from(y));
        let dx = (i64::from(self.x) - x).max(0).max(x - (self.right() - 1));
        let dy = (i64::from(self.y) - y).max(0).max(y - (self.bottom() - 1));
        dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
    }

    /// Fits the X11 wire types of a monitor (`INT16` origin, `CARD16` size) and its far edges do
    /// not overflow `i32`.
    pub fn is_x11_sane(self) -> bool {
        let pos = |v: i32| (i32::from(i16::MIN)..=i32::from(i16::MAX)).contains(&v);
        let len = |v: i32| (1..=i32::from(u16::MAX)).contains(&v);
        pos(self.x)
            && pos(self.y)
            && len(self.w)
            && len(self.h)
            && self.x.checked_add(self.w).is_some()
            && self.y.checked_add(self.h).is_some()
    }
}

/// Index of the monitor that holds `(x, y)`, else the nearest one. `None` only for no monitors.
pub fn index_at(monitors: &[MonRect], x: i32, y: i32) -> Option<usize> {
    monitors
        .iter()
        .position(|m| m.contains(x, y))
        .or_else(|| (0..monitors.len()).min_by_key(|&i| (monitors[i].dist2(x, y), i)))
}

/// Home monitor of a window with outer rectangle `r`: the one holding its centre, else the one it
/// overlaps most, else the nearest.
pub fn home_of(monitors: &[MonRect], r: MonRect) -> Option<usize> {
    let (cx, cy) = r.centre();
    if let Some(i) = monitors.iter().position(|m| m.contains(cx, cy)) {
        return Some(i);
    }
    let best = (0..monitors.len()).max_by_key(|&i| (monitors[i].overlap(r), std::cmp::Reverse(i)))?;
    if monitors[best].overlap(r) > 0 {
        return Some(best);
    }
    index_at(monitors, cx, cy)
}

/// Home monitor with hysteresis, so a window never flaps between two scales at a seam.
///
/// The current home is kept while it still holds the window's centre. Otherwise the window moves to
/// the candidate only if the rectangle it would have there (`rescaled(candidate)`, the same window at
/// the candidate's scale) is still homed on the candidate: a fixpoint. Else it stays where it is.
pub fn rehome(
    monitors: &[MonRect],
    current: Option<usize>,
    r: MonRect,
    rescaled: impl Fn(usize) -> MonRect,
) -> Option<usize> {
    let cur = current.filter(|&i| i < monitors.len());
    let (cx, cy) = r.centre();
    if let Some(i) = cur.filter(|&i| monitors[i].contains(cx, cy)) {
        return Some(i);
    }
    let cand = home_of(monitors, r)?;
    match cur {
        Some(c) if c == cand => Some(c),
        Some(c) => Some(if home_of(monitors, rescaled(cand)) == Some(cand) { cand } else { c }),
        None => Some(cand),
    }
}

/// Longest window side a rescale may produce. X11 sizes are `CARD16` and `ConfigureNotify` carries
/// them as such, positions are `INT16`: anything longer would be narrowed on the wire, and the
/// client would be told a size the server does not have. `nfua-wm` clamps requests to the same.
pub const MAX_LEN: i32 = 32_000;

/// `round(logical · scale)` with Rust's half-away-from-zero rounding, never below 1 and never
/// above [`MAX_LEN`] (a NaN gives 1).
pub fn rescale_len(logical: f64, scale: f64) -> i32 {
    let v = (logical * scale).round();
    if v.is_nan() { 1 } else { v.clamp(1.0, f64::from(MAX_LEN)) as i32 }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScaleMode {
    /// Every output scans out 1:1; NFUA surfaces are drawn per monitor. Default.
    #[default]
    Native,
    /// Opt-in "same size for all apps": secondaries are scaled by the GPU to the main display's
    /// density, the main display never is. The table lists every monitor at the primary pct.
    Uniform,
}

impl ScaleMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Uniform => "uniform",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "native" => Some(Self::Native),
            "uniform" => Some(Self::Uniform),
            _ => None,
        }
    }
}

/// One entry of the root table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorScale {
    pub name: String,
    pub rect: MonRect,
    pub pct: u16,
    pub primary: bool,
}

impl MonitorScale {
    pub fn scale(&self) -> f32 {
        scale_of_pct(self.pct)
    }
}

/// Root `_NFUA_MONITOR_SCALES`, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaleMap {
    pub gen: u32,
    pub mode: ScaleMode,
    /// The session-wide scale (`scale.json`): Xft.dpi, cursors, every app not yet per-monitor.
    pub legacy_pct: u16,
    pub monitors: Vec<MonitorScale>,
}

/// Name as it goes into the table: the separators of the format can never appear in it.
fn clean_name(n: &str) -> String {
    let s: String = n
        .chars()
        .map(|c| if c.is_ascii_graphic() && !matches!(c, ';' | '=' | ',') { c } else { '_' })
        .collect();
    if s.is_empty() { "_".into() } else { s }
}

impl ScaleMap {
    /// Strict: `None` on any malformed part, pct outside [`ALLOWED_PCTS`], empty or negative sizes,
    /// rectangles outside the X11 range (or whose edges overflow), duplicate names, no monitors.
    pub fn parse(s: &str) -> Option<Self> {
        if s.len() > MAX_TABLE {
            return None;
        }
        let mut parts = s.split(';');
        let mut head = parts.next()?.split(' ');
        if head.next()? != "v1" {
            return None;
        }
        let gen = head.next()?.strip_prefix("gen=")?.parse().ok()?;
        let mode = ScaleMode::parse(head.next()?.strip_prefix("mode=")?)?;
        let legacy_pct = pct_field(head.next()?.strip_prefix("legacy=")?)?;
        if head.next().is_some() {
            return None;
        }
        let mut monitors = Vec::new();
        let mut names = HashSet::new();
        for e in parts {
            let (name, rest) = e.split_once('=')?;
            if name.is_empty() || clean_name(name) != name || !names.insert(name) {
                return None;
            }
            let f: Vec<&str> = rest.split(',').collect();
            if !(5..=6).contains(&f.len()) {
                return None;
            }
            let num = |s: &str| s.parse::<i32>().ok();
            let rect = MonRect::new(num(f[0])?, num(f[1])?, num(f[2])?, num(f[3])?);
            // Positive sizes, X11 ranges, and edges that never overflow.
            if !rect.is_x11_sane() {
                return None;
            }
            let pct = pct_field(f[4])?;
            let primary = match f.get(5) {
                None => false,
                Some(&"p") => true,
                Some(_) => return None,
            };
            monitors.push(MonitorScale { name: name.to_string(), rect, pct, primary });
        }
        if monitors.is_empty() {
            return None;
        }
        Some(Self { gen, mode, legacy_pct, monitors })
    }

    /// Canonical text: `parse(encode(x)) == x`.
    pub fn encode(&self) -> String {
        let mut s = format!("v1 gen={} mode={} legacy={}", self.gen, self.mode.as_str(), self.legacy_pct);
        for m in &self.monitors {
            let r = m.rect;
            s.push_str(&format!(";{}={},{},{},{},{}", clean_name(&m.name), r.x, r.y, r.w, r.h, m.pct));
            if m.primary {
                s.push_str(",p");
            }
        }
        s
    }

    /// Same table apart from the generation (nothing to publish).
    pub fn same_as(&self, o: &ScaleMap) -> bool {
        (self.mode, self.legacy_pct, &self.monitors) == (o.mode, o.legacy_pct, &o.monitors)
    }

    pub fn rects(&self) -> Vec<MonRect> {
        self.monitors.iter().map(|m| m.rect).collect()
    }

    pub fn legacy(&self) -> f32 {
        scale_of_pct(self.legacy_pct)
    }

    /// Scale of monitor `i`, the legacy one for an index that is not there.
    pub fn scale_of(&self, i: usize) -> f32 {
        self.monitors.get(i).map_or(self.legacy(), MonitorScale::scale)
    }

    /// Scale at a point: the monitor holding it, else the nearest.
    pub fn at_point(&self, x: i32, y: i32) -> f32 {
        index_at(&self.rects(), x, y).map_or(self.legacy(), |i| self.scale_of(i))
    }

    /// Home monitor of a rectangle and its scale (centre rule, as the WM uses it).
    pub fn for_rect(&self, r: MonRect) -> (usize, f32) {
        home_of(&self.rects(), r).map_or((0, self.legacy()), |i| (i, self.scale_of(i)))
    }

    /// More than one distinct scale is in use.
    pub fn is_mixed(&self) -> bool {
        self.monitors.iter().any(|m| m.pct != self.monitors[0].pct)
    }

    /// Read the root table. `None` when there is none (no `nfua-wm`), when it is malformed (wrong
    /// type or format, longer than [`MAX_TABLE`], not parseable) and when the window manager that
    /// wrote it is gone: a table left behind by a crashed WM describes nothing any more.
    pub fn read(conn: &impl Connection, root: Window) -> Option<Self> {
        if !wm_alive(conn, root) {
            return None;
        }
        let atom = intern(conn, ATOM_MONITOR_SCALES)?;
        let utf8 = intern(conn, "UTF8_STRING")?;
        let r = conn.get_property(false, root, atom, utf8, 0, (MAX_TABLE / 4) as u32).ok()?.reply().ok()?;
        Self::parse(text_value(r.type_, r.format, r.bytes_after, &r.value, utf8)?)
    }

    /// Named list for toolkits that understand per-screen factors on X11
    /// (`QT_SCREEN_SCALE_FACTORS`, `WINIT_X11_SCALE_FACTOR`): `HDMI-0=2;DP-1=1`.
    pub fn named_factors(&self) -> String {
        self.monitors
            .iter()
            .map(|m| {
                let v = format!("{:.2}", m.scale());
                format!("{}={}", m.name, v.trim_end_matches('0').trim_end_matches('.'))
            })
            .collect::<Vec<_>>()
            .join(";")
    }
}

fn pct_field(s: &str) -> Option<u16> {
    s.parse::<u16>().ok().filter(|p| ALLOWED_PCTS.contains(p))
}

fn intern(conn: &impl Connection, name: &str) -> Option<u32> {
    Some(conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom)
}

/// The text of a `UTF8_STRING` property reply, only when it is exactly that: the expected type,
/// format 8 and nothing left unread (a cut-off prefix of a longer value is never parsed).
fn text_value(kind: u32, format: u8, bytes_after: u32, value: &[u8], utf8: u32) -> Option<&str> {
    if kind != utf8 || format != 8 || bytes_after != 0 || value.len() > MAX_TABLE {
        return None;
    }
    std::str::from_utf8(value).ok()
}

/// The `CARDINAL[n]` values of a property reply, only when it is exactly that: type `CARDINAL`,
/// format 32, exactly `n` values and nothing left unread.
fn cardinals_value(kind: u32, format: u8, bytes_after: u32, value: &[u8], n: usize) -> Option<Vec<u32>> {
    if kind != u32::from(AtomEnum::CARDINAL) || format != 32 || bytes_after != 0 || value.len() != n * 4 {
        return None;
    }
    Some(value.as_chunks::<4>().0.iter().map(|c| u32::from_ne_bytes(*c)).collect())
}

/// Read `CARDINAL[n]` property `atom` of `win` strictly (see [`cardinals_value`]).
pub fn read_cardinals(conn: &impl Connection, win: Window, atom: u32, n: usize) -> Option<Vec<u32>> {
    if atom == 0 || n == 0 {
        return None;
    }
    // Exactly `n` asked for: a longer property shows up as `bytes_after != 0`.
    let r = conn.get_property(false, win, atom, AtomEnum::CARDINAL, 0, n as u32).ok()?.reply().ok()?;
    cardinals_value(r.type_, r.format, r.bytes_after, &r.value, n)
}

/// A window manager runs: root `_NET_SUPPORTING_WM_CHECK` names a window that exists and names
/// itself in the same property (EWMH). After a WM crash the server destroyed that window, so
/// whatever the WM left on the root is known to be stale.
pub fn wm_alive(conn: &impl Connection, root: Window) -> bool {
    let Some(check) = intern(conn, "_NET_SUPPORTING_WM_CHECK") else { return false };
    let read = |w: Window| -> Option<Window> {
        let r = conn.get_property(false, w, check, AtomEnum::WINDOW, 0, 1).ok()?.reply().ok()?;
        if r.type_ != u32::from(AtomEnum::WINDOW) || r.format != 32 || r.bytes_after != 0 || r.value.len() != 4 {
            return None;
        }
        Some(u32::from_ne_bytes([r.value[0], r.value[1], r.value[2], r.value[3]]))
    };
    read(root).is_some_and(|w| w != 0 && read(w) == Some(w))
}

// ------------------------------------------------------------------ scales file + live monitors

/// A monitor as the WM sees it right now.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiveMonitor {
    /// RandR 1.5 monitor name (the output name on real hardware).
    pub name: String,
    pub rect: MonRect,
    pub primary: bool,
    /// First RandR output of the monitor, if any (Xvfb `--setmonitor` monitors have none).
    pub output: Option<String>,
    /// [`crate::edid::edid_key`] of that output.
    pub edid_key: Option<String>,
}

impl LiveMonitor {
    /// Keys to look up, most stable first: `edid:…`, `output:…`, `name:…`.
    pub fn keys(&self) -> Vec<String> {
        let mut k = Vec::with_capacity(3);
        k.extend(self.edid_key.clone());
        k.extend(self.output.as_ref().map(|o| format!("output:{o}")));
        k.push(format!("name:{}", self.name));
        k
    }

    /// The key Settings stores a new scale under.
    pub fn best_key(&self) -> String {
        self.keys().remove(0)
    }
}

/// `display-scales.json`, parsed.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScalesFile {
    pub mode: ScaleMode,
    /// Key → pct. Keys with no live monitor stay in the file and apply when it comes back.
    pub scales: HashMap<String, u16>,
}

impl ScalesFile {
    pub fn from_map(m: &Map<String, Value>) -> Self {
        let mode = m.get("mode").and_then(Value::as_str).and_then(ScaleMode::parse).unwrap_or_default();
        let scales = m
            .get("monitors")
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| {
                        let s = v.get("scale").and_then(Value::as_f64).or_else(|| v.as_f64())?;
                        let pct = (s * 100.0).round();
                        (pct.is_finite() && ALLOWED_PCTS.contains(&(pct as u16)) && (pct - s * 100.0).abs() < 0.01)
                            .then_some((k.clone(), pct as u16))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self { mode, scales }
    }

    pub fn load() -> Self {
        Self::from_map(&crate::config::read(&scales_file()))
    }

    pub fn pct_for(&self, m: &LiveMonitor) -> Option<u16> {
        m.keys().iter().find_map(|k| self.scales.get(k).copied())
    }
}

/// The table for `live` (WM order, primary first). Pure, for tests and the WM alike.
///
/// * The main display always has the session scale (`scale.json`, `legacy_pct`): that file *is* the
///   main display's scale, and Xft.dpi, cursors and every app that is not per-monitor follow it.
/// * Every other monitor gets the scale stored under its first matching key, else `legacy_pct`.
/// * Mirrors (a monitor inside or equal to an earlier one) share that one's scale: a duplicated
///   picture cannot have two sizes.
/// * Uniform mode lists every monitor at the main display's scale.
///
/// `gen` is 0; the publisher numbers what it publishes.
pub fn resolve(file: &ScalesFile, live: &[LiveMonitor], legacy_pct: u16) -> ScaleMap {
    let legacy_pct = if ALLOWED_PCTS.contains(&legacy_pct) { legacy_pct } else { pct_of(f64::from(legacy_pct) / 100.0) };
    let main = live.iter().position(|m| m.primary).unwrap_or(0);
    let mirrors = |a: MonRect, b: MonRect| a.contains_rect(b) || b.contains_rect(a);
    let mut pcts: Vec<u16> = Vec::with_capacity(live.len());
    for (i, m) in live.iter().enumerate() {
        let pct = if i == main || mirrors(m.rect, live[main].rect) {
            legacy_pct
        } else if let Some(j) = (0..i).find(|&j| mirrors(live[j].rect, m.rect)) {
            pcts[j]
        } else {
            file.pct_for(m).unwrap_or(legacy_pct)
        };
        pcts.push(pct);
    }
    if file.mode == ScaleMode::Uniform {
        pcts.iter_mut().for_each(|v| *v = legacy_pct);
    }
    let mut names = HashSet::new();
    let monitors = live
        .iter()
        .zip(pcts)
        .map(|(m, pct)| {
            // Unique names, so the table always parses (two unnamed Xvfb monitors and the like).
            let mut name = clean_name(&m.name);
            let mut n = 2;
            while !names.insert(name.clone()) {
                name = format!("{}#{n}", clean_name(&m.name));
                n += 1;
            }
            MonitorScale { name, rect: m.rect, pct, primary: m.primary }
        })
        .collect();
    ScaleMap { gen: 0, mode: file.mode, legacy_pct, monitors }
}

// ------------------------------------------------------------------ per-window value

/// `_NFUA_WINDOW_SCALE` = `[pct, gen, monitor]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowScaleValue {
    pub pct: u16,
    /// Table generation it was computed from.
    pub gen: u32,
    /// Index into the root table (= the WM's monitor index).
    pub monitor: u32,
}

impl WindowScaleValue {
    pub fn encode(self) -> [u32; 3] {
        [u32::from(self.pct), self.gen, self.monitor]
    }

    /// Exactly three values with an offered pct; anything else is no value.
    pub fn decode(v: &[u32]) -> Option<Self> {
        let &[pct, gen, monitor] = v else { return None };
        let pct = u16::try_from(pct).ok().filter(|p| ALLOWED_PCTS.contains(p))?;
        Some(Self { pct, gen, monitor })
    }

    pub fn scale(self) -> f32 {
        scale_of_pct(self.pct)
    }
}

/// `_NFUA_DPI_AWARE` = `[version, pct the window is drawn at]`. The client writes it before the
/// first map (the creation scale) and again on every scale change, so a WM that adopts the window
/// later (restart, crash) knows the scale its pixels are at. Exactly two values, the version this
/// protocol speaks and an offered pct; anything else is not aware (its size is then left alone).
pub fn decode_dpi_aware(v: &[u32]) -> Option<u16> {
    let &[version, pct] = v else { return None };
    if version != DPI_AWARE_VERSION {
        return None;
    }
    u16::try_from(pct).ok().filter(|p| ALLOWED_PCTS.contains(p))
}

/// A scale forced for this process (`NFUA_SCALE_FACTOR` / `NFUA_SCALE`): screenshot rigs and tests.
pub fn forced_env_scale() -> Option<f32> {
    ["NFUA_SCALE_FACTOR", "NFUA_SCALE"].iter().find_map(|k| {
        let v: f32 = std::env::var(k).ok()?.trim().parse().ok()?;
        (v.is_finite() && (0.5..=4.0).contains(&v)).then_some(v)
    })
}

// ------------------------------------------------------------------ client side

/// The scale of one top-level window changed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScaleChange {
    pub old: f32,
    pub new: f32,
}

/// Per-monitor scale of one top-level window. One per top-level; a shared `TextEngine` is fine (its
/// glyph cache is keyed by physical pixel size).
///
/// ```ignore
/// let scale = WindowScale::guess(&conn, screen, saved_centre);          // before create_window
/// // … create the window at `scale` …
/// let mut ws = WindowScale::attach(&conn, root, win, scale);             // before map_window
/// // event loop:
/// if let Some(ch) = ws.on_event(&conn, &ev) { relayout at ch.new; the WM's ConfigureNotify brings the size }
/// ```
#[derive(Debug, Clone)]
pub struct WindowScale {
    win: Window,
    root: Window,
    atom_scale: u32,
    atom_aware: u32,
    scale: f32,
    gen: u32,
    monitor: u32,
    /// The WM pushed a value at least once (so ConfigureNotify is not looked at).
    from_wm: bool,
    /// Root table, read at attach and again whenever a push names another generation.
    table: Option<ScaleMap>,
}

impl WindowScale {
    /// Scale to create a window at, before it exists.
    ///
    /// 1. A forced env scale when there is no root table (rigs keep their exact behaviour).
    /// 2. With a table: the monitor at `place_hint` (a restored window's centre), else the pointer's
    ///    monitor (where the WM opens unplaced windows).
    /// 3. [`crate::shm_surface::detect_scale_strict`].
    pub fn guess(conn: &RustConnection, screen: usize, place_hint: Option<(i32, i32)>) -> f32 {
        let root = conn.setup().roots[screen].root;
        let table = ScaleMap::read(conn, root);
        Self::guess_with(table.as_ref(), forced_env_scale(), place_hint, || {
            conn.query_pointer(root).ok()?.reply().ok().map(|p| (i32::from(p.root_x), i32::from(p.root_y)))
        })
        .unwrap_or_else(|| crate::shm_surface::detect_scale_strict(Some(conn), screen))
    }

    /// The pure part of [`Self::guess`]; `None` = fall back to the strict detection.
    pub fn guess_with(
        table: Option<&ScaleMap>,
        forced: Option<f32>,
        place_hint: Option<(i32, i32)>,
        pointer: impl FnOnce() -> Option<(i32, i32)>,
    ) -> Option<f32> {
        match table {
            None => forced,
            Some(t) => {
                let (x, y) = place_hint.or_else(pointer)?;
                Some(t.at_point(x, y))
            }
        }
    }

    /// Announce per-monitor awareness on `win` (before it is mapped) and start listening for the
    /// WM's push. `scale` is what the window was created at.
    pub fn attach(conn: &RustConnection, root: Window, win: Window, scale: f32) -> Self {
        let atom_aware = intern(conn, ATOM_DPI_AWARE).unwrap_or(0);
        let atom_scale = intern(conn, ATOM_WINDOW_SCALE).unwrap_or(0);
        let mask = conn
            .get_window_attributes(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(0, |a| u32::from(a.your_event_mask));
        let want = EventMask::from(mask) | EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY;
        let _ = conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().event_mask(want));
        let table = ScaleMap::read(conn, root);
        let ws = Self { win, root, atom_scale, atom_aware, scale, gen: 0, monitor: 0, from_wm: false, table };
        ws.announce(conn);
        ws
    }

    /// Without an X connection (offscreen renders, tests).
    pub fn detached(win: Window, scale: f32) -> Self {
        Self { win, root: 0, atom_scale: 0, atom_aware: 0, scale, gen: 0, monitor: 0, from_wm: false, table: None }
    }

    /// `_NFUA_DPI_AWARE = [2, pct drawn at now]`.
    fn announce(&self, conn: &impl Connection) {
        if self.atom_aware != 0 {
            let v = [DPI_AWARE_VERSION, u32::from(pct_of(f64::from(self.scale)))];
            let _ = conn.change_property32(PropMode::REPLACE, self.win, self.atom_aware, AtomEnum::CARDINAL, &v);
        }
    }

    pub fn window(&self) -> Window {
        self.win
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn monitor(&self) -> u32 {
        self.monitor
    }

    pub fn generation(&self) -> u32 {
        self.gen
    }

    /// The root table as last read (refreshed on every push of a new generation).
    pub fn table(&self) -> Option<&ScaleMap> {
        self.table.as_ref()
    }

    /// Whether the WM ever pushed a scale to this window.
    pub fn pushed(&self) -> bool {
        self.from_wm
    }

    /// `Some` when `ev` changed the window's scale. A `_NFUA_WINDOW_SCALE` PropertyNotify is
    /// authoritative. Only when the WM never pushed one (a WM that publishes the table but not the
    /// per-window value) does a synthetic ConfigureNotify whose centre lands on another monitor of
    /// the table count.
    ///
    /// On every change the window's `_NFUA_DPI_AWARE` is rewritten with the new pct: the scale its
    /// pixels are at is then on the window itself, for a WM that adopts it after a restart.
    pub fn on_event(&mut self, conn: &impl Connection, ev: &Event) -> Option<ScaleChange> {
        let ch = match ev {
            Event::PropertyNotify(p) if p.window == self.win && p.atom == self.atom_scale && self.atom_scale != 0 => {
                let v = WindowScaleValue::decode(&read_cardinals(conn, self.win, self.atom_scale, 3)?)?;
                self.from_wm = true;
                if v.gen != self.gen || self.table.is_none() {
                    // Another generation: the monitor index means something else now.
                    self.table = ScaleMap::read(conn, self.root);
                }
                self.accept(v)
            }
            Event::ConfigureNotify(c) if c.window == self.win && c.response_type & 0x80 != 0 && !self.from_wm => {
                let t = self.table.as_ref()?;
                let r = MonRect::new(c.x.into(), c.y.into(), c.width.into(), c.height.into());
                let (i, s) = t.for_rect(r);
                let v = WindowScaleValue { pct: pct_of(f64::from(s)), gen: t.gen, monitor: i as u32 };
                self.apply(v)
            }
            _ => None,
        }?;
        self.announce(conn);
        Some(ch)
    }

    /// [`Self::apply`] for a pushed value, checked against the table of its generation: a monitor
    /// index that table does not have is refused (the state stays as it is).
    pub fn accept(&mut self, v: WindowScaleValue) -> Option<ScaleChange> {
        if let Some(t) = self.table.as_ref().filter(|t| t.gen == v.gen) {
            if v.monitor as usize >= t.monitors.len() {
                return None;
            }
        }
        self.apply(v)
    }

    /// Take `v` as the current value; `Some` when the scale differs.
    pub fn apply(&mut self, v: WindowScaleValue) -> Option<ScaleChange> {
        (self.gen, self.monitor) = (v.gen, v.monitor);
        let new = v.scale();
        if (new - self.scale).abs() < 0.001 {
            return None;
        }
        let old = std::mem::replace(&mut self.scale, new);
        Some(ScaleChange { old, new })
    }

    /// Hand in a table (tests, offscreen).
    pub fn set_table(&mut self, table: Option<ScaleMap>) {
        self.table = table;
    }
}

/// Scale for an override-redirect popup (menu, dropdown, tooltip): the owner window's scale, else
/// the monitor at the anchor, else the session's.
pub fn popup_scale(owner: Option<&WindowScale>, map: Option<&ScaleMap>, anchor: (i32, i32)) -> f32 {
    owner
        .map(WindowScale::scale)
        .or_else(|| map.map(|m| m.at_point(anchor.0, anchor.1)))
        .unwrap_or_else(|| forced_env_scale().unwrap_or(1.0))
}

/// Pure multi-monitor scale resolution for a shell surface or popup anchored at `anchor`:
/// when `_NFUA_MONITOR_SCALES` (`map`) is present, delegates to [`popup_scale`] (`ScaleMap::at_point`);
/// otherwise returns `fallback` (the session / strict-detected scale).
pub fn resolve_surface_scale_with(map: Option<&ScaleMap>, anchor: (i32, i32), fallback: f32) -> f32 {
    match map {
        Some(m) => popup_scale(None, Some(m), anchor),
        None => fallback,
    }
}

/// Resolve the live per-monitor scale for a shell surface or popup opening at screen point `anchor`
/// by reading root `_NFUA_MONITOR_SCALES`. Falls back cleanly to `fallback` when no WM table exists.
pub fn resolve_surface_scale(
    conn: &RustConnection,
    screen: usize,
    anchor: (i32, i32),
    fallback: f32,
) -> f32 {
    let Some(root) = conn.setup().roots.get(screen).map(|s| s.root) else {
        return fallback;
    };
    let map = ScaleMap::read(conn, root);
    resolve_surface_scale_with(map.as_ref(), anchor, fallback)
}

/// Query the current X11 pointer coordinates on `screen`, returning `None` on error.
pub fn query_pointer_root(conn: &RustConnection, screen: usize) -> Option<(i32, i32)> {
    let root = conn.setup().roots.get(screen)?.root;
    conn.query_pointer(root)
        .ok()?
        .reply()
        .ok()
        .map(|p| (i32::from(p.root_x), i32::from(p.root_y)))
}

/// Rescale a length stored at `from` to `to` without drift: the logical value is the source of truth.
pub fn convert_len(px: i32, from: f32, to: f32) -> i32 {
    rescale_len(f64::from(px) / f64::from(from), f64::from(to))
}

#[cfg(test)]
mod tests {
    #[test]
    fn absurd_shell_scales_are_rejected_not_clamped() {
        use serde_json::json;
        for (v, want) in [
            (json!(99.0), None),
            (json!(4.0), None),
            (json!(3.5), None),
            (json!(0.0), None),
            (json!(-2.0), None),
            (json!(0.25), None),
            (json!("nan"), None),
            (json!("inf"), None),
            (json!(true), None),
            (json!(null), None),
            (json!(2.0), Some(2.0)),
            (json!(3.0), Some(3.0)),
            (json!(1.25), Some(1.25)),
            (json!("1,5"), Some(1.5)),
            (json!(0.75), Some(1.0)),
            (json!(0.5), Some(1.0)),
        ] {
            assert_eq!(shell_scale_value(&v), want, "{v}");
        }
        let mut m = Map::new();
        m.insert("scale".into(), json!(99.0));
        assert_eq!(shell_scale_of(&m).unwrap_or(1.0), 1.0, "scale 99 falls back to 100 %");
    }

    use super::*;
    use serde_json::json;

    fn two() -> ScaleMap {
        ScaleMap {
            gen: 42,
            mode: ScaleMode::Native,
            legacy_pct: 200,
            monitors: vec![
                MonitorScale { name: "HDMI-0".into(), rect: MonRect::new(0, 0, 3840, 2160), pct: 200, primary: true },
                MonitorScale { name: "DP-1".into(), rect: MonRect::new(3840, 540, 1920, 1080), pct: 100, primary: false },
            ],
        }
    }

    #[test]
    fn table_text_is_canonical_and_round_trips() {
        let m = two();
        let s = m.encode();
        assert_eq!(s, "v1 gen=42 mode=native legacy=200;HDMI-0=0,0,3840,2160,200,p;DP-1=3840,540,1920,1080,100");
        assert_eq!(ScaleMap::parse(&s), Some(m.clone()));
        let mut u = m;
        u.mode = ScaleMode::Uniform;
        u.monitors[1].pct = 200;
        assert_eq!(ScaleMap::parse(&u.encode()), Some(u));
    }

    #[test]
    fn malformed_tables_are_rejected() {
        let ok = "v1 gen=1 mode=native legacy=100;A=0,0,10,10,100";
        assert!(ScaleMap::parse(ok).is_some());
        for bad in [
            "",
            "v2 gen=1 mode=native legacy=100;A=0,0,10,10,100",
            "gen=1 mode=native legacy=100;A=0,0,10,10,100",
            "v1 gen=x mode=native legacy=100;A=0,0,10,10,100",
            "v1 gen=1 mode=stretched legacy=100;A=0,0,10,10,100",
            "v1 gen=1 mode=native legacy=110;A=0,0,10,10,100",
            "v1 gen=1 mode=native legacy=100 extra;A=0,0,10,10,100",
            "v1 gen=1 mode=native legacy=100",
            "v1 gen=1 mode=native legacy=100;A=0,0,10,10,120",
            "v1 gen=1 mode=native legacy=100;A=0,0,-10,10,100",
            "v1 gen=1 mode=native legacy=100;A=0,0,10,0,100",
            "v1 gen=1 mode=native legacy=100;A=0,0,10,10,100;A=10,0,10,10,100",
            "v1 gen=1 mode=native legacy=100;A=0,0,10,10",
            "v1 gen=1 mode=native legacy=100;A=0,0,10,10,100,q",
            "v1 gen=1 mode=native legacy=100;A=0,0,10,10,100,p,p",
            "v1 gen=1 mode=native legacy=100;=0,0,10,10,100",
            "v1 gen=1 mode=native legacy=100;A B=0,0,10,10,100",
            "v1 gen=1 mode=native legacy=100;A=0,0,10,10,100;",
        ] {
            assert_eq!(ScaleMap::parse(bad), None, "{bad:?}");
        }
        assert_eq!(ScaleMap::parse(&format!("{ok};{}", "B=0,0,1,1,100;".repeat(400))), None, "too long");
    }

    #[test]
    fn point_lookup_at_the_seam_and_in_gaps() {
        let m = two();
        assert_eq!(m.at_point(3839, 100), 2.0);
        assert_eq!(m.at_point(3840, 600), 1.0);
        // Above DP-1 (y < 540) right of HDMI-0: nearest is DP-1 (distance 1 row) vs HDMI-0 (1 col).
        assert_eq!(m.at_point(3840, 100), 2.0, "equal distance: first (primary) wins");
        assert_eq!(m.at_point(5000, 100), 1.0, "gap above the small monitor");
        assert_eq!(m.at_point(-50, -50), 2.0);
        assert_eq!(m.for_rect(MonRect::new(3500, 600, 800, 600)), (1, 1.0), "centre 3900 is on DP-1");
        assert_eq!(m.for_rect(MonRect::new(3300, 600, 800, 600)), (0, 2.0));
        assert!(m.is_mixed());
        assert_eq!(m.named_factors(), "HDMI-0=2;DP-1=1");
    }

    #[test]
    fn pct_snaps_to_offered_scales() {
        assert_eq!(pct_of(1.0), 100);
        assert_eq!(pct_of(1.3), 125);
        assert_eq!(pct_of(1.75), 175);
        assert_eq!(pct_of(2.6), 250);
        assert_eq!(pct_of(9.0), 300);
        assert_eq!(pct_of(f64::NAN), 100);
    }

    fn live(name: &str, rect: MonRect, primary: bool, output: Option<&str>, edid: Option<&str>) -> LiveMonitor {
        LiveMonitor {
            name: name.into(),
            rect,
            primary,
            output: output.map(Into::into),
            edid_key: edid.map(Into::into),
        }
    }

    #[test]
    fn resolve_prefers_edid_then_output_then_name_and_drops_phantoms() {
        let file = ScalesFile::from_map(
            json!({
                "version": 1, "mode": "native",
                "monitors": {
                    "edid:AOC-b483-000f69b5": {"scale": 2.0, "last_output": "DP-1"},
                    "output:HDMI-0": {"scale": 1.5},
                    "output:None-1": {"scale": 1.0},
                    "name:RIGHT": {"scale": 1.25},
                    "name:BAD": {"scale": 1.1},
                }
            })
            .as_object()
            .unwrap(),
        );
        assert!(!file.scales.contains_key("name:BAD"), "not an offered scale");
        let mons = [
            live("HDMI-0", MonRect::new(0, 0, 3840, 2160), true, Some("HDMI-0"), Some("edid:AOC-b483-000f69b5")),
            live("RIGHT", MonRect::new(3840, 0, 2560, 1440), false, None, None),
            live("DP-3", MonRect::new(6400, 0, 1920, 1080), false, Some("DP-3"), None),
        ];
        // HDMI-0 is not the main display here, so its own entries count.
        let mut mons = mons;
        mons[0].primary = false;
        mons[1].primary = true;
        let t = resolve(&file, &mons, 125);
        let pcts: Vec<u16> = t.monitors.iter().map(|m| m.pct).collect();
        assert_eq!(pcts, [200, 125, 125], "EDID beats output; main display = session scale; unknown → session");
        assert_eq!(t.legacy_pct, 125);
        // As the main display it has the session scale whatever the file says.
        mons[0].primary = true;
        mons[1].primary = false;
        let t = resolve(&file, &mons, 175);
        let pcts: Vec<u16> = t.monitors.iter().map(|m| m.pct).collect();
        assert_eq!(pcts, [175, 125, 175]);
        assert!(t.monitors.iter().all(|m| m.name != "None-1"), "saved but not live: never published");
        assert!(ScaleMap::parse(&t.encode()).is_some());
    }

    #[test]
    fn mirrors_share_a_scale_and_uniform_follows_the_primary() {
        let file = ScalesFile::from_map(
            json!({"mode": "native", "monitors": {"name:A": 2.0, "name:B": 1.0, "name:C": 1.25}}).as_object().unwrap(),
        );
        let mons = [
            live("A", MonRect::new(0, 0, 3840, 2160), true, None, None),
            live("B", MonRect::new(0, 0, 1920, 1080), false, None, None), // clone inside A
            live("C", MonRect::new(3840, 0, 2560, 1440), false, None, None),
        ];
        let pcts = |t: &ScaleMap| t.monitors.iter().map(|m| m.pct).collect::<Vec<_>>();
        assert_eq!(pcts(&resolve(&file, &mons, 200)), [200, 200, 125], "the clone shares the main display's");
        let mut uni = file.clone();
        uni.mode = ScaleMode::Uniform;
        let t = resolve(&uni, &mons, 200);
        assert_eq!(pcts(&t), [200, 200, 200]);
        assert!(!t.is_mixed());
        // A mirror listed before the main display still follows it.
        let mut later = vec![mons[1].clone(), mons[0].clone(), mons[2].clone()];
        later[0].primary = false;
        assert_eq!(pcts(&resolve(&file, &later, 150)), [150, 150, 125]);
    }

    #[test]
    fn duplicate_names_still_make_a_valid_table() {
        let mons = [
            live("X", MonRect::new(0, 0, 100, 100), true, None, None),
            live("X", MonRect::new(100, 0, 100, 100), false, None, None),
            live("a;b", MonRect::new(200, 0, 100, 100), false, None, None),
        ];
        let t = resolve(&ScalesFile::default(), &mons, 100);
        assert_eq!(t.monitors[1].name, "X#2");
        assert_eq!(t.monitors[2].name, "a_b");
        assert_eq!(ScaleMap::parse(&t.encode()), Some(t));
    }

    #[test]
    fn rehome_never_oscillates_at_a_seam() {
        let mons = [MonRect::new(0, 0, 3840, 2160), MonRect::new(3840, 0, 1920, 1080)];
        let scale = [2.0f64, 1.0];
        // An aware window keeps its top-left and has its logical size multiplied by the scale.
        let logical = (400.5f64, 300.5f64);
        let at = |x: i32, y: i32, i: usize| {
            MonRect::new(x, y, rescale_len(logical.0, scale[i]), rescale_len(logical.1, scale[i]))
        };
        for x in (3000..4200).step_by(7) {
            for cur in [0usize, 1] {
                let r = at(x, 100, cur);
                let next = rehome(&mons, Some(cur), r, |i| at(x, 100, i)).unwrap();
                // Applying the rule again to the result must keep it there.
                let again = rehome(&mons, Some(next), at(x, 100, next), |i| at(x, 100, i)).unwrap();
                assert_eq!(next, again, "x={x} cur={cur}");
            }
        }
        // Centre still on the current home: no change even when most of it is elsewhere.
        assert_eq!(rehome(&mons, Some(0), MonRect::new(3000, 0, 1600, 100), |_| unreachable!()), Some(0));
        // No current home yet: the centre decides.
        assert_eq!(rehome(&mons, None, MonRect::new(3900, 0, 100, 100), |_| unreachable!()), Some(1));
        // A stale index (monitor gone) is no home.
        assert_eq!(rehome(&mons[..1], Some(1), MonRect::new(10, 10, 10, 10), |_| unreachable!()), Some(0));
    }

    #[test]
    fn window_value_and_awareness_decode() {
        let v = WindowScaleValue { pct: 125, gen: 7, monitor: 1 };
        assert_eq!(WindowScaleValue::decode(&v.encode()), Some(v));
        assert_eq!(WindowScaleValue::decode(&[130, 1, 0]), None);
        assert_eq!(WindowScaleValue::decode(&[]), None);
        assert_eq!(WindowScaleValue::decode(&[200]), None, "generation and monitor are not optional");
        assert_eq!(WindowScaleValue::decode(&[200, 1]), None);
        assert_eq!(WindowScaleValue::decode(&[200, 1, 0, 9]), None, "no trailing values");
        assert_eq!(decode_dpi_aware(&[2, 150]), Some(150));
        assert_eq!(decode_dpi_aware(&[2]), None, "the pct it is drawn at is required");
        assert_eq!(decode_dpi_aware(&[2, 99]), None, "not an offered pct");
        assert_eq!(decode_dpi_aware(&[2, 150, 0]), None);
        assert_eq!(decode_dpi_aware(&[1, 200]), None, "version 1 is not per-monitor");
        assert_eq!(decode_dpi_aware(&[3, 200]), None, "a version this code does not speak");
    }

    #[test]
    fn property_replies_must_have_the_exact_wire_shape() {
        const UTF8: u32 = 300;
        let card = u32::from(AtomEnum::CARDINAL);
        assert_eq!(text_value(UTF8, 8, 0, b"v1", UTF8), Some("v1"));
        assert_eq!(text_value(u32::from(AtomEnum::STRING), 8, 0, b"v1", UTF8), None, "wrong type");
        assert_eq!(text_value(UTF8, 32, 0, b"v1v1", UTF8), None, "wrong format");
        assert_eq!(text_value(UTF8, 8, 4, b"v1", UTF8), None, "a cut-off prefix of a longer value");
        assert_eq!(text_value(UTF8, 8, 0, &[0xff, 0xfe], UTF8), None, "not UTF-8");
        let three: Vec<u8> = [200u32, 4, 1].iter().flat_map(|v| v.to_ne_bytes()).collect();
        assert_eq!(cardinals_value(card, 32, 0, &three, 3), Some(vec![200, 4, 1]));
        assert_eq!(cardinals_value(card, 32, 4, &three, 3), None, "longer than asked for");
        assert_eq!(cardinals_value(card, 32, 0, &three[..8], 3), None, "too short");
        assert_eq!(cardinals_value(card, 8, 0, &three, 3), None, "format 8");
        assert_eq!(cardinals_value(u32::from(AtomEnum::INTEGER), 32, 0, &three, 3), None, "INTEGER");
    }

    #[test]
    fn overflowing_or_out_of_range_rectangles_are_rejected() {
        for bad in [
            "v1 gen=1 mode=native legacy=100;A=2147483647,0,1,1,100",
            "v1 gen=1 mode=native legacy=100;A=0,2147483647,1,1,100",
            "v1 gen=1 mode=native legacy=100;A=0,0,2147483647,1,100",
            "v1 gen=1 mode=native legacy=100;A=-2147483648,0,10,10,100",
            "v1 gen=1 mode=native legacy=100;A=32768,0,10,10,100",
            "v1 gen=1 mode=native legacy=100;A=0,0,65536,10,100",
        ] {
            assert_eq!(ScaleMap::parse(bad), None, "{bad}");
        }
        assert!(ScaleMap::parse("v1 gen=1 mode=native legacy=100;A=-32768,32767,65535,65535,100").is_some());
        // Arithmetic on any rectangle is exact, whatever it holds (no wrap, no overflow panic).
        let huge = MonRect::new(i32::MAX, i32::MAX, i32::MAX, i32::MAX);
        assert_eq!(huge.right(), 2 * i64::from(i32::MAX));
        assert!(!huge.contains(0, 0) && huge.dist2(0, 0) > 0 && huge.dist2(i32::MIN, i32::MIN) == i64::MAX);
        assert_eq!(huge.overlap(huge), i64::from(i32::MAX) * i64::from(i32::MAX));
        assert_eq!(huge.centre(), (i32::MAX, i32::MAX));
        let mons = [MonRect::new(0, 0, 100, 100), huge];
        assert_eq!(index_at(&mons, 0, 0), Some(0));
        assert_eq!(index_at(&mons, -5, 500), Some(0), "nearest, computed without overflow");
        assert_eq!(home_of(&mons, MonRect::new(i32::MAX - 1, 0, 10, 10)), Some(0), "centre clamped, nearest wins");
    }

    #[test]
    fn rescale_never_leaves_the_x11_size_range() {
        assert_eq!(rescale_len(32_000.0, 3.0), MAX_LEN);
        assert_eq!(rescale_len(f64::INFINITY, 1.0), MAX_LEN);
        assert_eq!(rescale_len(f64::NAN, 1.0), 1);
        assert_eq!(rescale_len(-5.0, 2.0), 1);
        assert_eq!(convert_len(30_000, 1.0, 3.0), MAX_LEN);
        assert!(u16::try_from(MAX_LEN).is_ok() && i16::try_from(MAX_LEN).is_ok());
    }

    #[test]
    fn pushes_of_a_new_generation_are_checked_against_its_table() {
        let mut ws = WindowScale::detached(5, 2.0);
        let mut t = two();
        t.gen = 9;
        ws.set_table(Some(t));
        // Index 5 does not exist in generation 9: refused, nothing changes.
        assert_eq!(ws.accept(WindowScaleValue { pct: 100, gen: 9, monitor: 5 }), None);
        assert_eq!((ws.scale(), ws.generation(), ws.monitor()), (2.0, 0, 0));
        // A valid one is taken, generation and monitor with it.
        assert!(ws.accept(WindowScaleValue { pct: 100, gen: 9, monitor: 1 }).is_some());
        assert_eq!((ws.scale(), ws.generation(), ws.monitor()), (1.0, 9, 1));
        // Same pct, other generation and monitor: no relayout, but the identity is current.
        assert_eq!(ws.accept(WindowScaleValue { pct: 100, gen: 10, monitor: 0 }), None);
        assert_eq!((ws.generation(), ws.monitor()), (10, 0));
    }

    #[test]
    fn window_scale_follows_pushes_and_round_trips_without_drift() {
        let mut ws = WindowScale::detached(5, 2.0);
        assert_eq!(ws.apply(WindowScaleValue { pct: 200, gen: 1, monitor: 0 }), None);
        let ch = ws.apply(WindowScaleValue { pct: 100, gen: 2, monitor: 1 }).unwrap();
        assert_eq!((ch.old, ch.new), (2.0, 1.0));
        assert_eq!(ws.monitor(), 1);
        // 801 px at 200 % is 400.5 logical: 401 at 100 %, and back to 801.
        for px in 1..=4000 {
            for (a, b) in [(2.0f32, 1.0f32), (1.25, 2.0), (1.75, 1.5), (1.0, 1.25)] {
                let logical = f64::from(px) / f64::from(a);
                let there = rescale_len(logical, f64::from(b));
                assert_eq!(rescale_len(logical, f64::from(a)), px.max(1), "{px} {a}");
                assert!((f64::from(there) - logical * f64::from(b)).abs() <= 0.5 + 1e-9);
            }
        }
        assert_eq!(convert_len(801, 2.0, 1.0), 401);
        assert_eq!(convert_len(801, 2.0, 1.25), 501);
    }

    #[test]
    fn guess_prefers_the_table_over_env_and_env_over_detection() {
        let t = two();
        let ptr = || Some((4000, 600));
        assert_eq!(WindowScale::guess_with(Some(&t), Some(1.5), None, ptr), Some(1.0), "pointer monitor");
        assert_eq!(WindowScale::guess_with(Some(&t), None, Some((100, 100)), ptr), Some(2.0), "restored place");
        assert_eq!(WindowScale::guess_with(None, Some(1.5), None, ptr), Some(1.5), "rig without a WM");
        assert_eq!(WindowScale::guess_with(None, None, None, ptr), None);
        assert_eq!(popup_scale(None, Some(&t), (3900, 600)), 1.0);
        let owner = WindowScale::detached(1, 1.25);
        assert_eq!(popup_scale(Some(&owner), Some(&t), (10, 10)), 1.25);
    }

    #[test]
    fn shell_popup_multi_monitor_scale_selection() {
        let map = ScaleMap {
            gen: 4,
            mode: ScaleMode::Native,
            legacy_pct: 200,
            monitors: vec![
                MonitorScale { name: "DP-1".into(), rect: MonRect::new(0, 0, 3840, 2160), pct: 200, primary: true },
                MonitorScale { name: "HDMI-1".into(), rect: MonRect::new(3840, 0, 1920, 1080), pct: 100, primary: false },
                MonitorScale { name: "DP-2".into(), rect: MonRect::new(5760, 0, 2560, 1440), pct: 125, primary: false },
            ],
        };
        // Monitor 1 (4K 200%)
        assert_eq!(resolve_surface_scale_with(Some(&map), (120, 2120), 2.0), 2.0);
        // Monitor 2 (1080p 100%): Start Menu / Search / Action Center / OSD / Context Menu opening here
        assert_eq!(resolve_surface_scale_with(Some(&map), (4200, 1040), 2.0), 1.0);
        // Monitor 3 (1440p 125%)
        assert_eq!(resolve_surface_scale_with(Some(&map), (6000, 720), 2.0), 1.25);
        // Without WM table, preserves fallback session scale cleanly
        assert_eq!(resolve_surface_scale_with(None, (4200, 1040), 1.5), 1.5);
    }
}
