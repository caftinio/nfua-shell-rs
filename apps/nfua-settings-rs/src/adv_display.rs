//! Native Rust **Advanced display** reader, link-health inspector, input-lag analyzer,
//! and safe display/driver/VRR/Proton-cap controller for `nfua-settings-rs`.
//!
//! Collects all 18 display telemetry rows in parallel (~80–130 ms) with zero UI-thread
//! blocking and graceful degradation on Intel, AMD, laptop, or headless systems.
//!
//! Safety:
//! - Never launches `nvidia-smi` or `nvidia-settings` unless the NVIDIA kernel driver
//!   is actually active (`/proc/driver/nvidia/gpus` or DRM driver == `nvidia`).
//! - All mutating actions (mode change, VRR toggle, NVIDIA driver switches) are strictly
//!   gated by `backends::is_sandboxed()` (agent session, `NFUA_SETTINGS_DRY_RUN=1`, or `/tmp`
//!   config sandbox) so automated tests never touch the live display.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use nfua_common_rs::display_hz::sane_hz;
use nfua_common_rs::paths::{self, XdgKind};

use crate::backends;
use crate::display_layout::Monitor;
use crate::sys_backends;
use crate::sysdata;

pub const NO_LAG_TEXT: &str =
    "Nothing here adds input lag: compositor off, variable refresh off, the monitor's highest refresh rate.";
pub const NA_TEXT: &str = "Not available";
const BLACK_FIX: &str =
    "switch the monitor off and on, or unplug its cable and plug it in again";
const VRR_OFF_TOKEN: &str = "AllowGSYNCCompatible=Off";
const FRL_PAYLOAD_FACTOR: f64 = 0.87;

pub const ROW_SPECS: [(&str, &str); 18] = [
    ("monitor", "Monitor"),
    ("connection", "Connection"),
    ("link", "Cable & link health"),
    ("resolution", "Desktop resolution"),
    ("rate", "Refresh rate"),
    ("metamode", "X metamode"),
    ("colour", "Colour format"),
    ("colour_depth", "Bit depth & dithering"),
    ("scale", "Scale"),
    ("gsync", "Variable refresh (driver)"),
    ("vrr", "Variable refresh (monitor)"),
    ("compositor", "Compositor"),
    ("vsync", "Sync to VBlank (driver)"),
    ("flipping", "Allow Flipping (driver)"),
    ("gpu", "Graphics card"),
    ("driver", "Driver"),
    ("power", "GPU power cap"),
    ("cap", "Frame cap for games (Proton)"),
];

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Warn,
    Err,
    #[default]
    Dim,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayModeEntry {
    pub w: u32,
    pub h: u32,
    pub rate: f64,
    pub pixel_clock_mhz: f64,
    pub current: bool,
    pub preferred: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayOutput {
    pub output: String,
    pub primary: bool,
    pub connection: String,
    pub rotation: String,
    pub x: i32,
    pub y: i32,
    /// Part of the framebuffer it shows: the mode size, rotated and scaled. 0 while it is off.
    pub fb_w: u32,
    pub fb_h: u32,
    pub width_mm: u32,
    pub height_mm: u32,
    pub name: String,
    pub vrr_range: Option<(u32, u32)>,
    pub edid_bytes: Vec<u8>,
    pub props: HashMap<String, String>,
    pub modes: Vec<DisplayModeEntry>,
    pub current: Option<DisplayModeEntry>,
}

impl DisplayOutput {
    /// Distinct `(w, h)` resolutions offered by this output, largest first.
    pub fn offered_resolutions(&self, exact_rates: bool) -> Vec<(u32, u32)> {
        let mut set: HashSet<(u32, u32)> = HashSet::new();
        for m in &self.modes {
            if (exact_rates && sane_hz(m.rate)) || clean_rate(m.rate).is_some() {
                set.insert((m.w, m.h));
            }
        }
        let mut out: Vec<(u32, u32)> = set.into_iter().collect();
        out.sort_by(|a, b| {
            let pa = (a.0 as u64) * (a.1 as u64);
            let pb = (b.0 as u64) * (b.1 as u64);
            pb.cmp(&pa).then_with(|| b.0.cmp(&a.0))
        });
        out
    }

    /// Distinct refresh rates for `(w, h)`, highest first.
    pub fn offered_rates(&self, w: u32, h: u32, exact_rates: bool) -> Vec<f64> {
        let mut raw: Vec<f64> = self
            .modes
            .iter()
            .filter(|m| m.w == w && m.h == h && sane_hz(m.rate))
            .map(|m| m.rate)
            .collect();
        raw.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for r in raw {
            let val = if exact_rates {
                (r * 100.0).round() / 100.0
            } else if let Some(c) = clean_rate(r) {
                c as f64
            } else {
                continue;
            };
            let key = format!("{val:.2}");
            if seen.insert(key) {
                out.push(val);
            }
        }
        out
    }

    /// Highest refresh rate offered at the currently active resolution.
    pub fn top_rate_at_current(&self) -> Option<f64> {
        let cur = self.current.as_ref()?;
        self.modes
            .iter()
            .filter(|m| m.w == cur.w && m.h == cur.h && sane_hz(m.rate))
            .map(|m| m.rate)
            .fold(None, |acc: Option<f64>, r| {
                Some(acc.map_or(r, |prev| prev.max(r)))
            })
    }
}

#[derive(Debug, Clone, Default)]
pub struct EdidFacts {
    pub name: String,
    pub vrr_range: Option<(u32, u32)>,
    pub width_mm: u32,
    pub height_mm: u32,
    pub edid_bpc: Option<u32>,
    pub deep_color_bpc: Option<u32>,
    pub max_tmds_mhz: Option<u32>,
    pub max_frl_code: Option<u8>,
    pub dsc_supported: bool,
}

#[derive(Debug, Clone)]
pub struct LinkHealth {
    pub badge: String,
    pub tone: Tone,
    pub summary: String,
    pub dsc_active: bool,
    pub verified: bool,
    pub edid_verified: bool,
    pub permission_denied: bool,
    pub verify_detail: String,
    pub color_space: String,
    pub color_range: String,
    pub dithering: String,
    pub dither_depth: String,
    pub color_space_code: String,
    pub color_range_code: String,
    pub dither_depth_code: String,
    pub max_bpc_prop: Option<u32>,
}

impl Default for LinkHealth {
    fn default() -> Self {
        Self {
            badge: String::new(),
            tone: Tone::Dim,
            summary: String::new(),
            dsc_active: false,
            verified: false,
            edid_verified: false,
            permission_denied: false,
            verify_detail: String::new(),
            color_space: String::new(),
            color_range: String::new(),
            dithering: String::new(),
            dither_depth: String::new(),
            color_space_code: "0".into(),
            color_range_code: "0".into(),
            dither_depth_code: "0".into(),
            max_bpc_prop: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AdvDisplayRow {
    pub key: &'static str,
    pub label: &'static str,
    pub value: String,
    pub tone: Option<Tone>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct AdvancedDisplayInfo {
    pub outputs: Vec<DisplayOutput>,
    pub backend: String,
    pub nvidia_active: bool,
    pub has_nvidia_settings: bool,
    pub vrr_supported: bool,
    pub vrr_on: bool,
    pub vrr_backend: String,
    pub vrr_xrandr_prop: String,
    pub vrr_line: String,
    pub xorg_vrr_blocked: bool,
    pub compositor_on: Option<bool>,
    pub sync_to_vblank: Option<bool>,
    pub allow_flipping: Option<bool>,
    pub nv_persistence_note: String,
    pub scale_text: String,
    pub proton_cap: i64,
    pub proton_cap_file_exists: bool,
    pub link: LinkHealth,
    pub warnings: Vec<String>,
    pub lag_tone: Tone,
    pub lag_summary: String,
    pub rows: Vec<AdvDisplayRow>,
    pub collect_ms: f64,
}

#[derive(Debug, Clone, Default)]
struct NvSmiGpu {
    name: String,
    driver_version: String,
    power_limit: String,
    power_max: String,
}

#[derive(Debug, Clone, Default)]
struct GsyncReading {
    supported: bool,
    backend: String,
    on: bool,
    indicator: bool,
    permission: bool,
    xrandr_prop: String,
    line: String,
}

#[derive(Debug, Clone, Default)]
struct DrmConnector {
    connector: String,
    kind: String,
    path: PathBuf,
    edid_bytes: Vec<u8>,
    caps: EdidFacts,
}

fn sys_root(rel: &str) -> PathBuf {
    let root = env::var("NFUA_DISPLAY_DEV_ROOT")
        .or_else(|_| env::var("NFUA_SETTINGS_ROOT"))
        .or_else(|_| env::var("NFUA_GPU_ROOT"))
        .unwrap_or_default();
    if root.is_empty() {
        PathBuf::from(rel)
    } else {
        PathBuf::from(root).join(rel.trim_start_matches('/'))
    }
}

pub fn find_tool(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = fs::metadata(&cand) {
                    if (meta.permissions().mode() & 0o111) != 0 {
                        return Some(cand);
                    }
                }
            }
            #[cfg(not(unix))]
            {
                return Some(cand);
            }
        }
    }
    None
}

/// Wake-free check whether the NVIDIA proprietary kernel driver is driving a GPU right now.
pub fn nvidia_driver_present() -> bool {
    let proc_gpus = sys_root("/proc/driver/nvidia/gpus");
    if let Ok(mut rd) = fs::read_dir(&proc_gpus) {
        if rd.next().is_some() {
            return true;
        }
    }
    let drm_dir = sys_root("/sys/class/drm");
    if let Ok(rd) = fs::read_dir(&drm_dir) {
        for ent in rd.flatten() {
            let fname = ent.file_name().to_string_lossy().into_owned();
            if !fname.starts_with("card") || fname.contains('-') {
                continue;
            }
            let drv_link = ent.path().join("device/driver");
            if let Ok(target) = fs::read_link(&drv_link) {
                if target.file_name().and_then(|s| s.to_str()) == Some("nvidia") {
                    return true;
                }
            }
        }
    }
    false
}

/// Fast zero-subprocess check used by `catalog.rs` to show/hide NVIDIA-specific links.
pub fn has_nvidia_driver_and_settings() -> bool {
    nvidia_driver_present() && find_tool("nvidia-settings").is_some()
}

pub(crate) fn run_cmd_c(prog: &str, args: &[&str]) -> Option<(i32, String, String)> {
    let exe = find_tool(prog)?;
    let out = Command::new(exe)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    let rc = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    Some((rc, stdout, stderr))
}

/// Whole-number rate of a mode within 0.05 Hz, or 0.01 % of the rate on fast panels (the nvidia
/// backend reports 1000.08 Hz for a clean 1000). Corrupt rates give `None`.
pub fn clean_rate(rate: f64) -> Option<u32> {
    if !sane_hz(rate) {
        return None;
    }
    let r = rate.round();
    if r > 0.0 && (rate - r).abs() <= 0.05_f64.max(rate * 1e-4) {
        Some(r as u32)
    } else {
        None
    }
}

pub fn format_rate(rate: f64) -> String {
    let s = format!("{rate:.2}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed} Hz")
}

pub fn format_rate_2dp(rate: f64) -> String {
    format!("{rate:.2} Hz")
}

fn connection_label(output: &str) -> String {
    let raw = strip_connector_suffix(output);
    match raw.to_ascii_uppercase().as_str() {
        "HDMI" | "HDMI-A" => "HDMI".into(),
        "DP" | "DISPLAYPORT" => "DisplayPort".into(),
        "EDP" => "eDP".into(),
        "DVI" | "DVI-D" | "DVI-I" => "DVI".into(),
        "VGA" => "VGA".into(),
        "LVDS" => "LVDS".into(),
        "DSI" => "DSI".into(),
        _ => {
            if raw.is_empty() {
                output.to_string()
            } else {
                raw
            }
        }
    }
}

fn strip_connector_suffix(output: &str) -> String {
    // Handles HDMI-0, HDMI-A-1, DP-1-1, DP-0.1 (MST), eDP-1
    let mut parts: Vec<&str> = output.split('-').collect();
    while parts.len() > 1 {
        let last = *parts.last().unwrap();
        let is_num = !last.is_empty()
            && last
                .chars()
                .all(|c| c.is_ascii_digit() || c == '.');
        if is_num {
            parts.pop();
        } else {
            break;
        }
    }
    if parts.len() == 2 && parts[0].eq_ignore_ascii_case("HDMI") && parts[1].eq_ignore_ascii_case("A")
    {
        return "HDMI".into();
    }
    parts.join("-")
}

/// Decode hex string (ignoring whitespace) into raw EDID bytes.
pub fn decode_hex(hex: &str) -> Vec<u8> {
    let clean: Vec<u8> = hex
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if !clean.len().is_multiple_of(2) {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for pair in clean.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16);
        let lo = (pair[1] as char).to_digit(16);
        if let (Some(h), Some(l)) = (hi, lo) {
            out.push(((h << 4) | l) as u8);
        } else {
            return Vec::new();
        }
    }
    out
}

/// Parse EDID bytes: monitor name (`0xFC`), VRR range (`0xFD`), physical mm, base bpc,
/// HDMI 1.4/2.1 deep color, max TMDS/FRL, and DSC support.
pub fn parse_edid(raw: &[u8]) -> EdidFacts {
    let mut f = EdidFacts::default();
    if raw.len() < 128 || &raw[0..8] != b"\x00\xff\xff\xff\xff\xff\xff\x00" {
        return f;
    }
    let vid = raw[20];
    if (vid & 0x80) != 0 {
        let code = (vid >> 4) & 0x07;
        f.edid_bpc = match code {
            1 => Some(6),
            2 => Some(8),
            3 => Some(10),
            4 => Some(12),
            5 => Some(14),
            6 => Some(16),
            _ => None,
        };
    }
    if raw[21] > 0 && raw[22] > 0 {
        f.width_mm = (raw[21] as u32) * 10;
        f.height_mm = (raw[22] as u32) * 10;
    }
    for at in [54usize, 72, 90, 108] {
        let d = &raw[at..at + 18];
        if d[0] != 0 || d[1] != 0 || d[2] != 0 {
            continue;
        }
        match d[3] {
            0xFC => {
                let slice = &d[5..18];
                let end = slice.iter().position(|&b| b == b'\n').unwrap_or(slice.len());
                let name: String = slice[..end]
                    .iter()
                    .map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { ' ' })
                    .collect();
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    f.name = trimmed.to_string();
                }
            }
            0xFD => {
                let mut lo = d[5] as u32;
                let mut hi = d[6] as u32;
                if (d[4] & 0x01) != 0 {
                    lo += 255;
                }
                if (d[4] & 0x02) != 0 {
                    hi += 255;
                }
                if lo > 0 && hi >= lo {
                    f.vrr_range = Some((lo, hi));
                }
            }
            _ => {}
        }
    }
    let exts = raw[126] as usize;
    let max_blocks = raw.len() / 128;
    for e in 1..=(exts.min(max_blocks.saturating_sub(1))) {
        let block = &raw[e * 128..(e + 1) * 128];
        if block[0] != 0x02 || block[2] < 4 {
            continue;
        }
        let end = (block[2] as usize).min(127);
        let mut pos = 4usize;
        while pos < end {
            let hdr = block[pos];
            let tag = (hdr >> 5) & 0x07;
            let len = (hdr & 0x1f) as usize;
            let p_start = pos + 1;
            let p_end = (p_start + len).min(end);
            let payload = &block[p_start..p_end];
            pos = p_start + len;
            if tag == 3 && payload.len() >= 6 && payload[0..3] == [0x03, 0x0c, 0x00] {
                let dc = payload[5];
                if (dc & 0x20) != 0 {
                    f.deep_color_bpc = Some(f.deep_color_bpc.unwrap_or(0).max(12));
                } else if (dc & 0x10) != 0 {
                    f.deep_color_bpc = Some(f.deep_color_bpc.unwrap_or(0).max(10));
                }
                if payload.len() >= 7 {
                    let mhz = (payload[6] as u32) * 5;
                    if mhz > f.max_tmds_mhz.unwrap_or(0) {
                        f.max_tmds_mhz = Some(mhz);
                    }
                }
            } else if tag == 3 && payload.len() >= 5 && payload[0..3] == [0xd8, 0x5d, 0xc4] {
                let mhz = (payload[4] as u32) * 5;
                if mhz > f.max_tmds_mhz.unwrap_or(0) {
                    f.max_tmds_mhz = Some(mhz);
                }
                if payload.len() >= 7 {
                    let frl = (payload[6] >> 4) & 0x0f;
                    if frl > 0 {
                        f.max_frl_code = Some(frl);
                    }
                    if (payload[6] & 0x02) != 0 {
                        f.deep_color_bpc = Some(f.deep_color_bpc.unwrap_or(0).max(12));
                    } else if (payload[6] & 0x01) != 0 {
                        f.deep_color_bpc = Some(f.deep_color_bpc.unwrap_or(0).max(10));
                    }
                }
                if payload.len() >= 11 && (payload[10] & 0x80) != 0 {
                    f.dsc_supported = true;
                }
            }
        }
    }
    f
}

fn parse_geom_token(tok: &str) -> Option<(u32, u32, i32, i32)> {
    let (wh, xy) = tok.split_once('+')?;
    let (w_s, h_s) = wh.split_once('x')?;
    let (x_s, y_s) = xy.split_once('+')?;
    Some((
        w_s.parse().ok()?,
        h_s.parse().ok()?,
        x_s.parse().ok()?,
        y_s.parse().ok()?,
    ))
}

fn parse_mm_dims(rest: &str) -> (u32, u32) {
    let toks: Vec<&str> = rest.split_whitespace().collect();
    for i in 0..toks.len().saturating_sub(2) {
        if toks[i + 1] == "x" {
            if let (Some(ws), Some(hs)) = (toks[i].strip_suffix("mm"), toks[i + 2].strip_suffix("mm")) {
                if let (Ok(w), Ok(h)) = (ws.parse::<u32>(), hs.parse::<u32>()) {
                    return (w, h);
                }
            }
        }
    }
    (0, 0)
}

fn parse_rotation(rest: &str) -> String {
    let toks: Vec<&str> = rest.split_whitespace().collect();
    for (i, t) in toks.iter().enumerate() {
        if matches!(*t, "normal" | "left" | "inverted" | "right") {
            if let Some(next) = toks.get(i + 1) {
                if next.starts_with('(') {
                    return (*t).to_string();
                }
            }
        }
    }
    "normal".into()
}

/// Parse `xrandr --verbose` (or `--verbose --current`) into sorted connected `DisplayOutput`s.
pub fn parse_xrandr(text: &str) -> Vec<DisplayOutput> {
    let mut outs: Vec<(DisplayOutput, String)> = Vec::new();
    let mut cur_idx: Option<usize> = None;
    let mut in_edid = false;
    let mut pending_mode: Option<(DisplayModeEntry, bool)> = None;

    for line in text.lines() {
        // Connector header line starts at column 0 (not whitespace, not "Screen ")
        if !line.starts_with(char::is_whitespace) && !line.starts_with("Screen ") {
            let mut it = line.splitn(3, ' ');
            let out_name = it.next().unwrap_or("");
            let status = it.next().unwrap_or("");
            let rest = it.next().unwrap_or("");
            if status == "connected" || status == "disconnected" {
                in_edid = false;
                pending_mode = None;
                if status == "connected" {
                    let (primary, after_pri) = if let Some(r) = rest.strip_prefix("primary") {
                        (true, r.trim_start())
                    } else {
                        (false, rest)
                    };
                    let mut x = 0;
                    let mut y = 0;
                    let (mut fb_w, mut fb_h) = (0, 0);
                    if let Some(first_tok) = after_pri.split_whitespace().next() {
                        if let Some((gw, gh, gx, gy)) = parse_geom_token(first_tok) {
                            (fb_w, fb_h) = (gw, gh);
                            x = gx;
                            y = gy;
                        }
                    }
                    let (width_mm, height_mm) = parse_mm_dims(after_pri);
                    let rotation = parse_rotation(after_pri);
                    let disp = DisplayOutput {
                        output: out_name.to_string(),
                        primary,
                        connection: connection_label(out_name),
                        rotation,
                        x,
                        y,
                        fb_w,
                        fb_h,
                        width_mm,
                        height_mm,
                        name: String::new(),
                        vrr_range: None,
                        edid_bytes: Vec::new(),
                        props: HashMap::new(),
                        modes: Vec::new(),
                        current: None,
                    };
                    outs.push((disp, String::new()));
                    cur_idx = Some(outs.len() - 1);
                } else {
                    cur_idx = None;
                }
                continue;
            }
        }

        let Some(idx) = cur_idx else { continue };

        if line.starts_with("\tEDID:") {
            in_edid = true;
            continue;
        }
        if in_edid {
            if line.starts_with("\t\t") {
                let hex_part = line.trim();
                if !hex_part.is_empty() && hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
                    outs[idx].1.push_str(hex_part);
                    continue;
                }
            }
            in_edid = false;
        }

        // Output properties (tab-indented)
        if pending_mode.is_none() {
            if let Some(trimmed) = line.strip_prefix('\t') {
                if !trimmed.starts_with('\t') {
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let k = k.trim();
                        if matches!(
                            k,
                            "max bpc"
                                | "Colorspace"
                                | "Broadcast RGB"
                                | "vrr_capable"
                                | "VariableRefresh"
                        ) {
                            outs[idx]
                                .0
                                .props
                                .insert(k.to_string(), v.trim().to_string());
                            continue;
                        }
                    }
                }
            }
        }

        // Mode header: "  3840x2160 (0x1bf) 1380.420MHz +HSync -VSync *current +preferred"
        if line.starts_with("  ") && !line.starts_with("   ") {
            let trimmed = line.trim();
            let toks: Vec<&str> = trimmed.split_whitespace().collect();
            if toks.len() >= 3 && toks[1].starts_with("(0x") {
                let (size_tok, interlaced) = if let Some(s) = toks[0].strip_suffix('i') {
                    (s, true)
                } else {
                    (toks[0], false)
                };
                if let Some((ws, hs)) = size_tok.split_once('x') {
                    if let (Ok(w), Ok(h)) = (ws.parse::<u32>(), hs.parse::<u32>()) {
                        let pclk = toks[2]
                            .strip_suffix("MHz")
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        let current = trimmed.contains("*current");
                        let preferred = trimmed.contains("+preferred");
                        pending_mode = Some((
                            DisplayModeEntry {
                                w,
                                h,
                                rate: 0.0,
                                pixel_clock_mhz: pclk,
                                current,
                                preferred,
                            },
                            interlaced,
                        ));
                        continue;
                    }
                }
            }
        }

        // Vertical timing line: "        v: height 2160 start ... clock 144.00Hz"
        if let Some((mut m, interlaced)) = pending_mode.clone() {
            let trimmed = line.trim();
            if trimmed.starts_with("v:") {
                if let Some(pos) = trimmed.rfind("clock ") {
                    let after = trimmed[pos + 6..].trim();
                    if let Some(hz_s) = after.strip_suffix("Hz") {
                        if let Ok(rate) = hz_s.trim().parse::<f64>() {
                            m.rate = rate;
                            if !interlaced {
                                outs[idx].0.modes.push(m);
                            }
                            pending_mode = None;
                        }
                    }
                }
            }
        }
    }

    let mut result: Vec<DisplayOutput> = outs
        .into_iter()
        .map(|(mut o, edid_hex)| {
            let raw = decode_hex(&edid_hex);
            let facts = parse_edid(&raw);
            o.name = facts.name;
            o.vrr_range = facts.vrr_range;
            if o.width_mm == 0 && facts.width_mm > 0 {
                o.width_mm = facts.width_mm;
                o.height_mm = facts.height_mm;
            }
            o.edid_bytes = raw;
            o.current = o.modes.iter().find(|m| m.current).cloned();
            o
        })
        .collect();

    result.sort_by_key(|o| (o.current.is_none(), !o.primary));
    result
}

/// Parse batched `nvidia-settings -q A -q B ...` output (non-terse) into `{attr_name: value}`.
/// Handles multi-line values like `CurrentMetaMode` cleanly.
pub fn parse_nv_settings_batch(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut cur_key: Option<String> = None;
    let mut cur_val = String::new();

    let flush = |k: &mut Option<String>, v: &mut String, map: &mut HashMap<String, String>| {
        if let Some(key) = k.take() {
            let cleaned = v.trim().trim_end_matches('.').trim().to_string();
            if !cleaned.is_empty() && !cleaned.contains("ERROR") {
                map.insert(key, cleaned);
            }
            v.clear();
        }
    };

    for line in text.lines() {
        if let Some(after) = line.strip_prefix("  Attribute '") {
            flush(&mut cur_key, &mut cur_val, &mut map);
            if let Some((name, rest)) = after.split_once('\'') {
                if let Some((_target, val)) = rest.split_once("):") {
                    cur_key = Some(name.to_string());
                    cur_val = val.trim().to_string();
                }
            }
        } else if line.starts_with("  ") && !line.starts_with("    ") && cur_key.is_some() {
            // Continuation line of a wrapped attribute value (e.g. CurrentMetaMode)
            let cont = line.trim();
            if !cont.is_empty() {
                if !cur_val.is_empty() {
                    cur_val.push(' ');
                }
                cur_val.push_str(cont);
            }
        } else if line.trim().is_empty() || line.starts_with("    ") {
            flush(&mut cur_key, &mut cur_val, &mut map);
        }
    }
    flush(&mut cur_key, &mut cur_val, &mut map);
    map
}

fn query_nv_settings_batch(primary_output: Option<&str>) -> HashMap<String, String> {
    if !nvidia_driver_present() {
        return HashMap::new();
    }
    let mut owned_args: Vec<String> = vec![
        "-q".into(),
        "CurrentMetaMode".into(),
        "-q".into(),
        "SyncToVBlank".into(),
        "-q".into(),
        "AllowFlipping".into(),
        "-q".into(),
        "NvidiaDriverVersion".into(),
        "-q".into(),
        "AllowGSYNC".into(),
        "-q".into(),
        "AllowGSYNCCompatible".into(),
        "-q".into(),
        "AllowVRR".into(),
    ];
    if let Some(out) = primary_output {
        for attr in [
            "CurrentColorSpace",
            "CurrentColorRange",
            "CurrentBitDepth", // newer drivers only; the others skip it
            "ColorRange",
            "Dithering",
            "CurrentDitheringDepth",
            "DisplayVRREnabled",
        ] {
            owned_args.push("-q".into());
            owned_args.push(format!("[dpy:{out}]/{attr}"));
        }
    }
    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    match run_cmd_c("nvidia-settings", &arg_refs) {
        Some((_rc, stdout, _stderr)) if !stdout.trim().is_empty() => parse_nv_settings_batch(&stdout),
        _ => HashMap::new(),
    }
}

fn query_nvidia_smi() -> Vec<NvSmiGpu> {
    // A sleeping (RTD3) hybrid-laptop card is never woken up just to be shown.
    if !nvidia_driver_present() || crate::gpu_tuning::all_nvidia_suspended() {
        return Vec::new();
    }
    let Some((0, stdout, _)) = run_cmd_c(
        "nvidia-smi",
        &[
            "--query-gpu=pci.bus_id,name,driver_version,power.limit,power.default_limit,power.max_limit",
            "--format=csv,noheader",
        ],
    ) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
        if parts.len() == 6 {
            rows.push(NvSmiGpu {
                name: parts[1].to_string(),
                driver_version: parts[2].to_string(),
                power_limit: format_watts(parts[3]),
                power_max: format_watts(parts[5]),
            });
        }
    }
    rows
}

fn format_watts(raw: &str) -> String {
    let tok = raw.split_whitespace().next().unwrap_or("");
    if let Ok(v) = tok.parse::<f64>() {
        if v > 0.0 {
            return format!("{} W", v.round() as u32);
        }
    }
    String::new()
}

/// Check whether `/etc/X11/xorg.conf.d/*no-gsync*` actively sets `AllowGSYNCCompatible=Off`.
pub fn xorg_vrr_blocked() -> bool {
    let dir = sys_root("/etc/X11/xorg.conf.d");
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if !name.contains("no-gsync") {
            continue;
        }
        if let Ok(txt) = fs::read_to_string(ent.path()) {
            for line in txt.lines() {
                let code = line.split('#').next().unwrap_or("").trim();
                if code.to_ascii_lowercase().contains("allowgsynccompatible=off") {
                    return true;
                }
            }
        }
    }
    false
}

fn parse_gsync_status_text(stdout: &str) -> Option<GsyncReading> {
    let first = stdout.lines().next().unwrap_or("").trim();
    let lower = first.to_ascii_lowercase();
    let idx = lower.find("g-sync:")?;
    let after = lower[idx + 7..].trim_start();
    let state_word = after.split_whitespace().next()?;
    let on = state_word == "on";
    let indicator = lower
        .find("indicator:")
        .and_then(|i| lower[i + 10..].split_whitespace().next())
        .is_some_and(|w| w == "on");
    let permission = lower
        .find("permission:")
        .and_then(|i| lower[i + 11..].split_whitespace().next())
        .is_some_and(|w| w == "yes");
    Some(GsyncReading {
        supported: true,
        backend: "gsync".into(),
        on,
        indicator,
        permission,
        xrandr_prop: String::new(),
        line: first.to_string(),
    })
}

fn query_gsync_tool() -> Option<GsyncReading> {
    if !nvidia_driver_present() || find_tool("gsync").is_none() {
        return None;
    }
    let (0, stdout, _) = run_cmd_c("gsync", &["status"])? else {
        return None;
    };
    parse_gsync_status_text(&stdout)
}

fn resolve_vrr_reading(
    gsync_tool: Option<GsyncReading>,
    nv: &HashMap<String, String>,
    outputs: &[DisplayOutput],
    backend: &str,
) -> GsyncReading {
    if backend == "nvidia" {
        if let Some(g) = gsync_tool {
            return g;
        }
        let g = nv.get("AllowGSYNC").map(String::as_str);
        let c = nv.get("AllowGSYNCCompatible").map(String::as_str);
        if g.is_some() || c.is_some() {
            let on = match (g, c) {
                (Some(gv), Some(cv)) => gv == "1" && cv == "1",
                (Some(gv), None) => gv == "1",
                (None, Some(cv)) => cv == "1",
                _ => false,
            };
            return GsyncReading {
                supported: true,
                backend: "nvidia".into(),
                on,
                indicator: false,
                permission: true,
                xrandr_prop: String::new(),
                line: format!("Variable refresh: {} (driver)", if on { "on" } else { "off" }),
            };
        }
        if let Some(v) = nv.get("AllowVRR") {
            let on = v == "1";
            return GsyncReading {
                supported: true,
                backend: "nvidia".into(),
                on,
                indicator: false,
                permission: true,
                xrandr_prop: String::new(),
                line: format!("Variable refresh: {} (driver)", if on { "on" } else { "off" }),
            };
        }
    }
    for o in outputs {
        let cap = o.props.get("vrr_capable").map(String::as_str);
        let vr = o.props.get("VariableRefresh").map(String::as_str);
        if cap == Some("1") || (cap.is_none() && vr.is_some()) {
            let prop = if vr.is_some() {
                "VariableRefresh"
            } else {
                "vrr_capable"
            };
            let raw = o.props.get(prop).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
            let on = matches!(raw.as_str(), "1" | "true" | "on");
            return GsyncReading {
                supported: true,
                backend: "xrandr".into(),
                on,
                indicator: false,
                permission: true,
                xrandr_prop: prop.into(),
                line: format!("{}: {}={}", o.output, prop, if on { "1" } else { "0" }),
            };
        }
    }
    GsyncReading::default()
}

fn query_xfconf(channel: &str, prop: &str) -> Option<String> {
    sys_backends::xfconf_get(channel, prop).filter(|v| !v.is_empty())
}

/// `(compositor on, GTK scale)`. Both come from the old desktop's store only while that is in use;
/// otherwise the first comes from X and nothing is asked.
fn query_desktop_settings(
    wm: &sys_backends::WmInfo,
    xfconf_in_use: bool,
    query: impl Fn(&str, &str) -> Option<String>,
) -> (Option<bool>, Option<String>) {
    let composited = if wm.is_own() || !xfconf_in_use {
        Some(wm.composited)
    } else {
        query("xfwm4", "/general/use_compositing").map(|v| v == "true")
    };
    let gdk_scale = if xfconf_in_use { query("xsettings", "/Gdk/WindowScalingFactor") } else { None };
    (composited, gdk_scale)
}

/// Rounded refresh rate of the primary monitor (the first active one without a primary).
pub fn primary_refresh_hz() -> Option<i64> {
    let (0, out, _) = run_cmd_c("xrandr", &["--verbose", "--current"])? else {
        return None;
    };
    refresh_hz_of(&parse_xrandr(&out))
}

fn refresh_hz_of(outputs: &[DisplayOutput]) -> Option<i64> {
    let rate = outputs.iter().find_map(|o| o.current.as_ref())?.rate;
    (rate >= 1.0).then(|| rate.round() as i64)
}

fn read_scale_summary(gdk_scaling: Option<&str>) -> String {
    let shell_scale = nfua_common_rs::monitor_scale::read_shell_scale();

    let qt_env = env::var("QT_SCREEN_SCALE_FACTORS")
        .ok()
        .and_then(|v| parse_qt_scale_factor(&v))
        .or_else(read_xsessionrc_qt_scale);

    let gdk_num = gdk_scaling.and_then(|s| s.parse::<f64>().ok()).filter(|&v| v >= 1.0);
    let effective = qt_env.or(shell_scale).or(gdk_num);

    let Some(eff) = effective else {
        return NA_TEXT.into();
    };
    let eff_pct = (eff * 100.0).round() as i32;
    let mut parts = vec![format!("{eff_pct}%")];
    if let Some(sh) = shell_scale {
        if (sh - eff).abs() > 0.01 {
            let sh_pct = (sh * 100.0).round() as i32;
            parts.push(format!("{sh_pct}% from next sign-in"));
        }
    }
    let mut details = Vec::new();
    if let Some(sh) = shell_scale {
        let sh_s = if (sh - sh.round()).abs() < 0.01 {
            format!("{sh:.1}")
        } else {
            let t = format!("{sh:.2}");
            t.trim_end_matches('0').trim_end_matches('.').to_string()
        };
        details.push(format!("shell scale {sh_s}"));
    }
    if let Some(g) = gdk_scaling {
        if !g.is_empty() {
            details.push(format!("GDK {g}"));
        }
    }
    if let Some(q) = qt_env {
        let qs = format!("{q:.2}");
        let qs = qs.trim_end_matches('0').trim_end_matches('.');
        details.push(format!("Qt {qs}"));
    }
    if !details.is_empty() {
        parts.push(details.join(", "));
    }
    parts.join(" · ")
}

fn parse_qt_scale_factor(raw: &str) -> Option<f64> {
    let first = raw.split(';').next()?.trim();
    let num = first.split('=').next_back()?.trim();
    num.parse::<f64>().ok().filter(|&v| v > 0.2 && v <= 4.0)
}

fn read_xsessionrc_qt_scale() -> Option<f64> {
    let home = env::var("HOME").ok()?;
    let txt = fs::read_to_string(PathBuf::from(home).join(".xsessionrc")).ok()?;
    for line in txt.lines() {
        if let Some(idx) = line.find("QT_SCREEN_SCALE_FACTORS=") {
            let rest = line[idx + 24..].trim().trim_matches('"').trim_matches('\'');
            let tok = rest.split_whitespace().next().unwrap_or("");
            if let Some(v) = parse_qt_scale_factor(tok) {
                return Some(v);
            }
        }
    }
    None
}

fn drm_connector_kind(name: &str) -> &'static str {
    let low = name.to_ascii_lowercase();
    if low.contains("hdmi") {
        "hdmi"
    } else if low.contains("dp") {
        "dp"
    } else {
        "other"
    }
}

fn scan_drm_connectors() -> Vec<DrmConnector> {
    let dir = sys_root("/sys/class/drm");
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    let mut out = Vec::new();
    for path in entries {
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.starts_with("card") {
            continue;
        }
        let Some((_card, conn)) = fname.split_once('-') else {
            continue;
        };
        let status = fs::read_to_string(path.join("status")).unwrap_or_default();
        if status.trim() != "connected" {
            continue;
        }
        let edid_bytes = fs::read(path.join("edid")).unwrap_or_default();
        let caps = parse_edid(&edid_bytes);
        out.push(DrmConnector {
            connector: conn.to_string(),
            kind: drm_connector_kind(conn).to_string(),
            path,
            edid_bytes,
            caps,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Strictly read-only HDMI SCDC (I2C_RDWR 0x0707) & DisplayPort DPCD probes
// ---------------------------------------------------------------------------

const I2C_SLAVE: libc::c_ulong = 0x0703;
const I2C_RDWR: libc::c_ulong = 0x0707;
const I2C_SMBUS: libc::c_ulong = 0x0720;
const I2C_SMBUS_READ: u8 = 1;
const I2C_SMBUS_BYTE_DATA: u32 = 2;
const I2C_M_RD: u16 = 0x0001;
const EDID_I2C_ADDR: u16 = 0x50;
const SCDC_I2C_ADDR: u16 = 0x54;

#[repr(C)]
union I2cSmbusData {
    byte: u8,
    word: u16,
    block: [u8; 34],
}

#[repr(C)]
struct I2cSmbusIoctlData {
    read_write: u8,
    command: u8,
    size: u32,
    data: *mut I2cSmbusData,
}

#[repr(C)]
struct I2cMsg {
    addr: u16,
    flags: u16,
    len: u16,
    buf: *mut u8,
}

#[repr(C)]
struct I2cRdwrIoctlData {
    msgs: *mut I2cMsg,
    nmsgs: u32,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct ScdcReading {
    pub frl_code: Option<u8>,
    pub frl_name: String,
    pub frl_gbps: f64,
    pub lane_locks: Option<bool>,
    pub ced_total: u32,
    pub rsfec_errors: Option<u32>,
    pub error_total: u32,
}

#[derive(Debug, Clone, Default)]
pub struct DpcdReading {
    pub link_rate: String,
    pub link_gbps_per_lane: f64,
    pub lanes: u8,
    pub dsc_enabled: Option<bool>,
    pub symbol_errors: u32,
}

pub fn parse_scdc_bytes(regs: &HashMap<u8, u8>) -> Option<ScdcReading> {
    if regs.is_empty() {
        return None;
    }
    let frl_code = regs.get(&0x31).map(|&b| b & 0x0f);
    let (frl_name, frl_gbps) = match frl_code {
        Some(c) => {
            let (n, g) = frl_rate_info(c);
            (n.to_string(), g)
        }
        None => (String::new(), 0.0),
    };
    let lane_locks = regs.get(&0x40).map(|&r40| {
        let lanes_needed = if frl_code.is_some_and(|c| c >= 3) { 4 } else { 3 };
        (0..lanes_needed).all(|i| (r40 & (1 << (1 + i))) != 0)
    });
    let mut ced_total = 0u32;
    for (lo_r, hi_r) in [(0x50u8, 0x51u8), (0x52, 0x53), (0x54, 0x55), (0x57, 0x58)] {
        if let (Some(&lo), Some(&hi)) = (regs.get(&lo_r), regs.get(&hi_r)) {
            if (hi & 0x80) != 0 {
                ced_total += (((hi & 0x7f) as u32) << 8) | (lo as u32);
            }
        }
    }
    let rsfec_errors = match (regs.get(&0x59), regs.get(&0x5a)) {
        (Some(&lo), Some(&hi)) if (hi & 0x80) != 0 => {
            Some((((hi & 0x7f) as u32) << 8) | (lo as u32))
        }
        _ => None,
    };
    Some(ScdcReading {
        frl_code,
        frl_name,
        frl_gbps,
        lane_locks,
        ced_total,
        rsfec_errors,
        error_total: ced_total + rsfec_errors.unwrap_or(0),
    })
}

pub fn parse_dpcd_bytes(link_bytes: &[u8], dsc_byte: &[u8], err_bytes: &[u8]) -> DpcdReading {
    let mut out = DpcdReading::default();
    if link_bytes.len() >= 2 {
        let code = link_bytes[0];
        let lanes = link_bytes[1] & 0x1f;
        let (name, gbps) = match code {
            0x06 => ("RBR (1.62 Gbps/lane)", 1.62),
            0x0a => ("HBR (2.70 Gbps/lane)", 2.70),
            0x14 => ("HBR2 (5.40 Gbps/lane)", 5.40),
            0x1e => ("HBR3 (8.10 Gbps/lane)", 8.10),
            0x01 => ("UHBR10 (10.0 Gbps/lane)", 10.0),
            0x04 => ("UHBR13.5 (13.5 Gbps/lane)", 13.5),
            0x02 => ("UHBR20 (20.0 Gbps/lane)", 20.0),
            _ => ("Unknown", 0.0),
        };
        out.link_rate = if name == "Unknown" {
            format!("0x{code:02x}")
        } else {
            name.to_string()
        };
        out.link_gbps_per_lane = gbps;
        out.lanes = lanes;
    }
    if let Some(&b) = dsc_byte.first() {
        out.dsc_enabled = Some((b & 0x01) != 0);
    }
    if err_bytes.len() >= 8 {
        let mut tot = 0u32;
        for i in 0..4 {
            let lo = err_bytes[i * 2];
            let hi = err_bytes[i * 2 + 1];
            if (hi & 0x80) != 0 {
                tot += (((hi & 0x7f) as u32) << 8) | (lo as u32);
            }
        }
        out.symbol_errors = tot;
    }
    out
}

fn i2c_rdwr_read(fd: libc::c_int, addr: u16, reg: u8, nbytes: usize) -> Result<Vec<u8>, i32> {
    let mut wbuf = [reg];
    let mut rbuf = vec![0u8; nbytes];
    let mut msgs = [
        I2cMsg {
            addr,
            flags: 0,
            len: 1,
            buf: wbuf.as_mut_ptr(),
        },
        I2cMsg {
            addr,
            flags: I2C_M_RD,
            len: nbytes as u16,
            buf: rbuf.as_mut_ptr(),
        },
    ];
    let mut data = I2cRdwrIoctlData {
        msgs: msgs.as_mut_ptr(),
        nmsgs: 2,
    };
    let rc = unsafe { libc::ioctl(fd, I2C_RDWR as _, &mut data as *mut I2cRdwrIoctlData) };
    if rc < 0 {
        let err = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        return Err(err);
    }
    Ok(rbuf)
}

fn i2c_smbus_read_byte(fd: libc::c_int, addr: u16, reg: u8) -> Result<u8, i32> {
    let rc_slave = unsafe { libc::ioctl(fd, I2C_SLAVE as _, addr as libc::c_ulong) };
    if rc_slave < 0 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO));
    }
    let mut smbus_val = I2cSmbusData { byte: 0 };
    let mut args = I2cSmbusIoctlData {
        read_write: I2C_SMBUS_READ,
        command: reg,
        size: I2C_SMBUS_BYTE_DATA,
        data: &mut smbus_val as *mut I2cSmbusData,
    };
    let rc = unsafe { libc::ioctl(fd, I2C_SMBUS as _, &mut args as *mut I2cSmbusIoctlData) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO));
    }
    Ok(unsafe { smbus_val.byte })
}

fn read_scdc_fd(fd: libc::c_int) -> Result<Option<ScdcReading>, i32> {
    // Try combined I2C_RDWR first; on NVIDIA GPU I2C bridges SCDC (0x54) often rejects
    // combined I2C_RDWR transactions while single-byte SMBus reads (I2C_SMBUS_BYTE_DATA) succeed.
    let (ver_byte, use_smbus) = match i2c_rdwr_read(fd, SCDC_I2C_ADDR, 0x01, 1) {
        Ok(v) => (v.first().copied(), false),
        Err(rdwr_err) => match i2c_smbus_read_byte(fd, SCDC_I2C_ADDR, 0x01) {
            Ok(b) => (Some(b), true),
            Err(_) => return Err(rdwr_err),
        },
    };
    if ver_byte != Some(0x01) {
        return Ok(None);
    }
    let mut regs = HashMap::new();
    regs.insert(0x01u8, 0x01u8);
    if use_smbus {
        for reg in [0x31u8, 0x40, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x57, 0x58, 0x59, 0x5a] {
            if let Ok(b) = i2c_smbus_read_byte(fd, SCDC_I2C_ADDR, reg) {
                regs.insert(reg, b);
            }
        }
    } else {
        for (start, len) in [(0x31u8, 1usize), (0x40, 1), (0x50, 8), (0x58, 3)] {
            if let Ok(block) = i2c_rdwr_read(fd, SCDC_I2C_ADDR, start, len) {
                for (off, b) in block.into_iter().enumerate() {
                    regs.insert(start.wrapping_add(off as u8), b);
                }
            }
        }
    }
    Ok(parse_scdc_bytes(&regs))
}

fn open_dev_node(path: &Path, rdwr: bool) -> Result<libc::c_int, i32> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return Err(libc::EINVAL);
    };
    let flags = if rdwr {
        libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC
    } else {
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC
    };
    let fd = unsafe { libc::open(cpath.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO));
    }
    Ok(fd)
}

#[derive(Debug, Clone, Default)]
struct ScdcProbe {
    reading: Option<ScdcReading>,
    permission_denied: bool,
    detail: String,
    /// The I2C bus that answered with this monitor's EDID although its SCDC registers did not.
    edid_bus: Option<String>,
}

impl ScdcProbe {
    fn read(reading: ScdcReading, detail: String) -> Self {
        Self { reading: Some(reading), detail, ..Default::default() }
    }
}

/// Strictly connector-bound HDMI SCDC probe:
/// 1. `<conn>/scdc` sysfs fixture (if present)
/// 2. `<conn>/ddc/i2c-dev/i2c-*`
/// 3. GPU-PCI `<conn>/device/device/i2c-*` matched by EDID 0x50 bytes (NVIDIA DRM)
///
/// Never globs arbitrary `/dev/i2c-*` buses!
fn probe_connector_scdc(dc: &DrmConnector) -> ScdcProbe {
    if let Ok(raw) = fs::read(dc.path.join("scdc")) {
        if !raw.is_empty() {
            let mut regs = HashMap::new();
            for (i, b) in raw.into_iter().enumerate() {
                if i <= 255 {
                    regs.insert(i as u8, b);
                }
            }
            if let Some(scdc) = parse_scdc_bytes(&regs) {
                return ScdcProbe::read(scdc, "sysfs scdc".into());
            }
        }
    }

    let mut perm_denied = false;

    // Step 1: connector-bound <conn>/ddc/i2c-dev/i2c-*
    if let Ok(rd) = fs::read_dir(dc.path.join("ddc/i2c-dev")) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("i2c-"))
            .collect();
        names.sort();
        for bus in names {
            let dev = sys_root(&format!("/dev/{bus}"));
            if !dev.exists() {
                continue;
            }
            match open_dev_node(&dev, true) {
                Ok(fd) => {
                    let res = read_scdc_fd(fd);
                    unsafe { libc::close(fd); }
                    if let Ok(Some(scdc)) = res {
                        return ScdcProbe::read(scdc, format!("/dev/{bus}"));
                    }
                }
                Err(e) if e == libc::EACCES || e == libc::EPERM => perm_denied = true,
                Err(_) => {}
            }
        }
    }

    // Step 2: GPU-PCI <conn>/device/device/i2c-* matched by EDID 0x50 bytes
    if dc.edid_bytes.len() >= 16 && dc.edid_bytes[..8] == [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00] {
        let pci_dir = dc.path.join("device/device");
        if let Ok(rd) = fs::read_dir(&pci_dir) {
            let mut buses: Vec<(u32, String)> = Vec::new();
            for ent in rd.flatten() {
                let nm = ent.file_name().to_string_lossy().into_owned();
                if let Some(rest) = nm.strip_prefix("i2c-") {
                    if let Ok(num) = rest.parse::<u32>() {
                        let bname = fs::read_to_string(ent.path().join("name"))
                            .unwrap_or_default()
                            .to_ascii_lowercase();
                        if !bname.is_empty()
                            && bname.contains("smbus")
                            && !["nvidia", "amd", "intel", "drm", "hdmi", "dp"]
                                .iter()
                                .any(|k| bname.contains(k))
                        {
                            continue;
                        }
                        buses.push((num, nm));
                    }
                }
            }
            buses.sort_by_key(|(n, _)| *n);
            let nbytes = if dc.edid_bytes.len() >= 128 { 128 } else { 16 };
            for (_num, bus) in buses {
                let dev = sys_root(&format!("/dev/{bus}"));
                if !dev.exists() {
                    continue;
                }
                match open_dev_node(&dev, true) {
                    Ok(fd) => {
                        let got = i2c_rdwr_read(fd, EDID_I2C_ADDR, 0x00, nbytes)
                            .or_else(|_| i2c_rdwr_read(fd, EDID_I2C_ADDR, 0x00, 16));
                        let matched = got
                            .as_ref()
                            .is_ok_and(|g| !g.is_empty() && dc.edid_bytes.starts_with(g));
                        let scdc_res = if matched { read_scdc_fd(fd) } else { Ok(None) };
                        unsafe { libc::close(fd); }
                        if matched {
                            if let Ok(Some(scdc)) = scdc_res {
                                return ScdcProbe::read(scdc, format!("/dev/{bus} (EDID matched)"));
                            }
                            return ScdcProbe {
                                detail: "Display link verified from monitor EDID (live HDMI cable register telemetry isn't exposed by this GPU driver).".into(),
                                edid_bus: Some(format!("/dev/{bus}")),
                                ..Default::default()
                            };
                        }
                    }
                    Err(e) if e == libc::EACCES || e == libc::EPERM => perm_denied = true,
                    Err(_) => {}
                }
            }
        }
    }

    if perm_denied {
        return ScdcProbe {
            permission_denied: true,
            detail: "Permission denied on connector DDC /dev/i2c-* (add user to the 'i2c' group and re-login to verify HDMI SCDC)".into(),
            ..Default::default()
        };
    }
    ScdcProbe {
        detail: "Live HDMI cable register telemetry isn't exposed on this connector.".into(),
        ..Default::default()
    }
}

/// Strictly connector-bound DisplayPort DPCD probe via `<conn>/drm_dp_aux*` (`O_RDONLY | O_NONBLOCK`).
fn probe_connector_dpcd(dc: &DrmConnector) -> (Option<DpcdReading>, bool, String) {
    if let Ok(raw) = fs::read(dc.path.join("dpcd")) {
        if raw.len() >= 0x218 {
            return (
                Some(parse_dpcd_bytes(&raw[0x100..0x102], &raw[0x160..0x161], &raw[0x210..0x218])),
                false,
                "sysfs dpcd".into(),
            );
        }
    }
    let mut perm_denied = false;
    if let Ok(rd) = fs::read_dir(&dc.path) {
        let mut auxes: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("drm_dp_aux"))
            .collect();
        auxes.sort();
        for aux in auxes {
            let dev = sys_root(&format!("/dev/{aux}"));
            if !dev.exists() {
                continue;
            }
            match open_dev_node(&dev, false) {
                Ok(fd) => {
                    let pread = |addr: i64, n: usize| -> Option<Vec<u8>> {
                        let mut buf = vec![0u8; n];
                        let got = unsafe {
                            libc::pread(fd, buf.as_mut_ptr().cast(), n, addr as libc::off_t)
                        };
                        if got > 0 {
                            buf.truncate(got as usize);
                            Some(buf)
                        } else {
                            None
                        }
                    };
                    let lb = pread(0x00100, 2);
                    let db = pread(0x00160, 1).unwrap_or_default();
                    let eb = pread(0x00210, 8).unwrap_or_default();
                    unsafe { libc::close(fd); }
                    if let Some(link_b) = lb {
                        return (
                            Some(parse_dpcd_bytes(&link_b, &db, &eb)),
                            false,
                            format!("/dev/{aux}"),
                        );
                    }
                }
                Err(e) if e == libc::EACCES || e == libc::EPERM => perm_denied = true,
                Err(_) => {}
            }
        }
    }
    if perm_denied {
        return (
            None,
            true,
            "Permission denied on /dev/drm_dp_aux* (requires read access to verify live DPCD registers)".into(),
        );
    }
    (None, false, "DPCD AUX channel unavailable on this connector".into())
}

fn frl_rate_info(code: u8) -> (&'static str, f64) {
    match code {
        0 => ("TMDS (no FRL)", 0.0),
        1 => ("FRL 9 Gbps (3x3)", 9.0),
        2 => ("FRL 18 Gbps (3x6)", 18.0),
        3 => ("FRL 24 Gbps (4x6)", 24.0),
        4 => ("FRL 32 Gbps (4x8)", 32.0),
        5 => ("FRL 40 Gbps (4x10)", 40.0),
        6 => ("FRL 48 Gbps (4x12)", 48.0),
        _ => ("FRL", 0.0),
    }
}

/// What the graphics driver and X report about the running signal.
struct DriverLink<'a> {
    mode: &'a DisplayModeEntry,
    /// Largest data rate the signal can have in its possible bit depths.
    stream_gbps: f64,
    format: String,
}

/// Verify an HDMI link without its SCDC registers: the monitor answered on `bus`, the NVIDIA driver
/// reports the same running mode as X, and the uncompressed signal fits what the EDID allows.
/// `None` when any of this is missing or the signal only fits with compression.
fn verify_by_driver(
    bus: &str,
    nv: &HashMap<String, String>,
    caps: &EdidFacts,
    link: &DriverLink<'_>,
) -> Option<String> {
    let m = link.mode;
    let metamode = nv.get("CurrentMetaMode")?;
    let size = format!("{}x{}", m.w, m.h);
    let same_mode = metamode
        .split([' ', ',', '{', '}', '='])
        .any(|t| t == size || t.strip_prefix(&size).is_some_and(|rest| rest.starts_with(['_', '+'])));
    let known = |key: &str| nv.get(key).is_some_and(|v| !v.is_empty());
    if !same_mode || !known("CurrentColorSpace") || !(known("CurrentColorRange") || known("ColorRange")) {
        return None;
    }
    // The bandwidth is only as sure as the pixel clock X reports.
    if m.pixel_clock_mhz <= 0.0 {
        return None;
    }
    let tmds = caps.max_tmds_mhz.map_or(0.0, |mhz| f64::from(mhz) * 0.024);
    let frl = caps.max_frl_code.map_or(0.0, |c| frl_rate_info(c).1 * FRL_PAYLOAD_FACTOR);
    let signal = if link.stream_gbps <= tmds {
        "TMDS/uncompressed"
    } else if link.stream_gbps <= frl {
        "FRL/uncompressed"
    } else {
        return None;
    };
    let res = match (m.w, m.h) {
        (7680, 4320) => "8K".to_string(),
        (3840, 2160) => "4K".to_string(),
        (2560, 1440) => "1440p".to_string(),
        (1920, 1080) => "1080p".to_string(),
        _ => size,
    };
    Some(format!(
        "Verified via EDID ({bus}) + NVIDIA active link ({res} {}, {}, {signal})",
        format_rate(m.rate),
        link.format
    ))
}

/// The driver was told at boot to send 8-bit colour over HDMI.
fn hdmi_deep_color_off() -> bool {
    fs::read_to_string(sys_root("/proc/cmdline"))
        .is_ok_and(|c| c.split_whitespace().any(|t| t.replace('-', "_") == "nvidia_modeset.hdmi_deepcolor=0"))
}

fn inspect_link(
    outputs: &[DisplayOutput],
    nv: &HashMap<String, String>,
    drm_conns: &[DrmConnector],
    deep_color_off: bool,
    probe_scdc: impl Fn(&DrmConnector) -> ScdcProbe,
) -> LinkHealth {
    let primary_out = outputs
        .iter()
        .find(|o| o.current.is_some())
        .or_else(|| outputs.first());
    let out_name = primary_out.map(|o| o.output.as_str()).unwrap_or("");
    let out_mon = primary_out.map(|o| o.name.as_str()).unwrap_or("");

    let matched_drm = if drm_conns.is_empty() {
        None
    } else if out_name.is_empty() {
        drm_conns.first()
    } else {
        drm_conns
            .iter()
            .find(|c| c.connector.eq_ignore_ascii_case(out_name))
            .or_else(|| {
                let kind = drm_connector_kind(out_name);
                let same: Vec<&DrmConnector> =
                    drm_conns.iter().filter(|c| c.kind == kind).collect();
                if !out_mon.is_empty() {
                    if let Some(by_name) = same.iter().find(|c| c.caps.name == out_mon) {
                        return Some(*by_name);
                    }
                }
                same.into_iter().next()
            })
            .or_else(|| drm_conns.first())
    };

    let caps = if let Some(dc) = matched_drm {
        dc.caps.clone()
    } else if let Some(po) = primary_out {
        parse_edid(&po.edid_bytes)
    } else {
        EdidFacts::default()
    };

    let cur = primary_out.and_then(|o| o.current.as_ref());
    let empty_props = HashMap::new();
    let out_props = primary_out.map(|o| &o.props).unwrap_or(&empty_props);

    let nv_cs = nv.get("CurrentColorSpace").map(String::as_str).unwrap_or("");
    let mut color_space = match nv_cs {
        "0" => "RGB",
        "1" => "YCbCr 4:2:2",
        "2" => "YCbCr 4:4:4",
        "3" => "YCbCr 4:2:0",
        _ => "",
    }
    .to_string();
    if color_space.is_empty() {
        if let Some(cs) = out_props.get("Colorspace") {
            if cs != "Default" {
                color_space = cs.clone();
            }
        }
    }

    let nv_cr = nv.get("ColorRange").map(String::as_str).unwrap_or("");
    let mut color_range = match nv_cr {
        "0" => "Full range",
        "1" => "Limited range",
        _ => "",
    }
    .to_string();
    if color_range.is_empty() {
        if let Some(br) = out_props.get("Broadcast RGB") {
            if br != "Automatic" {
                color_range = br.clone();
            }
        }
    }

    // NVIDIA NVCtrl Dithering: 0 = Auto, 1 = Enabled/On, 2 = Disabled/Off
    let nv_dith = nv.get("Dithering").map(String::as_str).unwrap_or("");
    let dithering = match nv_dith {
        "0" => "Auto",
        "1" => "On",
        "2" => "Off",
        _ => "",
    }
    .to_string();

    let nv_dd = nv
        .get("CurrentDitheringDepth")
        .map(String::as_str)
        .unwrap_or("");
    let max_bpc_prop = out_props
        .get("max bpc")
        .and_then(|s| s.trim().parse::<u32>().ok());

    let (bpc, bpc_auto, dither_depth) = if let Some(b) = max_bpc_prop {
        (b, false, format!("{b} bpc (max)"))
    } else if let Some(b) = nv.get("CurrentBitDepth").and_then(|v| v.parse::<u32>().ok()).filter(|b| (6..=16).contains(b)) {
        (b, false, format!("{b} bpc"))
    } else if deep_color_off && drm_connector_kind(out_name) == "hdmi" {
        (8, false, "8 bpc (HDMI deep colour off)".to_string())
    } else if matches!(nv_dd, "1" | "2" | "3") {
        let (b, label) = match nv_dd {
            "1" => (6, "6 bpc"),
            "2" => (8, "8 bpc"),
            _ => (10, "10 bpc"),
        };
        (b, false, label.to_string())
    } else if let Some(eb) = caps.edid_bpc {
        let label = if nv_dd == "0" {
            "Auto (8/10 bpc)".to_string()
        } else {
            format!("{eb} bpc (EDID)")
        };
        (eb, nv_dd == "0", label)
    } else {
        let auto = nv_dd == "0" || caps.deep_color_bpc.is_some_and(|b| b >= 10);
        let label = if nv_dd == "0" {
            "Auto (8/10 bpc)".to_string()
        } else {
            String::new()
        };
        (8, auto, label)
    };

    let (raw_gbps, raw_gbps_10) = if let Some(c) = cur {
        let chroma = match nv_cs {
            "1" => 2.0,
            "3" => 1.5,
            _ => 3.0,
        };
        let g = if c.pixel_clock_mhz > 0.0 {
            (c.pixel_clock_mhz * (bpc as f64) * chroma) / 1000.0
        } else {
            ((c.w as f64) * (c.h as f64) * c.rate * (bpc as f64) * chroma * 1.15) / 1e9
        };
        let g10 = if bpc_auto && bpc < 10 {
            if c.pixel_clock_mhz > 0.0 {
                (c.pixel_clock_mhz * 10.0 * chroma) / 1000.0
            } else {
                ((c.w as f64) * (c.h as f64) * c.rate * 10.0 * chroma * 1.15) / 1e9
            }
        } else {
            g
        };
        (Some(g), Some(g10))
    } else {
        (None, None)
    };

    let mut dsc_active = false;
    let mut dsc_likely = false;
    let mut unverified_link = false;
    let mut verified = false;
    let mut edid_verified = false;
    let mut permission_denied = false;
    let mut verify_detail = String::new();
    let mut hw_link_desc = String::new();

    // Strictly connector-bound hardware link verification (HDMI SCDC or DisplayPort DPCD)
    if let Some(dc) = matched_drm {
        if dc.kind == "hdmi" {
            let probe = probe_scdc(dc);
            permission_denied = probe.permission_denied;
            verify_detail = probe.detail;
            if probe.edid_bus.is_some() {
                edid_verified = true;
            }
            if let (Some(bus), Some(c), Some(g)) = (&probe.edid_bus, cur, raw_gbps) {
                let bits = if bpc_auto && bpc < 10 { format!("{bpc}–10") } else { bpc.to_string() };
                let facts = DriverLink {
                    mode: c,
                    stream_gbps: g.max(raw_gbps_10.unwrap_or(g)),
                    format: format!("{bits}-bit {color_space}"),
                };
                if let Some(desc) = verify_by_driver(bus, nv, &caps, &facts) {
                    verified = true;
                    verify_detail = format!(
                        "{desc}. Live HDMI cable register telemetry isn't exposed by this GPU driver."
                    );
                    hw_link_desc = desc;
                }
            }
            if let Some(scdc) = probe.reading {
                verified = true;
                let lock_str = match scdc.lane_locks {
                    Some(true) => "all lanes locked",
                    Some(false) => "lane lock incomplete",
                    None => "SCDC active",
                };
                let err_str = if scdc.error_total == 0 {
                    "0 errors".to_string()
                } else {
                    format!("{} errors", scdc.error_total)
                };
                if scdc.frl_code.is_some_and(|c| c > 0) && scdc.frl_gbps > 0.0 {
                    let frl_cap = scdc.frl_gbps * FRL_PAYLOAD_FACTOR;
                    if raw_gbps.is_some_and(|g| g > frl_cap) {
                        dsc_active = true;
                    }
                    hw_link_desc = format!("Verified · HDMI 2.1 {} ({lock_str}, {err_str})", scdc.frl_name);
                } else {
                    hw_link_desc = format!("Verified · HDMI {} ({lock_str}, {err_str})", scdc.frl_name);
                }
            }
        } else if dc.kind == "dp" {
            let (dpcd_opt, perm, detail) = probe_connector_dpcd(dc);
            permission_denied = perm;
            verify_detail = detail;
            if let Some(dpcd) = dpcd_opt {
                verified = true;
                if dpcd.dsc_enabled == Some(true) {
                    dsc_active = true;
                }
                let err_str = if dpcd.symbol_errors == 0 {
                    "0 errors".to_string()
                } else {
                    format!("{} symbol errors", dpcd.symbol_errors)
                };
                hw_link_desc = format!(
                    "Verified · DisplayPort {} × {} ({err_str})",
                    dpcd.link_rate, dpcd.lanes
                );
            }
        }
    }

    if !verified {
        if let Some(g) = raw_gbps {
            let g10 = raw_gbps_10.unwrap_or(g);
            if let Some(frl_code) = caps.max_frl_code {
                let (_name, frl_gbps) = frl_rate_info(frl_code);
                if frl_gbps > 0.0 {
                    let frl_cap = frl_gbps * FRL_PAYLOAD_FACTOR;
                    if g > frl_cap {
                        dsc_active = true;
                    } else if bpc_auto && g10 > frl_cap {
                        dsc_likely = true;
                        dsc_active = true;
                    } else if g.max(g10) >= frl_cap * 0.70 || g.max(g10) > 14.4 {
                        unverified_link = true;
                    }
                }
            } else if let Some(tmds_mhz) = caps.max_tmds_mhz {
                let tmds_cap = (tmds_mhz as f64) * 0.024;
                if g > tmds_cap * 1.02 {
                    dsc_active = true;
                } else if g >= tmds_cap * 0.85 {
                    unverified_link = true;
                }
            }
        }
    }

    let (badge, tone) = if primary_out.is_none() && matched_drm.is_none() {
        ("", Tone::Dim)
    } else if dsc_likely {
        ("DSC Likely", Tone::Warn)
    } else if dsc_active {
        ("DSC Active", Tone::Warn)
    } else if verified {
        ("Verified", Tone::Ok)
    } else if unverified_link {
        ("Unverified Link", Tone::Warn)
    } else {
        ("Uncompressed", Tone::Ok)
    };

    let conn_name = matched_drm
        .map(|d| d.connector.as_str())
        .filter(|s| !s.is_empty())
        .or(if out_name.is_empty() { None } else { Some(out_name) })
        .unwrap_or("Unknown");

    let mut desc_parts = Vec::new();
    if !hw_link_desc.is_empty() {
        desc_parts.push(hw_link_desc);
    } else if let Some(frl_code) = caps.max_frl_code {
        let (fname, _) = frl_rate_info(frl_code);
        desc_parts.push(format!("HDMI 2.1 {fname} (EDID max)"));
    } else if let Some(tmds_mhz) = caps.max_tmds_mhz {
        desc_parts.push(format!("HDMI TMDS (EDID max {tmds_mhz} MHz)"));
    } else if drm_connector_kind(conn_name) == "dp" {
        desc_parts.push("DisplayPort".into());
    }
    if let Some(g) = raw_gbps {
        let g10 = raw_gbps_10.unwrap_or(g);
        if bpc_auto && (g10 - g).abs() > 0.1 {
            desc_parts.push(format!("{g:.1}–{g10:.1} Gbps stream (8–10 bpc)"));
        } else {
            desc_parts.push(format!("{g:.1} Gbps stream ({bpc} bpc)"));
        }
    }

    let mut sum_parts = vec![conn_name.to_string()];
    sum_parts.extend(desc_parts);
    let summary = sum_parts.join(" · ");

    LinkHealth {
        badge: badge.to_string(),
        tone,
        summary,
        dsc_active,
        verified,
        edid_verified,
        permission_denied,
        verify_detail,
        color_space,
        color_range,
        dithering,
        dither_depth,
        color_space_code: if nv_cs.is_empty() { "0".into() } else { nv_cs.to_string() },
        color_range_code: if nv_cr.is_empty() { "0".into() } else { nv_cr.to_string() },
        dither_depth_code: if nv_dd.is_empty() { "0".into() } else { nv_dd.to_string() },
        max_bpc_prop,
    }
}

fn detect_kernel_gpu_driver() -> (String, String) {
    let drm_dir = sys_root("/sys/class/drm");
    let Ok(rd) = fs::read_dir(drm_dir) else {
        return (String::new(), String::new());
    };
    let mut cards: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("card") && !n.contains('-'))
        })
        .collect();
    cards.sort();
    let mut fallback = String::new();
    let mut boot_drv = String::new();
    let mut power_text = String::new();
    for card in &cards {
        let drv = fs::read_link(card.join("device/driver"))
            .ok()
            .and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        if drv.is_empty() {
            continue;
        }
        let is_boot = fs::read_to_string(card.join("device/boot_vga"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        if is_boot && boot_drv.is_empty() {
            boot_drv = drv.clone();
        }
        if fallback.is_empty() {
            fallback = drv.clone();
        }
        // Check AMD/DRM hwmon power cap if available
        if power_text.is_empty() {
            if let Ok(hwmons) = fs::read_dir(card.join("device/hwmon")) {
                for hm in hwmons.flatten() {
                    let cap_uw = fs::read_to_string(hm.path().join("power1_cap"))
                        .ok()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&v| v > 0);
                    let max_uw = fs::read_to_string(hm.path().join("power1_cap_max"))
                        .ok()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&v| v > 0);
                    if let Some(c) = cap_uw {
                        let cw = (c + 500_000) / 1_000_000;
                        if let Some(m) = max_uw {
                            let mw = (m + 500_000) / 1_000_000;
                            power_text = if mw != cw {
                                format!("{cw} W · card max {mw} W")
                            } else {
                                format!("{cw} W")
                            };
                        } else {
                            power_text = format!("{cw} W");
                        }
                    }
                }
            }
        }
    }
    let drv = if !boot_drv.is_empty() {
        boot_drv
    } else {
        fallback
    };
    if drv.is_empty() {
        return (String::new(), power_text);
    }
    let ver = fs::read_to_string(sys_root(&format!("/sys/module/{drv}/version")))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let full = if ver.is_empty() {
        drv
    } else {
        format!("{drv} {ver}")
    };
    (full, power_text)
}

fn nv_rc_loaded_at_login() -> bool {
    let user_auto = paths::xdg_base(XdgKind::Config)
        .join("autostart")
        .join("nvidia-settings-autostart.desktop");
    let sys_auto = PathBuf::from("/etc/xdg/autostart/nvidia-settings-autostart.desktop");
    for p in [user_auto, sys_auto] {
        let Ok(txt) = fs::read_to_string(&p) else {
            continue;
        };
        for line in txt.lines() {
            let t = line.trim();
            if t.eq_ignore_ascii_case("Hidden=true") {
                return false;
            }
            if let Some(exec) = t.strip_prefix("Exec=") {
                return exec.contains("--load-config-only");
            }
        }
        return false;
    }
    false
}

/// Path to `~/.config/environment.d/proton-fps-limit.conf`.
pub fn proton_cap_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("environment.d")
        .join("proton-fps-limit.conf")
}

/// Read `(dxvk_fps, vkd3d_fps, file_exists)` from `proton-fps-limit.conf`.
pub fn read_proton_cap_at(path: &Path) -> (Option<i64>, Option<i64>, bool) {
    let Ok(txt) = fs::read_to_string(path) else {
        return (None, None, false);
    };
    let mut dxvk = None;
    let mut vkd3d = None;
    for line in txt.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(v) = t.strip_prefix("DXVK_FRAME_RATE=") {
            dxvk = v.trim().parse::<i64>().ok();
        } else if let Some(v) = t.strip_prefix("VKD3D_FRAME_RATE=") {
            vkd3d = v.trim().parse::<i64>().ok();
        }
    }
    (dxvk, vkd3d, true)
}

/// Highest frame cap the pickers accept: the corrupt-input ceiling, not a product limit.
pub const MAX_FPS_CAP: i64 = nfua_common_rs::display_hz::MAX_SANE_HZ as i64;

/// Atomically write `DXVK_FRAME_RATE` and `VKD3D_FRAME_RATE` to `path`, preserving all other lines.
/// Valid values: `0` (no cap) or `30..=MAX_FPS_CAP`.
pub fn write_proton_cap_at(path: &Path, fps: i64) -> Result<(), String> {
    if !(fps == 0 || (30..=MAX_FPS_CAP).contains(&fps)) {
        return Err("A frame cap must be 0 (no cap) or between 30 and 100000 fps.".into());
    }
    let existing = fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    for var in ["DXVK_FRAME_RATE", "VKD3D_FRAME_RATE"] {
        let prefix = format!("{var}=");
        let replacement = format!("{var}={fps}");
        if let Some(slot) = lines.iter_mut().find(|l| l.trim_start().starts_with(&prefix)) {
            *slot = replacement;
        } else {
            lines.push(replacement);
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("could not create directory: {e}"))?;
    }
    let tmp = path.with_extension("conf.tmp");
    let content = format!("{}\n", lines.join("\n"));
    fs::write(&tmp, content).map_err(|e| format!("could not write temporary file: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| format!("could not save frame cap file: {e}"))?;
    Ok(())
}

/// Write Proton frame cap to `~/.config/environment.d/proton-fps-limit.conf`.
/// Refuses writes to the real home config during automation (agent session) unless sandboxed in `/tmp`.
pub fn write_proton_cap(fps: i64) -> Result<(), String> {
    let p = proton_cap_path();
    let in_tmp = p.starts_with("/tmp");
    if !in_tmp && backends::is_sandboxed() {
        return Err("Dry-run: blocked writing Proton frame cap outside test sandbox.".into());
    }
    write_proton_cap_at(&p, fps)
}

/// Compute all input-lag warnings and the banner summary/tone.
pub fn analyze_input_lag(
    outputs: &[DisplayOutput],
    compositor_on: Option<bool>,
    vrr_supported: bool,
    vrr_on: bool,
    sync_to_vblank: Option<bool>,
    allow_flipping: Option<bool>,
) -> (Vec<String>, Tone, String) {
    let mut warnings = Vec::new();
    if compositor_on == Some(true) {
        warnings.push("The window compositor is on: every frame waits for compositing (extra input lag).".into());
    }
    if vrr_supported && vrr_on {
        warnings.push("Variable refresh rate is on: can add latency or flicker on some panels.".into());
    }
    if let Some(o) = outputs.first() {
        if let Some(ref cur) = o.current {
            if let Some(best) = o.top_rate_at_current() {
                if cur.rate < best - 0.5 {
                    warnings.push(format!(
                        "Refresh rate is {} while the monitor offers {} at {} × {}.",
                        format_rate(cur.rate),
                        format_rate(best),
                        cur.w,
                        cur.h
                    ));
                }
            }
        } else {
            warnings.push(format!(
                "The monitor has no active mode (black screen): {BLACK_FIX}."
            ));
        }
    }
    if sync_to_vblank == Some(true) {
        warnings.push("Sync to VBlank is on: OpenGL apps deferring to the driver wait for vertical blank.".into());
    }
    if allow_flipping == Some(false) {
        warnings.push("Allow Flipping is off: full-screen OpenGL frames are copied instead of page-flipped.".into());
    }

    if !warnings.is_empty() {
        let joined = warnings
            .iter()
            .map(|w| format!("⚠  {w}"))
            .collect::<Vec<_>>()
            .join("\n");
        (warnings, Tone::Warn, joined)
    } else if compositor_on.is_some() && !outputs.is_empty() {
        (warnings, Tone::Ok, NO_LAG_TEXT.to_string())
    } else {
        (
            warnings,
            Tone::Dim,
            "Not everything could be read: see the lines below.".to_string(),
        )
    }
}

/// Assemble all 18 rows + summary from parsed raw inputs (pure function, easy to unit-test).
#[allow(clippy::too_many_arguments)]
fn build_info(
    outputs: Vec<DisplayOutput>,
    nv: HashMap<String, String>,
    nv_gpus: Vec<NvSmiGpu>,
    gsync_tool: Option<GsyncReading>,
    compositor_on: Option<bool>,
    gdk_scale: Option<String>,
    xorg_blocked: bool,
    drm_conns: Vec<DrmConnector>,
    nvidia_active: bool,
    has_nvidia_settings: bool,
    kernel_drv: String,
    drm_power: String,
    hw_gpu_name: String,
    proton_raw: (Option<i64>, Option<i64>, bool),
    collect_ms: f64,
) -> AdvancedDisplayInfo {
    let has_meta = nv.get("CurrentMetaMode").is_some_and(|s| !s.is_empty());
    let backend = if nvidia_active && has_meta {
        "nvidia".to_string()
    } else {
        "xrandr".to_string()
    };

    let vrr = resolve_vrr_reading(gsync_tool, &nv, &outputs, &backend);
    let link = inspect_link(&outputs, &nv, &drm_conns, hdmi_deep_color_off(), probe_connector_scdc);

    let sync_to_vblank = nv.get("SyncToVBlank").map(|v| v == "1");
    let allow_flipping = nv.get("AllowFlipping").map(|v| v == "1");
    let scale_text = read_scale_summary(gdk_scale.as_deref());

    let (dxvk_cap, vkd3d_cap, cap_exists) = proton_raw;
    let proton_cap = match (dxvk_cap, vkd3d_cap) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => 0,
    };

    let (warnings, lag_tone, lag_summary) = analyze_input_lag(
        &outputs,
        compositor_on,
        vrr.supported,
        vrr.on,
        sync_to_vblank,
        allow_flipping,
    );

    let mut row_vals: BTreeMap<&'static str, (String, Option<Tone>)> = BTreeMap::new();
    for (k, _) in ROW_SPECS {
        row_vals.insert(k, (NA_TEXT.to_string(), None));
    }

    if let Some(o) = outputs.first() {
        let size_s = if o.width_mm > 0 && o.height_mm > 0 {
            format!(" ({} × {} mm)", o.width_mm, o.height_mm)
        } else {
            String::new()
        };
        let mon_base = if !o.name.is_empty() {
            o.name.clone()
        } else if let Some(dc) = drm_conns.first().filter(|c| !c.caps.name.is_empty()) {
            dc.caps.name.clone()
        } else {
            "(no name in EDID)".into()
        };
        let mut mon_text = format!("{mon_base}{size_s}");
        if outputs.len() > 1 {
            let others: Vec<String> = outputs[1..]
                .iter()
                .map(|x| {
                    if !x.name.is_empty() {
                        x.name.clone()
                    } else {
                        x.output.clone()
                    }
                })
                .collect();
            mon_text.push_str(&format!(" · also connected: {}", others.join(", ")));
        }
        row_vals.insert("monitor", (mon_text, None));
        row_vals.insert("connection", (format!("{} ({})", o.connection, o.output), None));

        if let Some(ref cur) = o.current {
            row_vals.insert("resolution", (format!("{} × {}", cur.w, cur.h), None));
            let best = o.top_rate_at_current();
            let (rate_str, rate_tone) = if let Some(b) = best {
                if cur.rate >= b - 0.5 {
                    (
                        format!("{} · the monitor's highest here", format_rate_2dp(cur.rate)),
                        Some(Tone::Ok),
                    )
                } else {
                    (
                        format!(
                            "{} · the monitor offers {}",
                            format_rate_2dp(cur.rate),
                            format_rate_2dp(b)
                        ),
                        Some(Tone::Warn),
                    )
                }
            } else {
                (format_rate_2dp(cur.rate), None)
            };
            row_vals.insert("rate", (rate_str, rate_tone));
        } else {
            let black = format!("No mode in force (black screen): {BLACK_FIX}");
            row_vals.insert("resolution", (black.clone(), Some(Tone::Err)));
            row_vals.insert("rate", (black, Some(Tone::Err)));
        }

        if let Some((lo, hi)) = o.vrr_range {
            let mut vrr_mon = format!("{lo} to {hi} Hz (from EDID)");
            let meta = nv.get("CurrentMetaMode").map(String::as_str).unwrap_or("");
            if meta.contains(VRR_OFF_TOKEN) {
                vrr_mon.push_str(if xorg_blocked {
                    " · blocked in X configuration (xorg.conf.d)"
                } else {
                    " · disabled in X metamode"
                });
            } else if xorg_blocked && !vrr.on {
                vrr_mon.push_str(" · blocked in X configuration (xorg.conf.d)");
            } else if nv.get("DisplayVRREnabled").map(String::as_str) == Some("1") {
                vrr_mon.push_str(" · active now");
            }
            row_vals.insert("vrr", (vrr_mon, None));
        } else {
            row_vals.insert(
                "vrr",
                ("Monitor reports no variable refresh range".into(), None),
            );
        }
    } else {
        row_vals.insert("monitor", ("No monitor detected".into(), Some(Tone::Dim)));
    }

    if !link.badge.is_empty() {
        row_vals.insert(
            "link",
            (format!("{} · {}", link.badge, link.summary), Some(link.tone)),
        );
    }

    if let Some(meta) = nv.get("CurrentMetaMode") {
        let trimmed = meta
            .split_once("::")
            .map(|(_, rhs)| rhs.trim())
            .unwrap_or(meta.trim());
        row_vals.insert("metamode", (trimmed.to_string(), None));
    }

    // Colour format
    {
        let mut bits = Vec::new();
        if !link.color_space.is_empty() {
            bits.push(link.color_space.clone());
        }
        if !link.color_range.is_empty() {
            bits.push(link.color_range.clone());
        }
        if !link.dithering.is_empty() {
            bits.push(format!("dithering {}", link.dithering.to_ascii_lowercase()));
        }
        if !bits.is_empty() {
            row_vals.insert("colour", (bits.join(", "), None));
        }
    }

    // Bit depth & dithering
    {
        let mut bits = Vec::new();
        if !link.dither_depth.is_empty() {
            bits.push(link.dither_depth.clone());
        }
        if !link.dithering.is_empty() {
            bits.push(format!("Dithering: {}", link.dithering));
        }
        if !bits.is_empty() {
            row_vals.insert("colour_depth", (bits.join(" · "), None));
        }
    }

    row_vals.insert("scale", (scale_text.clone(), None));

    // Variable refresh (driver)
    if vrr.supported {
        let txt = if vrr.backend == "gsync" {
            format!(
                "{} · indicator {}, permission {}",
                if vrr.on { "On" } else { "Off" },
                if vrr.indicator { "on" } else { "off" },
                if vrr.permission { "given" } else { "not given" }
            )
        } else {
            if vrr.on { "On" } else { "Off" }.to_string()
        };
        row_vals.insert("gsync", (txt, Some(if vrr.on { Tone::Warn } else { Tone::Ok })));
    }

    if let Some(c) = compositor_on {
        row_vals.insert(
            "compositor",
            (
                if c { "On" } else { "Off" }.to_string(),
                Some(if c { Tone::Warn } else { Tone::Ok }),
            ),
        );
    }

    if let Some(v) = sync_to_vblank {
        row_vals.insert(
            "vsync",
            (
                if v { "On" } else { "Off" }.to_string(),
                Some(if v { Tone::Warn } else { Tone::Ok }),
            ),
        );
    }
    if let Some(v) = allow_flipping {
        row_vals.insert(
            "flipping",
            (
                if v { "On" } else { "Off" }.to_string(),
                Some(if v { Tone::Ok } else { Tone::Warn }),
            ),
        );
    }

    // Graphics card, driver, power cap
    if let Some(primary_nv) = nv_gpus.first() {
        let mut gpu_txt = primary_nv.name.clone();
        if nv_gpus.len() > 1 {
            let others: Vec<&str> = nv_gpus[1..].iter().map(|g| g.name.as_str()).collect();
            gpu_txt.push_str(&format!(" · also: {}", others.join(", ")));
        }
        row_vals.insert("gpu", (gpu_txt, None));
        let drv_txt = if !primary_nv.driver_version.is_empty() {
            format!("nvidia {}", primary_nv.driver_version)
        } else if let Some(ver) = nv.get("NvidiaDriverVersion") {
            format!("nvidia {ver}")
        } else if !kernel_drv.is_empty() {
            kernel_drv.clone()
        } else {
            "nvidia".into()
        };
        row_vals.insert("driver", (drv_txt, None));
        if !primary_nv.power_limit.is_empty() {
            let pwr = if !primary_nv.power_max.is_empty()
                && primary_nv.power_max != primary_nv.power_limit
            {
                format!("{} · card max {}", primary_nv.power_limit, primary_nv.power_max)
            } else {
                primary_nv.power_limit.clone()
            };
            row_vals.insert("power", (pwr, None));
        }
    } else {
        if !hw_gpu_name.is_empty() {
            row_vals.insert("gpu", (hw_gpu_name, None));
        }
        if let Some(ver) = nv.get("NvidiaDriverVersion") {
            row_vals.insert("driver", (format!("nvidia {ver}"), None));
        } else if !kernel_drv.is_empty() {
            row_vals.insert("driver", (kernel_drv, None));
        }
        if !drm_power.is_empty() {
            row_vals.insert("power", (drm_power, None));
        }
    }

    // Proton frame cap
    let cap_text = if cap_exists {
        let mut vals = Vec::new();
        if let Some(a) = dxvk_cap {
            vals.push(a);
        }
        if let Some(b) = vkd3d_cap {
            if !vals.contains(&b) {
                vals.push(b);
            }
        }
        if vals.is_empty() || (vals.len() == 1 && vals[0] == 0) {
            "None (0 fps) · ~/.config/environment.d/proton-fps-limit.conf".into()
        } else if vals.len() == 1 {
            format!(
                "{} fps · ~/.config/environment.d/proton-fps-limit.conf",
                vals[0]
            )
        } else {
            format!(
                "{} fps (DXVK/VKD3D differ) · ~/.config/environment.d/proton-fps-limit.conf",
                vals[0]
            )
        }
    } else {
        "None (not configured · proton-fps-limit.conf)".into()
    };
    row_vals.insert("cap", (cap_text, None));

    let rows = ROW_SPECS
        .iter()
        .map(|&(key, label)| {
            let (value, tone) = row_vals
                .remove(key)
                .unwrap_or_else(|| (NA_TEXT.to_string(), None));
            AdvDisplayRow {
                key,
                label,
                value,
                tone,
            }
        })
        .collect();

    let nv_persistence_note = if nv_rc_loaded_at_login() {
        "at once; ~/.nvidia-settings-rc restores it at next login".into()
    } else {
        "at once; lasts until log-off (next login starts with driver default)".into()
    };

    AdvancedDisplayInfo {
        outputs,
        backend,
        nvidia_active,
        has_nvidia_settings,
        vrr_supported: vrr.supported,
        vrr_on: vrr.on,
        vrr_backend: vrr.backend,
        vrr_xrandr_prop: vrr.xrandr_prop,
        vrr_line: vrr.line,
        xorg_vrr_blocked: xorg_blocked,
        compositor_on,
        sync_to_vblank,
        allow_flipping,
        nv_persistence_note,
        scale_text,
        proton_cap,
        proton_cap_file_exists: cap_exists,
        link,
        warnings,
        lag_tone,
        lag_summary,
        rows,
        collect_ms,
    }
}

impl AdvancedDisplayInfo {
    /// Collect all 18 display rows, link health, lag analysis, and available modes in parallel.
    pub fn collect() -> Self {
        let t0 = Instant::now();
        let nv_active = nvidia_driver_present();
        let has_nv_settings = nv_active && find_tool("nvidia-settings").is_some();

        let (outputs, nv_gpus, gsync_tool, compositor_on, gdk_scale) = std::thread::scope(|s| {
            let h_xrandr = s.spawn(|| {
                let raw = run_cmd_c("xrandr", &["--verbose", "--current"])
                    .filter(|(rc, out, _)| *rc == 0 && !out.trim().is_empty())
                    .or_else(|| {
                        run_cmd_c("xrandr", &["--verbose"])
                            .filter(|(rc, out, _)| *rc == 0 && !out.trim().is_empty())
                    });
                raw.map(|(_, out, _)| parse_xrandr(&out)).unwrap_or_default()
            });
            let h_smi = s.spawn(query_nvidia_smi);
            let h_gsync = s.spawn(query_gsync_tool);
            let h_xfconf = s.spawn(|| {
                query_desktop_settings(&sys_backends::wm_info(), sys_backends::xfconf_in_use(), query_xfconf)
            });

            let outs = h_xrandr.join().unwrap_or_default();
            let smi = h_smi.join().unwrap_or_default();
            let gs = h_gsync.join().unwrap_or(None);
            let (comp, gdk) = h_xfconf.join().unwrap_or((None, None));
            (outs, smi, gs, comp, gdk)
        });

        let primary_out = outputs.first().map(|o| o.output.as_str());
        let nv = if has_nv_settings {
            query_nv_settings_batch(primary_out)
        } else {
            HashMap::new()
        };

        let xorg_blocked = xorg_vrr_blocked();
        let drm_conns = scan_drm_connectors();
        let (kernel_drv, drm_power) = detect_kernel_gpu_driver();
        let hw_gpu_name = if nv_gpus.is_empty() {
            sysdata::load_hardware_info().gpu_name
        } else {
            String::new()
        };
        let proton_raw = read_proton_cap_at(&proton_cap_path());
        let collect_ms = (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0;

        build_info(
            outputs,
            nv,
            nv_gpus,
            gsync_tool,
            compositor_on,
            gdk_scale,
            xorg_blocked,
            drm_conns,
            nv_active,
            has_nv_settings,
            kernel_drv,
            drm_power,
            hw_gpu_name,
            proton_raw,
            collect_ms,
        )
    }

    pub fn row_value(&self, key: &str) -> &str {
        self.rows
            .iter()
            .find(|r| r.key == key)
            .map(|r| r.value.as_str())
            .unwrap_or(NA_TEXT)
    }

    pub fn exact_xrandr_rates(&self) -> bool {
        self.backend == "xrandr"
    }
}

// ===========================================================================
// Metamode manipulation & safe gated mutations
// ===========================================================================

fn split_meta_entries(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for ch in text.chars() {
        match ch {
            '{' => depth += 1,
            '}' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                let t = cur.trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    let t = cur.trim();
    if !t.is_empty() {
        out.push(t.to_string());
    }
    out
}

fn entry_dpy_name(entry: &str) -> Option<&str> {
    let (lhs, _) = entry.split_once(':')?;
    let name = lhs.trim();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn parse_entry_pos(entry: &str) -> (i32, i32) {
    let before_brace = entry.split('{').next().unwrap_or(entry);
    for tok in before_brace.split_whitespace() {
        if let Some(rest) = tok.strip_prefix('+') {
            if let Some((xs, ys)) = rest.split_once('+') {
                if let (Ok(x), Ok(y)) = (xs.parse::<i32>(), ys.parse::<i32>()) {
                    return (x, y);
                }
            }
        }
    }
    (0, 0)
}

fn parse_entry_opts(entry: &str) -> (Option<String>, Option<String>, Vec<String>) {
    let mut rotation = None;
    let mut vrr_tok = None;
    let mut extras = Vec::new();
    if let (Some(a), Some(b)) = (entry.find('{'), entry.rfind('}')) {
        if b > a {
            for raw in entry[a + 1..b].split(',') {
                let tok = raw.trim();
                if tok.is_empty() {
                    continue;
                }
                if let Some((k, v)) = tok.split_once('=') {
                    let kl = k.trim().to_ascii_lowercase();
                    let vl = v.trim();
                    match kl.as_str() {
                        "rotation" => {
                            let low = vl.to_ascii_lowercase();
                            if matches!(low.as_str(), "left" | "right" | "inverted" | "90" | "180" | "270") {
                                rotation = Some(low);
                            }
                        }
                        "allowgsynccompatible" => {
                            vrr_tok = Some(if vl.eq_ignore_ascii_case("on") {
                                "AllowGSYNCCompatible=On".to_string()
                            } else {
                                VRR_OFF_TOKEN.to_string()
                            });
                        }
                        "viewportin" | "viewportout" => {}
                        _ => extras.push(tok.to_string()),
                    }
                } else {
                    extras.push(tok.to_string());
                }
            }
        }
    }
    (rotation, vrr_tok, extras)
}

fn ensure_entry_vrr_token(entry: &str, token: &str) -> String {
    if entry.contains(token) {
        return entry.to_string();
    }
    if let (Some(a), Some(b)) = (entry.find('{'), entry.rfind('}')) {
        if b > a {
            let inner: Vec<&str> = entry[a + 1..b]
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.to_ascii_lowercase().starts_with("allowgsynccompatible="))
                .collect();
            let mut parts: Vec<String> = inner.into_iter().map(str::to_string).collect();
            parts.push(token.to_string());
            return format!("{}{{{}}}", &entry[..a], parts.join(", "));
        }
    }
    format!("{} {{{token}}}", entry.trim_end())
}

/// Build updated NVIDIA `CurrentMetaMode` string for `(output, w, h, rate)` while preserving
/// multi-monitor peers, rotation, position, extra options, and `AllowGSYNCCompatible=Off` when VRR is off.
#[allow(dead_code)]
pub fn build_nvidia_metamode(
    live_meta: &str,
    output: &str,
    w: u32,
    h: u32,
    rate: u32,
    keep_vrr_off: bool,
) -> String {
    let raw_body = live_meta
        .split_once("::")
        .map(|(_, rhs)| rhs.trim())
        .unwrap_or(live_meta.trim());
    let entries = split_meta_entries(raw_body);

    let make_entry = |dpy: &str, x: i32, y: i32, rot: Option<&str>, vrr_tok: Option<&str>, extras: &[String]| {
        let portrait = rot.is_some_and(|r| matches!(r, "left" | "right" | "90" | "270"));
        let (vw, vh) = if portrait { (h, w) } else { (w, h) };
        let mut opts = vec![
            format!("ViewPortIn={vw}x{vh}"),
            format!("ViewPortOut={w}x{h}+0+0"),
        ];
        if let Some(r) = rot {
            opts.push(format!("Rotation={r}"));
        }
        if keep_vrr_off {
            opts.push(VRR_OFF_TOKEN.to_string());
        } else if let Some(vt) = vrr_tok {
            opts.push(vt.to_string());
        }
        for ex in extras {
            opts.push(ex.clone());
        }
        format!(
            "{dpy}: {w}x{h}_{rate} @{vw}x{vh} +{x}+{y} {{{}}}",
            opts.join(", ")
        )
    };

    if entries.is_empty() {
        return make_entry(output, 0, 0, None, None, &[]);
    }

    let target_idx = entries
        .iter()
        .position(|e| entry_dpy_name(e).is_some_and(|n| n.eq_ignore_ascii_case(output)))
        .unwrap_or(0);

    let mut rebuilt = Vec::with_capacity(entries.len());
    for (idx, e) in entries.iter().enumerate() {
        if idx == target_idx {
            let dpy = entry_dpy_name(e).unwrap_or(output);
            let (x, y) = parse_entry_pos(e);
            let (rot, vrr_tok, extras) = parse_entry_opts(e);
            rebuilt.push(make_entry(
                dpy,
                x,
                y,
                rot.as_deref(),
                vrr_tok.as_deref(),
                &extras,
            ));
        } else if keep_vrr_off {
            rebuilt.push(ensure_entry_vrr_token(e, VRR_OFF_TOKEN));
        } else {
            rebuilt.push(e.clone());
        }
    }
    rebuilt.join(", ")
}

/// The metamode (as the driver reports it) in the form that can be assigned again.
pub fn metamode_again(live_meta: &str, keep_vrr_off: bool) -> String {
    let body = live_meta.split_once("::").map_or(live_meta, |(_, rhs)| rhs).trim();
    if !keep_vrr_off {
        return body.to_string();
    }
    let entries = split_meta_entries(body);
    entries.iter().map(|e| ensure_entry_vrr_token(e, VRR_OFF_TOKEN)).collect::<Vec<_>>().join(", ")
}

/// `WxH` at the start of `s` (`3840x2160`, `3840x2160_144`, `3840x2160+0+0`).
fn lead_size(s: &str) -> Option<(u32, u32)> {
    let (w, rest) = s.trim().split_once('x')?;
    let h: String = rest.chars().take_while(char::is_ascii_digit).collect();
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// Value of option `key` (case-insensitive) inside the entry's `{…}`.
fn entry_opt<'a>(entry: &'a str, key: &str) -> Option<&'a str> {
    let (a, b) = (entry.find('{')?, entry.rfind('}')?);
    entry.get(a + 1..b)?.split(',').find_map(|t| {
        let (k, v) = t.trim().split_once('=')?;
        k.trim().eq_ignore_ascii_case(key).then_some(v.trim())
    })
}

/// The `@WxH` panning domain of an entry.
fn entry_panning(entry: &str) -> Option<(u32, u32)> {
    entry.split('{').next()?.split_whitespace().find_map(|t| lead_size(t.strip_prefix('@')?))
}

/// What the entry shows 1:1, the way the picture stands (portrait swaps it): its `ViewPortOut`
/// size, else its mode. `None` when neither is stated as a size (`nvidia-auto-select`).
fn entry_native(entry: &str) -> Option<(u32, u32)> {
    let mode = entry.split_once(':').and_then(|(_, r)| r.split_whitespace().next()).and_then(lead_size);
    let (w, h) = entry_opt(entry, "ViewPortOut").and_then(lead_size).or(mode)?;
    let portrait = parse_entry_opts(entry).0.is_some_and(|r| matches!(r.as_str(), "left" | "right" | "90" | "270"));
    Some(if portrait { (h, w) } else { (w, h) })
}

/// The entry shows its framebuffer part scaled or panned: its `ViewPortIn` or panning domain is not
/// its native size. An entry whose native size cannot be told counts as scaled: nothing proves it
/// is not.
pub fn meta_entry_scaled(entry: &str) -> bool {
    let Some(native) = entry_native(entry) else { return true };
    let differs = |v: Option<(u32, u32)>| v.is_some_and(|v| v != native);
    differs(entry_opt(entry, "ViewPortIn").and_then(lead_size)) || differs(entry_panning(entry))
}

/// Index of the entry of `output`: by name, else by its place `at` (the driver calls them `DPY-n`).
fn meta_entry_of(entries: &[String], output: &str, at: (i32, i32)) -> Option<usize> {
    entries
        .iter()
        .position(|e| entry_dpy_name(e).is_some_and(|n| n.eq_ignore_ascii_case(output)))
        .or_else(|| entries.iter().position(|e| parse_entry_pos(e) == at))
}

/// Whether the entry of `output` in `meta` is scaled; `None` when there is no such entry.
pub fn metamode_scaled_at(meta: &str, output: &str, at: (i32, i32)) -> Option<bool> {
    let body = meta.split_once("::").map_or(meta, |(_, rhs)| rhs).trim();
    let entries = split_meta_entries(body);
    meta_entry_of(&entries, output, at).map(|i| meta_entry_scaled(&entries[i]))
}

/// `meta` with the entry of `output` (found by name, else at `at`) shown 1:1: its `ViewPortIn` and
/// panning domain become its native size. Every other entry, and every other option, stays as it is.
pub fn metamode_unscaled(meta: &str, output: &str, at: (i32, i32)) -> String {
    let body = meta.split_once("::").map_or(meta, |(_, rhs)| rhs).trim();
    let mut entries = split_meta_entries(body);
    let Some(i) = meta_entry_of(&entries, output, at) else { return body.to_string() };
    let e = &entries[i];
    let (Some(native), true) = (entry_native(e), meta_entry_scaled(e)) else { return body.to_string() };
    let size = format!("{}x{}", native.0, native.1);
    let (head, opts) = e.split_once('{').map_or((e.as_str(), None), |(h, o)| (h, Some(o)));
    let head: Vec<String> =
        head.split_whitespace().map(|t| if t.starts_with('@') { format!("@{size}") } else { t.to_string() }).collect();
    let mut out = head.join(" ");
    if let Some(o) = opts {
        let inner = o.rsplit_once('}').map_or(o, |(i, _)| i);
        let toks: Vec<String> = inner
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| match t.split_once('=') {
                Some((k, _)) if k.trim().eq_ignore_ascii_case("ViewPortIn") => format!("ViewPortIn={size}"),
                _ => t.to_string(),
            })
            .collect();
        out.push_str(&format!(" {{{}}}", toks.join(", ")));
    }
    entries[i] = out;
    entries.join(", ")
}

/// Metamode for several monitors. `ViewPortIn` larger than the mode is what `xrandr --scale` does.
/// Extra options of the live entries are kept; the driver calls them `DPY-n`, so they are found by the
/// place of their monitor.
pub fn build_nvidia_layout(live_meta: &str, want: &[Monitor], now: &[Monitor], keep_vrr_off: bool) -> String {
    let body = live_meta.split_once("::").map_or(live_meta, |(_, rhs)| rhs).trim();
    let entries = split_meta_entries(body);
    let one = |m: &Monitor| {
        let at = now.iter().find(|n| n.output == m.output).map(|n| (n.rect.x, n.rect.y));
        let live = entries
            .iter()
            .find(|e| entry_dpy_name(e).is_some_and(|n| n.eq_ignore_ascii_case(&m.output)))
            .or_else(|| entries.iter().find(|e| at == Some(parse_entry_pos(e))));
        let (_, vrr, extras) = live.map(|e| parse_entry_opts(e)).unwrap_or_default();
        let (w, h, r) = (m.w, m.h, m.rect);
        let hz = clean_rate(m.rate).unwrap_or(m.rate.round().max(1.0) as u32);
        let mut opts = vec![format!("ViewPortIn={}x{}", r.w, r.h), format!("ViewPortOut={w}x{h}+0+0")];
        if m.rotation != "normal" {
            opts.push(format!("Rotation={}", m.rotation));
        }
        opts.extend(if keep_vrr_off { Some(VRR_OFF_TOKEN.to_string()) } else { vrr });
        opts.extend(extras);
        format!("{}: {w}x{h}_{hz} @{}x{} +{}+{} {{{}}}", m.output, r.w, r.h, r.x, r.y, opts.join(", "))
    };
    want.iter().map(one).collect::<Vec<_>>().join(", ")
}

fn automation_gate_error(action: &str) -> Option<String> {
    if cfg!(test) || backends::is_sandboxed() || paths::in_test() || paths::in_automation() {
        Some(format!(
            "Dry-run: blocked {action} in automation/sandbox session."
        ))
    } else {
        None
    }
}

/// Apply display resolution and refresh rate safely (strictly gated in automation/sandbox).
#[allow(dead_code)]
pub fn apply_display_mode(
    info: &AdvancedDisplayInfo,
    output: &str,
    w: u32,
    h: u32,
    rate: f64,
) -> Result<String, String> {
    if let Some(msg) = automation_gate_error("display mode change") {
        return Err(msg);
    }
    if info.backend == "nvidia" && info.has_nvidia_settings {
        let clean_r = clean_rate(rate).unwrap_or(rate.round().max(1.0) as u32);
        let live_meta = info.row_value("metamode");
        let keep_vrr_off = !info.vrr_on || info.xorg_vrr_blocked;
        let new_meta = build_nvidia_metamode(
            if live_meta == NA_TEXT { "" } else { live_meta },
            output,
            w,
            h,
            clean_r,
            keep_vrr_off,
        );
        let assign = format!("CurrentMetaMode={new_meta}");
        let (rc, stdout, stderr) = run_cmd_c("nvidia-settings", &["-a", &assign])
            .ok_or_else(|| "nvidia-settings is not installed".to_string())?;
        if rc != 0 || stdout.contains("ERROR") || stderr.contains("ERROR") {
            let detail = stderr
                .lines()
                .chain(stdout.lines())
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("driver refused the mode");
            return Err(format!("Could not apply mode: {}", detail.trim()));
        }
        return Ok(format!("Applied {w} × {h} at {clean_r} Hz on {output}."));
    }

    let mode_arg = format!("{w}x{h}");
    let rate_arg = format!("{rate:.2}");
    let (rc, stdout, stderr) = run_cmd_c(
        "xrandr",
        &["--output", output, "--mode", &mode_arg, "--rate", &rate_arg],
    )
    .ok_or_else(|| "xrandr is not installed".to_string())?;
    if rc != 0 {
        let detail = stderr
            .lines()
            .chain(stdout.lines())
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("xrandr refused the mode");
        return Err(format!("Could not apply mode: {}", detail.trim()));
    }
    Ok(format!(
        "Applied {w} × {h} at {} on {output}.",
        format_rate(rate)
    ))
}

/// Toggle Variable Refresh Rate (`gsync` / `nvidia-settings` / `xrandr`), strictly automation-gated.
pub fn set_vrr(info: &AdvancedDisplayInfo, on: bool) -> Result<String, String> {
    if let Some(msg) = automation_gate_error("variable refresh toggle") {
        return Err(msg);
    }
    if !info.vrr_supported {
        return Err("Variable refresh rate is not supported on this display.".into());
    }
    let state_word = if on { "on" } else { "off" };
    match info.vrr_backend.as_str() {
        "gsync" => {
            let (rc, stdout, stderr) = run_cmd_c("gsync", &[state_word])
                .ok_or_else(|| "gsync helper is not installed".to_string())?;
            if rc != 0 {
                let msg = stderr.trim();
                let msg = if msg.is_empty() { stdout.trim() } else { msg };
                return Err(format!("gsync {state_word} failed: {msg}"));
            }
            Ok(format!("Variable refresh rate turned {state_word}."))
        }
        "nvidia" => {
            let val = if on { "1" } else { "0" };
            let a1 = format!("AllowGSYNC={val}");
            let a2 = format!("AllowGSYNCCompatible={val}");
            let (rc, stdout, stderr) =
                run_cmd_c("nvidia-settings", &["-a", &a1, "-a", &a2])
                    .ok_or_else(|| "nvidia-settings is not installed".to_string())?;
            if rc != 0 || stdout.contains("ERROR") || stderr.contains("ERROR") {
                return Err("Graphics driver refused variable refresh change.".into());
            }
            Ok(format!("Variable refresh rate turned {state_word}."))
        }
        "xrandr" => {
            let out = info
                .outputs
                .first()
                .map(|o| o.output.as_str())
                .ok_or_else(|| "No active display output.".to_string())?;
            let prop = if info.vrr_xrandr_prop.is_empty() {
                "vrr_capable"
            } else {
                info.vrr_xrandr_prop.as_str()
            };
            let val = if on { "1" } else { "0" };
            let (rc, _, stderr) =
                run_cmd_c("xrandr", &["--output", out, "--set", prop, val])
                    .ok_or_else(|| "xrandr is not installed".to_string())?;
            if rc != 0 {
                return Err(format!("xrandr refused VRR change: {}", stderr.trim()));
            }
            Ok(format!("Variable refresh rate turned {state_word}."))
        }
        _ => Err("Variable refresh backend unavailable.".into()),
    }
}

/// Toggle NVIDIA `SyncToVBlank` or `AllowFlipping`, strictly automation-gated.
pub fn set_nv_switch(attr: &str, on: bool) -> Result<String, String> {
    if !matches!(attr, "SyncToVBlank" | "AllowFlipping") {
        return Err(format!("Unsupported driver switch: {attr}"));
    }
    if let Some(msg) = automation_gate_error(&format!("driver {attr} change")) {
        return Err(msg);
    }
    let val = if on { "1" } else { "0" };
    let assign = format!("{attr}={val}");
    let (rc, stdout, stderr) = run_cmd_c("nvidia-settings", &["-a", &assign])
        .ok_or_else(|| "nvidia-settings is not installed".to_string())?;
    if rc != 0 || stdout.contains("ERROR") || stderr.contains("ERROR") {
        let detail = stderr
            .lines()
            .chain(stdout.lines())
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("driver refused the change");
        return Err(format!("Could not set {attr}: {}", detail.trim()));
    }
    let label = if attr == "SyncToVBlank" {
        "Sync to VBlank"
    } else {
        "Allow Flipping"
    };
    Ok(format!("{label} set to {}.", if on { "On" } else { "Off" }))
}

/// Set display colour space (`0` = RGB, `2` = YCbCr 4:4:4, `1` = YCbCr 4:2:2), automation-gated.
pub fn set_color_space(info: &AdvancedDisplayInfo, code: &str) -> Result<String, String> {
    if let Some(msg) = automation_gate_error("display colour space change") {
        return Err(msg);
    }
    let label = match code {
        "0" => "RGB",
        "2" => "YCbCr 4:4:4",
        "1" => "YCbCr 4:2:2",
        _ => return Err(format!("Unsupported colour space code: {code}")),
    };
    if info.nvidia_active && info.has_nvidia_settings {
        let assign = format!("ColorSpace={code}");
        let (rc, stdout, stderr) = run_cmd_c("nvidia-settings", &["-a", &assign])
            .ok_or_else(|| "nvidia-settings is not installed".to_string())?;
        if rc != 0 || stdout.contains("ERROR") || stderr.contains("ERROR") {
            return Err(format!("Could not set ColorSpace: {}", stderr.trim()));
        }
        return Ok(format!("Colour space set to {label}."));
    }
    if let Some(out) = info.outputs.iter().find(|o| o.current.is_some()) {
        let xr_val = match code {
            "0" => "RGB",
            "2" => "YCbCr444",
            "1" => "YCbCr422",
            _ => "Default",
        };
        let (rc, _, stderr) =
            run_cmd_c("xrandr", &["--output", &out.output, "--set", "Colorspace", xr_val])
                .ok_or_else(|| "xrandr is not installed".to_string())?;
        if rc != 0 {
            return Err(format!("xrandr refused Colorspace: {}", stderr.trim()));
        }
        return Ok(format!("Colour space set to {label}."));
    }
    Err("No active display output found".into())
}

/// Set display colour range (`0` = Full, `1` = Limited), automation-gated.
pub fn set_color_range(info: &AdvancedDisplayInfo, code: &str) -> Result<String, String> {
    if let Some(msg) = automation_gate_error("display colour range change") {
        return Err(msg);
    }
    let (label, xr_val) = match code {
        "0" => ("Full (0–255)", "Full"),
        "1" => ("Limited (16–235)", "Limited 16:235"),
        _ => return Err(format!("Unsupported colour range code: {code}")),
    };
    if info.nvidia_active && info.has_nvidia_settings {
        let assign = format!("ColorRange={code}");
        let (rc, stdout, stderr) = run_cmd_c("nvidia-settings", &["-a", &assign])
            .ok_or_else(|| "nvidia-settings is not installed".to_string())?;
        if rc != 0 || stdout.contains("ERROR") || stderr.contains("ERROR") {
            return Err(format!("Could not set ColorRange: {}", stderr.trim()));
        }
        return Ok(format!("Colour range set to {label}."));
    }
    if let Some(out) = info.outputs.iter().find(|o| o.current.is_some()) {
        let (rc, _, stderr) =
            run_cmd_c("xrandr", &["--output", &out.output, "--set", "Broadcast RGB", xr_val])
                .ok_or_else(|| "xrandr is not installed".to_string())?;
        if rc != 0 {
            return Err(format!("xrandr refused Broadcast RGB: {}", stderr.trim()));
        }
        return Ok(format!("Colour range set to {label}."));
    }
    Err("No active display output found".into())
}

/// Set display bit depth / dithering depth (`0`=Auto, `1`=6-bit, `2`=8-bit, `3`=10-bit on NVIDIA;
/// `8`/`10`/`12` via `xrandr --set "max bpc"` on Intel/AMD), automation-gated.
pub fn set_bit_depth(info: &AdvancedDisplayInfo, val: &str) -> Result<String, String> {
    if let Some(msg) = automation_gate_error("display bit depth change") {
        return Err(msg);
    }
    if info.nvidia_active && info.has_nvidia_settings {
        let label = match val {
            "0" => "Auto",
            "1" => "6-bit",
            "2" => "8-bit",
            "3" => "10-bit",
            _ => return Err(format!("Unsupported NVIDIA dithering depth: {val}")),
        };
        let assign = format!("DitheringDepth={val}");
        let (rc, stdout, stderr) = run_cmd_c("nvidia-settings", &["-a", &assign])
            .ok_or_else(|| "nvidia-settings is not installed".to_string())?;
        if rc != 0 || stdout.contains("ERROR") || stderr.contains("ERROR") {
            return Err(format!("Could not set DitheringDepth: {}", stderr.trim()));
        }
        return Ok(format!("Bit depth / dithering set to {label}."));
    }
    if let Some(out) = info.outputs.iter().find(|o| o.current.is_some()) {
        if !matches!(val, "8" | "10" | "12") {
            return Err(format!("Unsupported max bpc value: {val}"));
        }
        let (rc, _, stderr) =
            run_cmd_c("xrandr", &["--output", &out.output, "--set", "max bpc", val])
                .ok_or_else(|| "xrandr is not installed".to_string())?;
        if rc != 0 {
            return Err(format!("xrandr refused max bpc: {}", stderr.trim()));
        }
        return Ok(format!("Max bit depth set to {val}-bit."));
    }
    Err("No active display output found".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_EDID_HEX: &str = "\
        00ffffffffffff0005e383b4b5690f00\
        04230103804627782ec9f5ad5146a124\
        0c5054bfef00d1c081803168317c4568\
        457c0101010150d000a0f0703e803058\
        8a00ba892100001a000000ff00313332\
        32313331323331323333000000fc0055\
        33324734550a202020202020000000fd\
        0830a01e6996000a2020202020200188\
        02034af1e278024f9004031f1301125d\
        5e5f60613f757623090707830100006d\
        030c00200038442000600102036dd85d\
        c401788063020000c3641de305e301e3\
        0f006ce606070163631f70c200a0a0a0\
        555030203500ba892100001e4d6c80a0\
        70703e8030203a00ba892100001a0000\
        00000000000000000000000000000090";

    const SAMPLE_XRANDR: &str = "\
Screen 0: minimum 8 x 8, current 3840 x 2160, maximum 32767 x 32767
DP-0 disconnected (normal left inverted right x axis y axis)
HDMI-0 connected primary 3840x2160+0+0 (0x1bf) normal (normal left inverted right x axis y axis) 700mm x 390mm
\tEDID: 
\t\t00ffffffffffff0005e383b4b5690f00
\t\t04230103804627782ec9f5ad5146a124
\t\t0c5054bfef00d1c081803168317c4568
\t\t457c0101010150d000a0f0703e803058
\t\t8a00ba892100001a000000ff00313332
\t\t32313331323331323333000000fc0055
\t\t33324734550a202020202020000000fd
\t\t0830a01e6996000a2020202020200188
\t\t02034af1e278024f9004031f1301125d
\t\t5e5f60613f757623090707830100006d
\t\t030c00200038442000600102036dd85d
\t\tc401788063020000c3641de305e301e3
\t\t0f006ce606070163631f70c200a0a0a0
\t\t555030203500ba892100001e4d6c80a0
\t\t70703e8030203a00ba892100001a0000
\t\t00000000000000000000000000000090
  3840x2160 (0x1be) 1445.000MHz +HSync -VSync +preferred
        h: width  3840 start 3888 end 3920 total 4000 skew 0 clock 361.25KHz
        v: height 2160 start 2163 end 2168 total 2258           clock 160.00Hz
  3840x2160 (0x1bf) 1280.000MHz +HSync -VSync *current
        h: width  3840 start 3888 end 3920 total 4000 skew 0 clock 320.00KHz
        v: height 2160 start 2163 end 2168 total 2222           clock 144.00Hz
  2560x1440 (0x1c0) 500.000MHz +HSync -VSync
        h: width  2560 start 2608 end 2640 total 2720 skew 0 clock 183.82KHz
        v: height 1440 start 1443 end 1448 total 1532           clock 120.00Hz
  1920x1080i (0x1c1) 74.250MHz +HSync +VSync Interlace
        h: width  1920 start 2008 end 2052 total 2200 skew 0 clock 33.75KHz
        v: height 1080 start 1084 end 1094 total 1125           clock 60.00Hz
";

    #[test]
    fn test_edid_parsing_name_vrr_and_hdmi21_caps() {
        let bytes = decode_hex(SAMPLE_EDID_HEX);
        assert_eq!(bytes.len(), 256);
        let f = parse_edid(&bytes);
        assert_eq!(f.name, "U32G4U");
        assert_eq!(f.vrr_range, Some((48, 160)));
        assert_eq!(f.width_mm, 700);
        assert_eq!(f.height_mm, 390);
        assert_eq!(f.max_frl_code, Some(6)); // FRL 48 Gbps
        assert!(f.dsc_supported);
    }

    #[test]
    fn test_xrandr_parsing_modes_and_rates() {
        let outs = parse_xrandr(SAMPLE_XRANDR);
        assert_eq!(outs.len(), 1);
        let o = &outs[0];
        assert_eq!(o.output, "HDMI-0");
        assert_eq!(o.connection, "HDMI");
        assert_eq!(o.name, "U32G4U");
        assert_eq!(o.vrr_range, Some((48, 160)));
        assert_eq!(o.width_mm, 700);
        assert_eq!(o.height_mm, 390);
        // Interlaced 1920x1080i must be filtered out
        assert_eq!(o.modes.len(), 3);
        assert_eq!(o.current.as_ref().unwrap().rate, 144.0);
        assert_eq!(o.top_rate_at_current(), Some(160.0));
        assert_eq!(o.offered_resolutions(false), vec![(3840, 2160), (2560, 1440)]);
        assert_eq!(o.offered_rates(3840, 2160, false), vec![160.0, 144.0]);
    }

    #[test]
    fn clean_rate_scales_its_tolerance_and_rejects_corrupt_rates() {
        assert_eq!(clean_rate(59.94), None);
        assert_eq!(clean_rate(143.99), Some(144));
        assert_eq!(clean_rate(1000.08), Some(1000));
        assert_eq!(clean_rate(1023.98), Some(1024));
        assert_eq!(clean_rate(4000.3), Some(4000));
        assert_eq!(clean_rate(1e6), None);
        assert_eq!(clean_rate(0.0), None);
        assert_eq!(clean_rate(f64::INFINITY), None);
        assert_eq!(clean_rate(f64::NAN), None);
    }

    #[test]
    fn offered_rates_hide_zero_hz_and_keep_fast_modes() {
        let mut o = parse_xrandr(SAMPLE_XRANDR).remove(0);
        let mode = |w: u32, h: u32, rate: f64| DisplayModeEntry { w, h, rate, pixel_clock_mhz: 0.0, current: false, preferred: false };
        o.modes.push(mode(3840, 2160, 0.0));
        o.modes.push(mode(3840, 2160, f64::NAN));
        o.modes.push(mode(3840, 2160, 1000.08));
        o.modes.push(mode(7680, 4320, 0.0));
        assert_eq!(o.offered_rates(3840, 2160, false), vec![1000.0, 160.0, 144.0]);
        assert_eq!(o.offered_rates(3840, 2160, true), vec![1000.08, 160.0, 144.0]);
        assert_eq!(o.top_rate_at_current(), Some(1000.08));
        assert!(o.offered_resolutions(true).iter().all(|r| *r != (7680, 4320)), "a 0 Hz mode offers no resolution");
    }

    #[test]
    fn edid_range_offsets_reach_510_hz() {
        let mut e = vec![0u8; 128];
        e[..8].copy_from_slice(b"\x00\xff\xff\xff\xff\xff\xff\x00");
        e[57] = 0xFD;
        e[58] = 0x02;
        e[59] = 48;
        e[60] = 255;
        assert_eq!(parse_edid(&e).vrr_range, Some((48, 510)));
        e[58] = 0x03;
        e[59] = 1;
        assert_eq!(parse_edid(&e).vrr_range, Some((256, 510)));
        e[58] = 0x01;
        e[59] = 48;
        e[60] = 144;
        assert_eq!(parse_edid(&e).vrr_range, None);
    }

    #[test]
    fn test_nv_batch_parser_handles_wrapped_metamode() {
        let raw = "\n  Attribute 'CurrentMetaMode' (host:0.0): id=50, switchable=yes,\n  source=RandR :: DPY-0: 3840x2160_144 @3840x2160 +0+0\n  {AllowGSYNCCompatible=Off, ViewPortIn=3840x2160, ViewPortOut=3840x2160+0+0}\n\n  Attribute 'SyncToVBlank' (host:0.0): 0.\n    'SyncToVBlank' is a boolean attribute.\n\n  Attribute 'AllowFlipping' (host:0.0): 1.\n  Attribute 'CurrentColorSpace' (host:0[dpy:0]): 0.\n  Attribute 'Dithering' (host:0[dpy:0]): 2.\n";
        let m = parse_nv_settings_batch(raw);
        assert!(m.get("CurrentMetaMode").unwrap().contains("AllowGSYNCCompatible=Off"));
        assert_eq!(m.get("SyncToVBlank").map(String::as_str), Some("0"));
        assert_eq!(m.get("AllowFlipping").map(String::as_str), Some("1"));
        assert_eq!(m.get("Dithering").map(String::as_str), Some("2"));
    }

    #[test]
    fn test_input_lag_analysis_green_vs_amber() {
        let mut outs = parse_xrandr(SAMPLE_XRANDR);
        // Currently at 144 Hz while 160 Hz is available + SyncToVBlank on
        let (w1, t1, s1) = analyze_input_lag(&outs, Some(false), true, false, Some(true), Some(true));
        assert_eq!(t1, Tone::Warn);
        assert_eq!(w1.len(), 2);
        assert!(s1.contains("144 Hz") && s1.contains("160 Hz"));
        assert!(s1.contains("Sync to VBlank"));

        // Switch active mode to 160 Hz, compositor off, VRR off, SyncToVBlank off, AllowFlipping on
        outs[0].current = Some(outs[0].modes[0].clone());
        let (w2, t2, s2) = analyze_input_lag(&outs, Some(false), true, false, Some(false), Some(true));
        assert!(w2.is_empty());
        assert_eq!(t2, Tone::Ok);
        assert_eq!(s2, NO_LAG_TEXT);

        // Compositor on + VRR on + AllowFlipping off
        let (w3, t3, _) = analyze_input_lag(&outs, Some(true), true, true, Some(false), Some(false));
        assert_eq!(t3, Tone::Warn);
        assert_eq!(w3.len(), 3);
    }

    #[test]
    fn test_metamode_builder_preserves_vrr_off_and_rotation() {
        let live = "DPY-0: 3840x2160_144 @3840x2160 +0+0 {AllowGSYNCCompatible=Off, Rotation=left, ViewPortIn=2160x3840, ViewPortOut=3840x2160+0+0}";
        let built = build_nvidia_metamode(live, "DPY-0", 3840, 2160, 160, true);
        assert!(built.contains("DPY-0: 3840x2160_160 @2160x3840 +0+0"));
        assert!(built.contains("Rotation=left"));
        assert!(built.contains("AllowGSYNCCompatible=Off"));
        assert!(built.contains("ViewPortIn=2160x3840"));
        assert!(built.contains("ViewPortOut=3840x2160+0+0"));
    }

    #[test]
    fn test_all_18_rows_built_and_headless_safe() {
        let outs = parse_xrandr(SAMPLE_XRANDR);
        let mut nv = HashMap::new();
        nv.insert(
            "CurrentMetaMode".into(),
            "id=50 :: DPY-0: 3840x2160_144 @3840x2160 +0+0 {AllowGSYNCCompatible=Off}".into(),
        );
        nv.insert("SyncToVBlank".into(), "0".into());
        nv.insert("AllowFlipping".into(), "1".into());
        nv.insert("CurrentColorSpace".into(), "0".into());
        nv.insert("ColorRange".into(), "0".into());
        nv.insert("Dithering".into(), "2".into());
        nv.insert("CurrentDitheringDepth".into(), "0".into());
        let info = build_info(
            outs,
            nv,
            vec![NvSmiGpu {
                name: "Test GPU 4070".into(),
                driver_version: "595.99.02".into(),
                power_limit: "240 W".into(),
                power_max: "285 W".into(),
            }],
            parse_gsync_status_text("G-SYNC: off   indicator: off   permission: no"),
            Some(false),
            Some("2".into()),
            true,
            Vec::new(),
            true,
            true,
            "nvidia".into(),
            String::new(),
            String::new(),
            (Some(157), Some(157), true),
            42.5,
        );
        assert_eq!(info.rows.len(), 18);
        assert_eq!(info.row_value("monitor"), "U32G4U (700 × 390 mm)");
        assert_eq!(info.row_value("connection"), "HDMI (HDMI-0)");
        assert!(info.row_value("rate").contains("144.00 Hz"));
        assert!(info.row_value("rate").contains("160.00 Hz"));
        assert!(info.row_value("colour").contains("RGB"));
        assert!(info.row_value("colour").contains("dithering off"));
        assert!(info.row_value("colour_depth").contains("Dithering: Off"));
        assert!(info.row_value("vrr").contains("48 to 160 Hz"));
        assert!(info.row_value("vrr").contains("xorg.conf.d"));
        assert_eq!(info.row_value("compositor"), "Off");
        assert_eq!(info.row_value("vsync"), "Off");
        assert_eq!(info.row_value("flipping"), "On");
        assert_eq!(info.row_value("gpu"), "Test GPU 4070");
        assert_eq!(info.row_value("driver"), "nvidia 595.99.02");
        assert_eq!(info.row_value("power"), "240 W · card max 285 W");
        assert!(info.row_value("cap").starts_with("157 fps"));

        // Headless / non-NVIDIA must also produce 18 rows without panicking
        let headless = build_info(
            Vec::new(),
            HashMap::new(),
            Vec::new(),
            None,
            None,
            None,
            false,
            Vec::new(),
            false,
            false,
            "i915".into(),
            String::new(),
            "Integrated Graphics".into(),
            (None, None, false),
            5.0,
        );
        assert_eq!(headless.rows.len(), 18);
        assert_eq!(headless.backend, "xrandr");
        assert_eq!(headless.row_value("driver"), "i915");
    }

    #[test]
    fn test_proton_cap_file_roundtrip_and_validation() {
        let tmp = env::temp_dir().join(format!("nfua-advdisp-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("proton-fps-limit.conf");
        fs::write(&f, "# keep comment\nFOO=bar\nDXVK_FRAME_RATE=141\n").unwrap();

        assert_eq!(read_proton_cap_at(&f), (Some(141), None, true));
        assert!(write_proton_cap_at(&f, 15).is_err());
        write_proton_cap_at(&f, 4097).unwrap();
        assert_eq!(read_proton_cap_at(&f), (Some(4097), Some(4097), true));
        write_proton_cap_at(&f, MAX_FPS_CAP).unwrap();
        assert!(write_proton_cap_at(&f, 100_001).is_err());
        write_proton_cap_at(&f, 157).unwrap();
        let content = fs::read_to_string(&f).unwrap();
        assert!(content.contains("# keep comment"));
        assert!(content.contains("FOO=bar"));
        assert!(content.contains("DXVK_FRAME_RATE=157"));
        assert!(content.contains("VKD3D_FRAME_RATE=157"));
        assert_eq!(read_proton_cap_at(&f), (Some(157), Some(157), true));

        write_proton_cap_at(&f, 0).unwrap();
        assert_eq!(read_proton_cap_at(&f), (Some(0), Some(0), true));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_automation_gate_blocks_mutations() {
        // Under NFUA_SETTINGS_DRY_RUN=1, apply_display_mode / set_vrr / set_nv_switch refuse!
        let prev = env::var("NFUA_SETTINGS_DRY_RUN").ok();
        env::set_var("NFUA_SETTINGS_DRY_RUN", "1");
        let info = build_info(
            parse_xrandr(SAMPLE_XRANDR),
            HashMap::new(),
            Vec::new(),
            parse_gsync_status_text("G-SYNC: off indicator: off permission: no"),
            Some(false),
            None,
            false,
            Vec::new(),
            true,
            true,
            "nvidia".into(),
            String::new(),
            String::new(),
            (None, None, false),
            1.0,
        );
        assert!(apply_display_mode(&info, "HDMI-0", 3840, 2160, 160.0).is_err());
        assert!(set_vrr(&info, true).is_err());
        assert!(set_nv_switch("SyncToVBlank", false).is_err());
        assert!(set_color_space(&info, "0").is_err());
        assert!(set_color_range(&info, "0").is_err());
        assert!(set_bit_depth(&info, "2").is_err());
        match prev {
            Some(v) => env::set_var("NFUA_SETTINGS_DRY_RUN", v),
            None => env::remove_var("NFUA_SETTINGS_DRY_RUN"),
        }
    }

    fn blocked_bridge_link(nv: &[(&str, &str)], edid_bus: Option<&str>, deep_color_off: bool) -> LinkHealth {
        let outs = parse_xrandr(SAMPLE_XRANDR);
        let nv = nv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let edid_bytes = decode_hex(SAMPLE_EDID_HEX);
        let dc = DrmConnector {
            connector: "HDMI-A-1".into(),
            kind: "hdmi".into(),
            path: PathBuf::from("/nonexistent"),
            caps: parse_edid(&edid_bytes),
            edid_bytes,
        };
        inspect_link(&outs, &nv, &[dc], deep_color_off, |_| ScdcProbe {
            detail: "SCDC blocked".into(),
            edid_bus: edid_bus.map(str::to_string),
            ..Default::default()
        })
    }

    const NV_LINK: [(&str, &str); 4] = [
        ("CurrentMetaMode", "id=50 :: DPY-0: 3840x2160_144 @3840x2160 +0+0 {ViewPortIn=3840x2160}"),
        ("CurrentColorSpace", "0"),
        ("CurrentColorRange", "0"),
        ("CurrentDitheringDepth", "0"),
    ];

    #[test]
    fn test_blocked_i2c_bridge_is_verified_through_the_driver() {
        let l = blocked_bridge_link(&NV_LINK, Some("/dev/i2c-5"), true);
        assert!(l.verified);
        assert_eq!((l.badge.as_str(), l.tone), ("Verified", Tone::Ok));
        assert!(
            l.summary.contains(
                "Verified via EDID (/dev/i2c-5) + NVIDIA active link (4K 144 Hz, 8-bit RGB, FRL/uncompressed)"
            ),
            "{}",
            l.summary
        );
        // A driver that reports the depth itself is believed.
        let mut nv = NV_LINK.to_vec();
        nv.push(("CurrentBitDepth", "10"));
        assert!(blocked_bridge_link(&nv, Some("/dev/i2c-5"), false).summary.contains("10-bit RGB"));
    }

    #[test]
    fn test_driver_verification_needs_every_source() {
        assert!(!blocked_bridge_link(&NV_LINK, None, true).verified, "no EDID answer");
        for skip in ["CurrentMetaMode", "CurrentColorSpace", "CurrentColorRange"] {
            let nv: Vec<_> = NV_LINK.into_iter().filter(|(k, _)| *k != skip).collect();
            assert!(!blocked_bridge_link(&nv, Some("/dev/i2c-5"), true).verified, "{skip}");
        }
        let mut nv = NV_LINK;
        nv[0].1 = "id=51 :: DPY-0: 1920x1080_60 @1920x1080 +0+0 {}";
        assert!(!blocked_bridge_link(&nv, Some("/dev/i2c-5"), true).verified, "driver shows another mode");
        // 16-bit colour does not fit uncompressed: never called verified.
        let mut nv = NV_LINK.to_vec();
        nv.push(("CurrentBitDepth", "16"));
        let l = blocked_bridge_link(&nv, Some("/dev/i2c-5"), false);
        assert!(!l.verified && l.dsc_active);
    }

    #[test]
    fn test_small_signal_is_tmds() {
        let mode = DisplayModeEntry {
            w: 2560, h: 1440, rate: 59.95, pixel_clock_mhz: 241.5, current: true, preferred: false,
        };
        let nv: HashMap<String, String> = [
            ("CurrentMetaMode", "DPY-1: 2560x1440 @2560x1440 +0+0 {}"),
            ("CurrentColorSpace", "0"),
            ("ColorRange", "1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let caps = EdidFacts { max_tmds_mhz: Some(600), ..Default::default() };
        let link = DriverLink { mode: &mode, stream_gbps: 5.8, format: "8-bit RGB".into() };
        let text = verify_by_driver("/dev/i2c-2", &nv, &caps, &link).unwrap();
        assert!(text.ends_with("(1440p 59.95 Hz, 8-bit RGB, TMDS/uncompressed)"), "{text}");
    }

    #[test]
    fn test_own_window_manager_never_queries_its_channel() {
        use std::cell::RefCell;
        let asked = RefCell::new(Vec::new());
        let query = |c: &str, _: &str| {
            asked.borrow_mut().push(c.to_string());
            Some("true".to_string())
        };
        let own = sys_backends::WmInfo { name: "nfua-wm".into(), composited: false };
        assert_eq!(query_desktop_settings(&own, false, query), (Some(false), None));
        assert!(asked.borrow().is_empty(), "nothing may start the settings daemon");
        assert_eq!(query_desktop_settings(&own, true, query).1.as_deref(), Some("true"));
        assert_eq!(asked.take(), ["xsettings"]);
        let other = sys_backends::WmInfo { name: "Xfwm4".into(), composited: false };
        assert_eq!(query_desktop_settings(&other, false, query), (Some(false), None));
        assert!(asked.borrow().is_empty(), "nor under another window manager");
        assert_eq!(query_desktop_settings(&other, true, query).0, Some(true));
        assert_eq!(asked.take(), ["xfwm4", "xsettings"]);
    }

    #[test]
    fn test_primary_refresh_rate() {
        assert_eq!(refresh_hz_of(&parse_xrandr(SAMPLE_XRANDR)), Some(144));
        assert_eq!(refresh_hz_of(&[]), None);
    }

    #[test]
    fn test_scdc_and_dpcd_register_decoders() {
        let mut regs = HashMap::new();
        regs.insert(0x31, 0x06); // FRL 48 Gbps (4x12)
        regs.insert(0x40, 0x1e); // bits 1..4 all set -> 4 lanes locked
        regs.insert(0x50, 0x00);
        regs.insert(0x51, 0x80); // valid, 0 errors
        let scdc = parse_scdc_bytes(&regs).unwrap();
        assert_eq!(scdc.frl_code, Some(6));
        assert_eq!(scdc.frl_gbps, 48.0);
        assert_eq!(scdc.lane_locks, Some(true));
        assert_eq!(scdc.error_total, 0);

        let dpcd = parse_dpcd_bytes(&[0x1e, 0x04], &[0x00], &[0, 0x80, 0, 0x80, 0, 0x80, 0, 0x80]);
        assert!(dpcd.link_rate.contains("HBR3"));
        assert_eq!(dpcd.lanes, 4);
        assert_eq!(dpcd.dsc_enabled, Some(false));
        assert_eq!(dpcd.symbol_errors, 0);
    }
}
