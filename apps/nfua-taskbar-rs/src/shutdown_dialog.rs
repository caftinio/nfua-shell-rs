//! `--shutdown-dialog [ACTION] [--shot FILE] [--theme dark|light] [--dry-run]`: the "Shut Down NFUA OS" box.
//!
//! Five tiles in one row, each one click (on mouse-up) or one key away:
//! Shut down `S`, Restart `R`, Sleep `Z`, Sign out `L`, Lock `K` (and `U` = Switch user).
//! Keys are read from the physical key (layout group 0), so they work the same in every layout.
//! Enter / Space fire the focused tile (Shut down when the box opens), Esc / Alt+F4 / the close
//! button cancel.
//!
//! An ACTION on the command line naming a way to end the session (`shutdown`, `restart`, `sign_out`
//! and their aliases) keeps the older question box; `sleep`, `lock` and `switch` only pre-select.
//!
//! Nothing ever runs from a test harness, an automation session or with `--dry-run`: the chosen
//! command is printed instead. `--shot FILE` draws one frame to a PNG and exits without a display.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nfua_common_rs::i18n;
use nfua_common_rs::ipc::InstanceLock;
use nfua_common_rs::lockwatch;
use nfua_common_rs::paths;
use nfua_common_rs::session::{self, Leave};
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE,
    XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode};
use nfua_common_rs::window_geom;
use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask, InputFocus, KeyButMask,
    PropMode, StackMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::glyphs::blit_premul_pixmap;

type Rgb = (u8, u8, u8);

/// Window title, `WM_CLASS` and the name of the single-instance files.
pub const TITLE: &str = "Shut Down NFUA OS";
pub const WM_CLASS: &str = "nfua-shutdown-dialog";

/// Logical size of the box (multiplied by the desktop scale).
const LOG_W: i32 = 600;
const LOG_H: i32 = 260;
const PAD: i32 = 20;
const HEADER_H: i32 = 60;
const TILE: i32 = 104;
const TILE_GAP: i32 = 10;
const TILE_Y: i32 = 72;
const DESC_Y: i32 = 184;
const DESC_H: i32 = 24;
const FOOTER_Y: i32 = 216;
const CANCEL_W: i32 = 88;
const CANCEL_H: i32 = 28;

/// Strict 90-degree 3x3 emblem colours: eight outer squares and the centre one.
const LOGO_OUTER: Rgb = (0x29, 0xb6, 0xf6);
const LOGO_CENTER: Rgb = (0xf5, 0xc5, 0x18);

const XK_KP_ENTER: u32 = 0xff8d;
const XK_ISO_LEFT_TAB: u32 = 0xfe20;
const XK_F4: u32 = 0xffc1;

/// What a tile (or a key) does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Shutdown,
    Restart,
    Sleep,
    SignOut,
    Lock,
    SwitchUser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tint {
    Crimson,
    Amber,
    Indigo,
    Cyan,
    Accent,
}

#[derive(Debug, Clone, Copy)]
pub struct Tile {
    pub act: Act,
    pub label: &'static str,
    /// Key cap letter; the key is its lower-case keysym on the physical key.
    pub key: char,
    pub desc: &'static str,
    tint: Tint,
}

pub const TILES: [Tile; 5] = [
    Tile {
        act: Act::Shutdown,
        label: "Shut down",
        key: 'S',
        desc: "Closes all apps and turns off the PC.",
        tint: Tint::Crimson,
    },
    Tile {
        act: Act::Restart,
        label: "Restart",
        key: 'R',
        desc: "Closes all apps and restarts the PC.",
        tint: Tint::Amber,
    },
    Tile {
        act: Act::Sleep,
        label: "Sleep",
        key: 'Z',
        desc: "Low power standby \u{2014} apps stay open for instant resume.",
        tint: Tint::Indigo,
    },
    Tile {
        act: Act::SignOut,
        label: "Sign out",
        key: 'L',
        desc: "Closes all apps and returns to the sign-in screen.",
        tint: Tint::Cyan,
    },
    Tile {
        act: Act::Lock,
        label: "Lock",
        key: 'K',
        desc: "Locks your screen immediately while keeping apps running.",
        tint: Tint::Accent,
    },
];

const CANCEL_DESC: &str = "Closes this box and keeps everything running.";
const LEGEND: &str = "Enter: Confirm \u{b7} S/R/Z/L/K: Instant \u{b7} Esc: Cancel";
const HINT: &str = "Press key or click";

impl Act {
    /// The action a command-line word names.
    pub fn from_word(word: &str) -> Option<Self> {
        Some(match word.to_ascii_lowercase().as_str() {
            "shutdown" | "shut_down" | "shut-down" | "poweroff" | "power-off" | "halt" => Self::Shutdown,
            "restart" | "reboot" => Self::Restart,
            "sleep" | "suspend" => Self::Sleep,
            "sign_out" | "signout" | "sign-out" | "logout" | "logoff" => Self::SignOut,
            "lock" => Self::Lock,
            "switch" | "switch_user" | "switch-user" | "switchuser" => Self::SwitchUser,
            _ => return None,
        })
    }

    /// Ends the session: an ACTION naming one keeps the question box.
    fn leave(self) -> Option<Leave> {
        match self {
            Self::Shutdown => Some(Leave::Poweroff),
            Self::Restart => Some(Leave::Reboot),
            Self::SignOut => Some(Leave::Logout),
            _ => None,
        }
    }

    fn tile_index(self) -> Option<usize> {
        TILES.iter().position(|t| t.act == self)
    }

    /// The command this action runs, as words (what `--dry-run` prints).
    pub fn argv(self) -> Vec<String> {
        let words: &[&str] = match self {
            Self::Sleep => &["systemctl", "suspend"],
            Self::Lock => &["nfua-lockscreen", "--lock"],
            Self::SwitchUser => &["nfua-lockscreen", "--switch-user"],
            other => return session::leave_argv(other.leave().unwrap_or(Leave::Poweroff)),
        };
        words.iter().map(|w| (*w).to_string()).collect()
    }

    /// Run it for real. Callers check dry-run / automation first.
    fn execute(self) -> io::Result<u32> {
        let quiet = |c: &mut Command| {
            c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        };
        match self {
            Self::Shutdown | Self::Restart | Self::SignOut => {
                session::leave_session(self.leave().unwrap_or(Leave::Poweroff))
            }
            Self::Lock => {
                let mut c = paths::applet_command("nfua-lockscreen");
                c.arg("--lock");
                quiet(&mut c);
                paths::spawn_reaped(&mut c).or_else(|_| {
                    let mut c = Command::new("loginctl");
                    c.arg("lock-session");
                    quiet(&mut c);
                    paths::spawn_reaped(&mut c)
                })
            }
            Self::SwitchUser => {
                let mut c = paths::applet_command("nfua-lockscreen");
                c.arg("--switch-user");
                quiet(&mut c);
                paths::spawn_reaped(&mut c)
            }
            Self::Sleep => {
                let argv = self.argv();
                let mut c = Command::new(&argv[0]);
                c.args(&argv[1..]);
                quiet(&mut c);
                paths::spawn_reaped(&mut c)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

/// Options after `--shutdown-dialog`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DialogArgs {
    pub action: Option<String>,
    pub shot: Option<PathBuf>,
    /// `Some(true)` = light, `Some(false)` = dark, `None` = the shell's theme.
    pub light: Option<bool>,
    pub dry_run: bool,
}

pub const USAGE: &str = "usage: nfua-taskbar --shutdown-dialog [ACTION] [--shot FILE] [--theme dark|light] [--dry-run]";

pub fn parse_args(args: &[String]) -> Result<DialogArgs, String> {
    let mut out = DialogArgs::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--shot" => {
                let f = it.next().filter(|f| !f.is_empty() && !f.starts_with("--")).ok_or(USAGE)?;
                out.shot = Some(PathBuf::from(f));
            }
            "--theme" => {
                out.light = match it.next().map(String::as_str) {
                    Some("light") => Some(true),
                    Some("dark") => Some(false),
                    _ => return Err(USAGE.into()),
                };
            }
            "--dry-run" => out.dry_run = true,
            word if !word.starts_with("--") && !word.is_empty() && out.action.is_none() => {
                out.action = Some(word.to_string());
            }
            _ => return Err(USAGE.into()),
        }
    }
    Ok(out)
}

/// Whether chosen actions may really run.
fn live(args: &DialogArgs) -> bool {
    !(args.dry_run || crate::config::is_dryrun() || paths::in_test() || paths::in_automation())
}

/// `--shutdown-dialog …` entry point. Returns the exit code.
pub fn run(args: &DialogArgs) -> i32 {
    let _ = i18n::reload_active_locale();
    // SAFETY: back to the default action; the bar's own handler only sets a flag nobody reads here.
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
        libc::signal(libc::SIGINT, libc::SIG_DFL);
    }
    let act = args.action.as_deref().map(|w| Act::from_word(w).ok_or(w));
    if let Some(Err(w)) = act {
        eprintln!("nfua-taskbar: unknown action: {w}");
        return 2;
    }
    let act = act.and_then(Result::ok);
    if let Some(path) = &args.shot {
        return match render_shot(path, args.light, act) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("nfua-taskbar: --shot: {e}");
                1
            }
        };
    }
    // An agent session never pops a window on the real screen; a test harness may.
    if paths::in_automation() && !paths::in_test() {
        eprintln!("nfua-taskbar: --shutdown-dialog: not opened from an automation session");
        return 0;
    }
    if lockwatch::is_session_locked() {
        return 0;
    }
    let chosen = match act.and_then(Act::leave) {
        Some(_) => confirm_named(act.unwrap_or(Act::Shutdown), args.light),
        None => show(act.and_then(Act::tile_index).unwrap_or(0), args.light),
    };
    if let Some(a) = chosen {
        if live(args) {
            let _ = a.execute();
        } else {
            println!("dry-run: {}", a.argv().join(" "));
        }
    }
    0
}

fn is_light(over: Option<bool>) -> bool {
    over.unwrap_or_else(|| theme::current_theme().shell_mode == ThemeMode::Light)
}

/// Older behaviour for a named way to end the session: one question, nothing without a click.
fn confirm_named(act: Act, light: Option<bool>) -> Option<Act> {
    let _ = i18n::reload_active_locale();
    let (label, question) = match act {
        Act::Restart => (i18n::tr("Restart"), i18n::tr("Restart this PC?")),
        Act::SignOut => (i18n::tr("Sign out"), i18n::tr("Sign out of this session?")),
        _ => (i18n::tr("Shut down"), i18n::tr("Shut down this PC?")),
    };
    let (conn, screen) = x11rb::connect(None).ok()?;
    let mut text = TextEngine::new(None)?;
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen);
    let root = conn.setup().roots[screen].root;
    let opts = nfua_common_rs::dialogs::ConfirmOpts {
        title: label,
        heading: question,
        body: i18n::tr("This closes all open programs. Save your work first."),
        confirm_label: label,
        cancel_label: i18n::tr("Cancel"),
        danger: false,
    };
    nfua_common_rs::dialogs::show_confirm_dialog(&conn, screen, root, &mut text, scale, is_light(light), &opts, &mut || {})
        .then_some(act)
}

// ---------------------------------------------------------------------------
// Layout, palette, drawing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// Something under the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Tile(usize),
    Cancel,
}

/// Device-pixel geometry for one scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub w: i32,
    pub h: i32,
    pub tiles: [Rect; 5],
    pub cancel: Rect,
}

fn px(v: i32, scale: f32) -> i32 {
    (v as f32 * scale).round() as i32
}

pub fn layout(scale: f32) -> Layout {
    let s = |v| px(v, scale);
    let mut tiles = [Rect::default(); 5];
    for (i, t) in tiles.iter_mut().enumerate() {
        let x = PAD + i as i32 * (TILE + TILE_GAP);
        // Both edges rounded on their own, so gaps stay even at fractional scales.
        *t = Rect { x: s(x), y: s(TILE_Y), w: s(x + TILE) - s(x), h: s(TILE_Y + TILE) - s(TILE_Y) };
    }
    let cy = FOOTER_Y + (LOG_H - FOOTER_Y - CANCEL_H) / 2;
    let cx = LOG_W - PAD - CANCEL_W;
    Layout {
        w: s(LOG_W),
        h: s(LOG_H),
        tiles,
        cancel: Rect { x: s(cx), y: s(cy), w: s(cx + CANCEL_W) - s(cx), h: s(cy + CANCEL_H) - s(cy) },
    }
}

impl Layout {
    pub fn hit(&self, x: i32, y: i32) -> Option<Hit> {
        if self.cancel.contains(x, y) {
            return Some(Hit::Cancel);
        }
        self.tiles.iter().position(|r| r.contains(x, y)).map(Hit::Tile)
    }
}

#[derive(Debug, Clone, Copy)]
struct Palette {
    bg: Rgb,
    header: Rgb,
    footer: Rgb,
    divider: Rgb,
    tile: Rgb,
    tile_bdr: Rgb,
    fg: Rgb,
    dim: Rgb,
    key_bg: Rgb,
    key_bdr: Rgb,
    btn: Rgb,
    btn_hover: Rgb,
    btn_bdr: Rgb,
    accent: Rgb,
    light: bool,
}

impl Palette {
    fn new(light: bool, accent_hex: &str) -> Self {
        let raw = theme::hex_to_rgb(accent_hex).unwrap_or((0, 120, 215));
        let mut p = if light {
            Self {
                bg: (243, 243, 243),
                header: (255, 255, 255),
                footer: (235, 235, 235),
                divider: (214, 214, 214),
                tile: (255, 255, 255),
                tile_bdr: (200, 200, 200),
                fg: (18, 18, 18),
                dim: (92, 92, 92),
                key_bg: (240, 240, 240),
                key_bdr: (186, 186, 186),
                btn: (253, 253, 253),
                btn_hover: (229, 241, 251),
                btn_bdr: (173, 173, 173),
                accent: raw,
                light,
            }
        } else {
            Self {
                bg: (32, 32, 32),
                header: (24, 24, 24),
                footer: (26, 26, 26),
                divider: (60, 60, 60),
                tile: (43, 43, 43),
                tile_bdr: (70, 70, 70),
                fg: (242, 242, 242),
                dim: (168, 168, 168),
                key_bg: (32, 32, 32),
                key_bdr: (92, 92, 92),
                btn: (51, 51, 51),
                btn_hover: (66, 66, 66),
                btn_bdr: (96, 96, 96),
                accent: raw,
                light,
            }
        };
        p.accent = theme::ensure_visible_on_bg(raw, p.tile, 3.0);
        p
    }

    fn tint(&self, t: Tint) -> Rgb {
        let raw = match (t, self.light) {
            (Tint::Crimson, false) => (240, 72, 88),
            (Tint::Crimson, true) => (200, 30, 48),
            (Tint::Amber, _) => (245, 166, 35),
            (Tint::Indigo, false) => (140, 150, 255),
            (Tint::Indigo, true) => (79, 70, 229),
            (Tint::Cyan, _) => LOGO_OUTER,
            (Tint::Accent, _) => self.accent,
        };
        theme::ensure_visible_on_bg(raw, self.tile, 3.0)
    }
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let m = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round().clamp(0.0, 255.0) as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

/// What the box shows right now.
#[derive(Debug, Clone)]
pub struct View {
    pub focus: usize,
    pub hover: Option<Hit>,
    /// Mouse button held down on this target.
    pub pressed: Option<Hit>,
    pub light: bool,
    pub accent: String,
    pub version: String,
}

impl View {
    fn shows_pressed(&self, h: Hit) -> bool {
        // Dragged off the target: drawn released, and the release does nothing.
        self.pressed == Some(h) && self.hover == Some(h)
    }

    /// The text of the line under the tiles: what the pointer is on, else the focused tile.
    pub fn description(&self) -> (Option<&'static str>, &'static str) {
        match self.hover {
            Some(Hit::Cancel) => (None, i18n::tr(CANCEL_DESC)),
            Some(Hit::Tile(i)) => (Some(i18n::tr(TILES[i].label)), i18n::tr(TILES[i].desc)),
            None => (Some(i18n::tr(TILES[self.focus].label)), i18n::tr(TILES[self.focus].desc)),
        }
    }

    /// Tile whose colour the description label uses.
    fn described_tile(&self) -> Option<usize> {
        match self.hover {
            Some(Hit::Cancel) => None,
            Some(Hit::Tile(i)) => Some(i),
            None => Some(self.focus),
        }
    }
}

/// Distribution version for the header tag (`VERSION_ID`), e.g. `26.04`.
pub fn version_from_os_release(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let v = l.trim().strip_prefix("VERSION_ID=")?.trim().trim_matches('"').trim();
        (!v.is_empty()).then(|| v.to_string())
    })
}

fn version_tag() -> String {
    fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| version_from_os_release(&t))
        .unwrap_or_else(|| "26.04".into())
}

/// Strict 90-degree 3x3 emblem: plain filled squares, no rounding anywhere.
fn draw_logo(surf: &mut ShmSurface, x: i32, y: i32, size: i32) {
    let gap = (size / 12).max(1);
    let sq = ((size - 2 * gap) / 3).max(1);
    let total = sq * 3 + gap * 2;
    let (x0, y0) = (x + (size - total) / 2, y + (size - total) / 2);
    for r in 0..3 {
        for c in 0..3 {
            let col = if r == 1 && c == 1 { LOGO_CENTER } else { LOGO_OUTER };
            surf.fill_rect(x0 + c * (sq + gap), y0 + r * (sq + gap), sq, sq, col);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn text_in_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    box_y: i32,
    box_h: i32,
    clip: i32,
    s: &str,
    lpx: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) -> i32 {
    let base_y = text.optical_baseline_y(box_y, box_h, lpx, scale, role);
    surf.draw_text(text, x, base_y, clip, s, lpx, scale, role, col)
}

/// Draw the whole box into `surf` (sized to [`layout`]). Returns the layout used.
pub fn render(surf: &mut ShmSurface, text: &mut TextEngine, scale: f32, view: &View) -> Layout {
    let l = layout(scale);
    let s = |v| px(v, scale);
    let pal = Palette::new(view.light, &view.accent);
    let one = s(1).max(1);
    surf.clear(pal.bg);

    // Header: emblem, word mark, version tag, hint.
    let head_h = s(HEADER_H);
    surf.fill_rect(0, 0, l.w, head_h, pal.header);
    let logo = s(30);
    let mid = head_h / 2;
    draw_logo(surf, s(PAD), mid - logo / 2, logo);
    let mut x = s(PAD) + logo + s(12);
    x += text_in_box(surf, text, x, 0, head_h, l.w, "NFUA OS", 20.0, scale, FontRole::UiBold, pal.fg);
    let tag_lpx = 11.0;
    let tw = text.measure_width(&view.version, tag_lpx, scale, FontRole::UiBold);
    let (tx, ty, th) = (x + s(10), mid - s(18) / 2, s(18));
    surf.fill_rect(tx, ty, tw + s(12), th, pal.key_bg);
    surf.stroke_rect(tx, ty, tw + s(12), th, one, pal.key_bdr);
    text_in_box(surf, text, tx + s(6), ty, th, tx + tw + s(12), &view.version, tag_lpx, scale, FontRole::UiBold, pal.dim);
    let hint = i18n::tr(HINT);
    let hint_lpx = 12.0;
    let hw = text.measure_width(hint, hint_lpx, scale, FontRole::UiRegular);
    text_in_box(surf, text, l.w - s(PAD) - hw, 0, head_h, l.w, hint, hint_lpx, scale, FontRole::UiRegular, pal.dim);
    surf.fill_rect(0, head_h, l.w, one, pal.divider);

    // Tiles.
    for (i, (tile, r)) in TILES.iter().zip(l.tiles).enumerate() {
        draw_tile(surf, text, scale, &pal, tile, r, view, i);
    }

    // Live description line.
    let (label, desc) = view.description();
    let desc_lpx = 12.5;
    let desc_y = s(DESC_Y);
    let desc_h = s(DESC_H);
    let label_text = label.map(|t| format!("{t}:  "));
    let lw = label_text.as_deref().map_or(0, |t| text.measure_width(t, desc_lpx, scale, FontRole::UiBold));
    let dw = text.measure_width(desc, desc_lpx, scale, FontRole::UiRegular);
    let mut dx = ((l.w - lw - dw) / 2).max(s(PAD));
    if let (Some(t), Some(i)) = (label_text.as_deref(), view.described_tile()) {
        dx += text_in_box(surf, text, dx, desc_y, desc_h, l.w - s(PAD), t, desc_lpx, scale, FontRole::UiBold, pal.tint(TILES[i].tint));
    }
    let desc_el = text.elide_right(desc, (l.w - s(PAD) - dx).max(16), desc_lpx, scale, FontRole::UiRegular);
    text_in_box(surf, text, dx, desc_y, desc_h, l.w - s(PAD), &desc_el, desc_lpx, scale, FontRole::UiRegular, pal.fg);

    // Footer: key legend and Cancel.
    let foot_y = s(FOOTER_Y);
    surf.fill_rect(0, foot_y, l.w, l.h - foot_y, pal.footer);
    surf.fill_rect(0, foot_y, l.w, one, pal.divider);
    let c = l.cancel;
    let legend = text.elide_right(i18n::tr(LEGEND), (c.x - s(12) - s(PAD)).max(24), 11.5, scale, FontRole::UiRegular);
    text_in_box(surf, text, s(PAD), foot_y, l.h - foot_y, c.x - s(12), &legend, 11.5, scale, FontRole::UiRegular, pal.dim);
    let hover = view.hover == Some(Hit::Cancel);
    let down = view.shows_pressed(Hit::Cancel);
    let bg = if down {
        mix(pal.btn_hover, pal.accent, 0.25)
    } else if hover {
        pal.btn_hover
    } else {
        pal.btn
    };
    surf.fill_rect(c.x, c.y, c.w, c.h, bg);
    surf.stroke_rect(c.x, c.y, c.w, c.h, one, if hover || down { pal.accent } else { pal.btn_bdr });
    let cancel_lbl = i18n::tr("Cancel");
    let btn_lpx = 12.5;
    let bw = text.measure_width(cancel_lbl, btn_lpx, scale, FontRole::UiRegular);
    let off = if down { one } else { 0 };
    text_in_box(surf, text, c.x + (c.w - bw) / 2, c.y + off, c.h, c.x + c.w, cancel_lbl, btn_lpx, scale, FontRole::UiRegular, pal.fg);
    l
}

#[allow(clippy::too_many_arguments)]
fn draw_tile(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    pal: &Palette,
    tile: &Tile,
    r: Rect,
    view: &View,
    i: usize,
) {
    let s = |v| px(v, scale);
    let one = s(1).max(1);
    let tint = pal.tint(tile.tint);
    let hover = view.hover == Some(Hit::Tile(i));
    let focus = view.focus == i;
    let down = view.shows_pressed(Hit::Tile(i));

    let bg = if down {
        mix(pal.tile, tint, 0.24)
    } else if hover {
        mix(pal.tile, tint, 0.11)
    } else if focus {
        mix(pal.tile, tint, 0.05)
    } else {
        pal.tile
    };
    // Hover glow: two fading rings just outside the tile.
    if hover && !down {
        let g = s(3).max(2);
        for k in 1..=g {
            let alpha = (90 * (g - k + 1) / g) as u8;
            let (x, y, w, h) = (r.x - k, r.y - k, r.w + 2 * k, r.h + 2 * k);
            surf.blend_rect(x, y, w, one, tint, alpha);
            surf.blend_rect(x, y + h - one, w, one, tint, alpha);
            surf.blend_rect(x, y + one, one, h - 2 * one, tint, alpha);
            surf.blend_rect(x + w - one, y + one, one, h - 2 * one, tint, alpha);
        }
    }
    surf.fill_rect(r.x, r.y, r.w, r.h, bg);
    if focus {
        surf.stroke_rect(r.x, r.y, r.w, r.h, s(2).max(2), tint);
        surf.fill_rect(r.x, r.y, r.w, s(4).max(3), tint);
    } else {
        surf.stroke_rect(r.x, r.y, r.w, r.h, one, if hover { tint } else { pal.tile_bdr });
    }
    let off = if down { s(1).max(1) } else { 0 };

    // Key cap badge, top right.
    let kc = s(18);
    let (kx, ky) = (r.x + r.w - s(8) - kc, r.y + s(9) + off);
    surf.fill_rect(kx, ky, kc, kc, pal.key_bg);
    surf.stroke_rect(kx, ky, kc, kc, one, if focus || hover { tint } else { pal.key_bdr });
    let key = tile.key.to_string();
    let key_lpx = 10.5;
    let kw = text.measure_width(&key, key_lpx, scale, FontRole::UiBold);
    let key_col = if focus || hover { tint } else { pal.dim };
    text_in_box(surf, text, kx + (kc - kw) / 2, ky, kc, kx + kc, &key, key_lpx, scale, FontRole::UiBold, key_col);

    // Icon.
    let ib = s(36);
    draw_icon(surf, tile.act, r.x + (r.w - ib) / 2, r.y + s(22) + off, ib, tint);

    // Label.
    let lab_lbl = i18n::tr(tile.label);
    let lab_lpx = 13.0;
    let el_lab = text.elide_right(lab_lbl, (r.w - 2 * one).max(8), lab_lpx, scale, FontRole::UiBold);
    let lw = text.measure_width(&el_lab, lab_lpx, scale, FontRole::UiBold);
    let lbl_y = r.y + s(68) + off;
    let lbl_h = (r.y + r.h - lbl_y - s(6)).max(s(18));
    text_in_box(surf, text, r.x + (r.w - lw) / 2, lbl_y, lbl_h, r.x + r.w - one, &el_lab, lab_lpx, scale, FontRole::UiBold, pal.fg);
}

/// Clean geometric icon for `act` inside a `size` square at `(x, y)`.
fn draw_icon(surf: &mut ShmSurface, act: Act, x: i32, y: i32, size: i32, col: Rgb) {
    use tiny_skia::{BlendMode, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};
    let Some(mut pm) = Pixmap::new(size.max(1) as u32, size.max(1) as u32) else { return };
    let b = size as f32;
    let mut paint = Paint::default();
    paint.set_color_rgba8(col.0, col.1, col.2, 255);
    paint.anti_alias = true;
    let clear = Paint {
        blend_mode: BlendMode::Clear,
        anti_alias: true,
        ..Paint::default()
    };
    let stroke = Stroke {
        width: (b * 0.085).max(1.5),
        line_cap: LineCap::Butt,
        line_join: LineJoin::Miter,
        ..Stroke::default()
    };
    let id = Transform::identity();
    // Point on a circle; angle in degrees from 12 o'clock, clockwise.
    let at = |cx: f32, cy: f32, r: f32, deg: f32| {
        let t = deg.to_radians();
        (b * (cx + r * t.sin()), b * (cy - r * t.cos()))
    };
    let arc = |pb: &mut PathBuilder, cx: f32, cy: f32, r: f32, from: f32, to: f32| {
        let steps = 48;
        for k in 0..=steps {
            let (px, py) = at(cx, cy, r, from + (to - from) * k as f32 / steps as f32);
            if k == 0 {
                pb.move_to(px, py);
            } else {
                pb.line_to(px, py);
            }
        }
    };
    let line = |pb: &mut PathBuilder, pts: &[(f32, f32)]| {
        for (k, &(px, py)) in pts.iter().enumerate() {
            if k == 0 {
                pb.move_to(b * px, b * py);
            } else {
                pb.line_to(b * px, b * py);
            }
        }
    };
    match act {
        Act::Shutdown => {
            let mut pb = PathBuilder::new();
            arc(&mut pb, 0.5, 0.54, 0.36, 38.0, 322.0);
            line(&mut pb, &[(0.5, 0.06), (0.5, 0.5)]);
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &paint, &stroke, id, None);
            }
        }
        Act::Restart => {
            let mut pb = PathBuilder::new();
            arc(&mut pb, 0.5, 0.52, 0.36, 60.0, 345.0);
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &paint, &stroke, id, None);
            }
            // Arrow head at the open end, pointing along the turn.
            let t = 345f32.to_radians();
            let (ex, ey) = at(0.5, 0.52, 0.36, 345.0);
            let (dx, dy) = (t.cos(), t.sin());
            let (nx, ny) = (-dy, dx);
            let a = b * 0.17;
            let mut pb = PathBuilder::new();
            pb.move_to(ex + dx * a, ey + dy * a);
            pb.line_to(ex - dx * a * 0.25 + nx * a, ey - dy * a * 0.25 + ny * a);
            pb.line_to(ex - dx * a * 0.25 - nx * a, ey - dy * a * 0.25 - ny * a);
            pb.close();
            if let Some(p) = pb.finish() {
                pm.fill_path(&p, &paint, FillRule::Winding, id, None);
            }
        }
        Act::Sleep => {
            if let Some(p) = PathBuilder::from_circle(b * 0.46, b * 0.54, b * 0.38) {
                pm.fill_path(&p, &paint, FillRule::Winding, id, None);
            }
            if let Some(p) = PathBuilder::from_circle(b * 0.66, b * 0.36, b * 0.32) {
                pm.fill_path(&p, &clear, FillRule::Winding, id, None);
            }
            // Two small square stars, sharp like the emblem.
            for (sx, sy, sz) in [(0.80, 0.10, 0.10), (0.92, 0.30, 0.07)] {
                if let Some(r) = tiny_skia::Rect::from_xywh(b * (sx - sz / 2.0), b * (sy - sz / 2.0), b * sz, b * sz) {
                    pm.fill_rect(r, &paint, id, None);
                }
            }
        }
        Act::SignOut => {
            let mut pb = PathBuilder::new();
            line(&mut pb, &[(0.56, 0.24), (0.56, 0.12), (0.14, 0.12), (0.14, 0.88), (0.56, 0.88), (0.56, 0.76)]);
            line(&mut pb, &[(0.36, 0.5), (0.86, 0.5)]);
            line(&mut pb, &[(0.70, 0.33), (0.88, 0.5), (0.70, 0.67)]);
            if let Some(p) = pb.finish() {
                pm.stroke_path(&p, &paint, &stroke, id, None);
            }
        }
        Act::Lock | Act::SwitchUser => {
            let mut pb = PathBuilder::new();
            arc(&mut pb, 0.5, 0.32, 0.20, 270.0, 450.0);
            // Straight legs down to the body.
            let mut legs = PathBuilder::new();
            line(&mut legs, &[(0.30, 0.32), (0.30, 0.48)]);
            line(&mut legs, &[(0.70, 0.32), (0.70, 0.48)]);
            for p in [pb.finish(), legs.finish()].into_iter().flatten() {
                pm.stroke_path(&p, &paint, &stroke, id, None);
            }
            if let Some(r) = tiny_skia::Rect::from_xywh(b * 0.16, b * 0.46, b * 0.68, b * 0.46) {
                pm.fill_rect(r, &paint, id, None);
            }
            if let Some(r) = tiny_skia::Rect::from_xywh(b * 0.455, b * 0.58, b * 0.09, b * 0.20) {
                pm.fill_rect(r, &clear, id, None);
            }
        }
    }
    blit_premul_pixmap(surf, x, y, &pm);
}

fn render_shot(path: &Path, light: Option<bool>, act: Option<Act>) -> Result<(), String> {
    let scale = shm_surface::detect_scale_strict(None, 0).clamp(1.0, 4.0);
    let mut text = TextEngine::new(None).ok_or("no font")?;
    let l = layout(scale);
    let mut surf = ShmSurface::new_offscreen(l.w as u32, l.h as u32);
    let view = View {
        focus: act.and_then(Act::tile_index).unwrap_or(0),
        hover: None,
        pressed: None,
        light: is_light(light),
        accent: theme::current_theme().accent,
        version: version_tag(),
    };
    render(&mut surf, &mut text, scale, &view);
    surf.save_png(path)
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// What a key press does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCmd {
    Fire(Act),
    FireFocused,
    /// Move focus by this many tiles (wraps).
    Move(i32),
    Focus(usize),
    Cancel,
    Nothing,
}

/// Map a group-0 keysym (the physical key, any layout) and modifiers to a command.
/// A held Alt (left over from Alt+F4) does not block the letters; Ctrl and Super do.
pub fn key_command(keysym: u32, shift: bool, alt: bool, ctrl_or_super: bool) -> KeyCmd {
    match keysym {
        XK_ESCAPE => return KeyCmd::Cancel,
        XK_F4 if alt => return KeyCmd::Cancel,
        _ if ctrl_or_super => return KeyCmd::Nothing,
        XK_RETURN | XK_KP_ENTER | XK_SPACE => return KeyCmd::FireFocused,
        XK_LEFT | XK_UP => return KeyCmd::Move(-1),
        XK_RIGHT | XK_DOWN => return KeyCmd::Move(1),
        XK_TAB => return KeyCmd::Move(if shift { -1 } else { 1 }),
        XK_ISO_LEFT_TAB => return KeyCmd::Move(-1),
        XK_HOME => return KeyCmd::Focus(0),
        XK_END => return KeyCmd::Focus(TILES.len() - 1),
        _ => {}
    }
    let letter = char::from_u32(keysym).map(|c| c.to_ascii_uppercase());
    if letter == Some('U') {
        return KeyCmd::Fire(Act::SwitchUser);
    }
    TILES.iter().find(|t| Some(t.key) == letter).map_or(KeyCmd::Nothing, |t| KeyCmd::Fire(t.act))
}

fn moved(focus: usize, by: i32) -> usize {
    (focus as i32 + by).rem_euclid(TILES.len() as i32) as usize
}

// ---------------------------------------------------------------------------
// Window
// ---------------------------------------------------------------------------

fn instance_files() -> (PathBuf, PathBuf) {
    let dir = paths::runtime_dir();
    (dir.join(format!("{WM_CLASS}.lock")), dir.join(format!("{WM_CLASS}.window")))
}

fn atom(conn: &RustConnection, name: &[u8]) -> Option<u32> {
    Some(conn.intern_atom(false, name).ok()?.reply().ok()?.atom)
}

fn ask_active(conn: &RustConnection, root: Window, win: Window) {
    let Some(a) = atom(conn, b"_NET_ACTIVE_WINDOW") else { return };
    let ev = ClientMessageEvent::new(32, win, a, [1u32, x11rb::CURRENT_TIME, 0, 0, 0]);
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    let _ = conn.send_event(false, root, mask, ev);
}

/// Another box is open: bring it to the front.
fn raise_existing(window_file: &Path) {
    let Some(win) = fs::read_to_string(window_file).ok().and_then(|t| t.trim().parse::<u32>().ok()) else { return };
    let Ok((conn, screen)) = x11rb::connect(None) else { return };
    if conn.get_window_attributes(win).ok().and_then(|c| c.reply().ok()).is_none() {
        return;
    }
    let root = conn.setup().roots[screen].root;
    let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
    ask_active(&conn, root, win);
    let _ = conn.flush();
}

/// Monitor rectangle to centre on: the one under the pointer, else the primary one, else the first.
pub fn pick_monitor(monitors: &[(Rect, bool)], pointer: Option<(i32, i32)>) -> Option<Rect> {
    pointer
        .and_then(|(x, y)| monitors.iter().find(|(r, _)| r.contains(x, y)))
        .or_else(|| monitors.iter().find(|(_, p)| *p))
        .or_else(|| monitors.first())
        .map(|(r, _)| *r)
}

fn target_monitor(conn: &RustConnection, root: Window, screen: Rect) -> Rect {
    let pointer = conn
        .query_pointer(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|p| (i32::from(p.root_x), i32::from(p.root_y)));
    let monitors: Vec<(Rect, bool)> = randr::get_monitors(conn, root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| {
            r.monitors
                .iter()
                .filter(|m| m.width > 0 && m.height > 0)
                .map(|m| {
                    let r = Rect { x: m.x.into(), y: m.y.into(), w: m.width.into(), h: m.height.into() };
                    (r, m.primary)
                })
                .collect()
        })
        .unwrap_or_default();
    pick_monitor(&monitors, pointer).unwrap_or(screen)
}

/// Show the box and wait for a choice. `None` = cancelled.
fn show(focus: usize, light: Option<bool>) -> Option<Act> {
    let (lock_file, window_file) = instance_files();
    let Ok(Some(_lock)) = InstanceLock::acquire_at(&lock_file, std::time::Duration::ZERO) else {
        raise_existing(&window_file);
        return None;
    };
    let (conn, screen_num) = x11rb::connect(None).ok()?;
    let mut text = TextEngine::new(None)?;
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num).clamp(1.0, 4.0);
    let scr = &conn.setup().roots[screen_num];
    let root = scr.root;
    let whole = Rect { x: 0, y: 0, w: scr.width_in_pixels.into(), h: scr.height_in_pixels.into() };
    let mut view = View {
        focus: focus.min(TILES.len() - 1),
        hover: None,
        pressed: None,
        light: is_light(light),
        accent: theme::current_theme().accent,
        version: version_tag(),
    };
    let mut l = layout(scale);
    let mon = target_monitor(&conn, root, whole);
    let (x, y) = (mon.x + (mon.w - l.w) / 2, mon.y + (mon.h - l.h) / 2);
    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let (w, h) = (l.w as u32, l.h as u32);
    let zw = window_geom::create_zero_flicker_window(&conn, screen_num, x, y, w, h, w, h, Some((w, h)), mask).ok()?;
    let win = zw.window;
    window_geom::set_window_title(&conn, win, i18n::tr(TITLE));
    window_geom::set_wm_class(&conn, win, WM_CLASS, WM_CLASS);
    window_geom::set_wm_pid(&conn, win);
    if let (Some(wt), Some(dlg)) = (atom(&conn, b"_NET_WM_WINDOW_TYPE"), atom(&conn, b"_NET_WM_WINDOW_TYPE_DIALOG")) {
        let _ = conn.change_property32(PropMode::REPLACE, win, wt, AtomEnum::ATOM, &[dlg]);
    }
    if let (Some(st), Some(above)) = (atom(&conn, b"_NET_WM_STATE"), atom(&conn, b"_NET_WM_STATE_ABOVE")) {
        let _ = conn.change_property32(PropMode::REPLACE, win, st, AtomEnum::ATOM, &[above]);
    }
    let _ = fs::write(&window_file, win.to_string());

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, w, h);
    let keys = PhysicalKeys::from_connection(&conn);
    l = render(&mut surf, &mut text, scale, &view);
    let _ = conn.map_window(win);
    ask_active(&conn, root, win);
    let _ = surf.present(&conn, win, zw.gc, zw.depth);
    let _ = conn.flush();

    let mut chosen: Option<Act> = None;
    'outer: while let Ok(first) = conn.wait_for_event() {
        let mut ev = Some(first);
        let mut dirty = false;
        while let Some(e) = ev.take() {
            match e {
                Event::Expose(x) if x.window == win && x.count == 0 => dirty = true,
                Event::MapNotify(m) if m.window == win => {
                    let _ = conn.set_input_focus(InputFocus::PARENT, win, x11rb::CURRENT_TIME);
                }
                Event::ClientMessage(cm) if cm.window == win => {
                    if cm.type_ == zw.wm_protocols && cm.data.as_data32()[0] == zw.wm_delete_window {
                        break 'outer;
                    }
                }
                Event::MotionNotify(m) if m.event == win => {
                    let hit = l.hit(m.event_x.into(), m.event_y.into());
                    if hit != view.hover {
                        view.hover = hit;
                        dirty = true;
                    }
                }
                Event::LeaveNotify(e) if e.event == win => {
                    if view.hover.take().is_some() {
                        dirty = true;
                    }
                }
                Event::ButtonPress(b) if b.event == win && b.detail == 1 => {
                    view.hover = l.hit(b.event_x.into(), b.event_y.into());
                    view.pressed = view.hover;
                    if let Some(Hit::Tile(i)) = view.pressed {
                        view.focus = i;
                    }
                    dirty = true;
                }
                Event::ButtonRelease(b) if b.event == win && b.detail == 1 => {
                    let at = l.hit(b.event_x.into(), b.event_y.into());
                    let was = view.pressed.take();
                    dirty = true;
                    if was.is_some() && at == was {
                        match at {
                            Some(Hit::Tile(i)) => {
                                chosen = Some(TILES[i].act);
                                break 'outer;
                            }
                            Some(Hit::Cancel) => break 'outer,
                            None => {}
                        }
                    }
                }
                Event::KeyPress(k) if k.event == win => {
                    let st = u16::from(k.state);
                    let has = |m: KeyButMask| st & u16::from(m) != 0;
                    let cmd = key_command(
                        keys.group0_keysym(k.detail),
                        has(KeyButMask::SHIFT),
                        has(KeyButMask::MOD1),
                        has(KeyButMask::CONTROL) || has(KeyButMask::MOD4),
                    );
                    match cmd {
                        KeyCmd::Cancel => break 'outer,
                        KeyCmd::Fire(a) => {
                            chosen = Some(a);
                            if let Some(i) = a.tile_index() {
                                view.focus = i;
                            }
                            break 'outer;
                        }
                        KeyCmd::FireFocused => {
                            chosen = Some(TILES[view.focus].act);
                            break 'outer;
                        }
                        KeyCmd::Move(by) => {
                            view.focus = moved(view.focus, by);
                            view.hover = None;
                            dirty = true;
                        }
                        KeyCmd::Focus(i) => {
                            view.focus = i;
                            view.hover = None;
                            dirty = true;
                        }
                        KeyCmd::Nothing => {}
                    }
                }
                _ => {}
            }
            ev = conn.poll_for_event().ok().flatten();
        }
        if dirty {
            l = render(&mut surf, &mut text, scale, &view);
            let _ = surf.present(&conn, win, zw.gc, zw.depth);
            let _ = conn.flush();
        }
    }

    // Gone from the screen before anything runs (a lock screen needs the keyboard at once).
    let _ = conn.unmap_window(win);
    surf.release(&conn);
    let _ = conn.free_gc(zw.gc);
    let _ = conn.destroy_window(win);
    let _ = conn.sync();
    let _ = fs::remove_file(&window_file);
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn five_tiles_in_order_with_their_keys() {
        let keys: String = TILES.iter().map(|t| t.key).collect();
        assert_eq!(keys, "SRZLK");
        assert_eq!(TILES[0].act, Act::Shutdown, "Shut down is first and focused by default");
        assert!(TILES.iter().all(|t| !t.desc.is_empty() && !t.label.is_empty()));
    }

    #[test]
    fn letters_fire_at_once_from_the_physical_key() {
        let k = |c: char| key_command(c as u32, false, false, false);
        assert_eq!(k('s'), KeyCmd::Fire(Act::Shutdown));
        assert_eq!(k('r'), KeyCmd::Fire(Act::Restart));
        assert_eq!(k('z'), KeyCmd::Fire(Act::Sleep));
        assert_eq!(k('l'), KeyCmd::Fire(Act::SignOut));
        assert_eq!(k('k'), KeyCmd::Fire(Act::Lock));
        assert_eq!(k('u'), KeyCmd::Fire(Act::SwitchUser));
        assert_eq!(k('S'), KeyCmd::Fire(Act::Shutdown));
        assert_eq!(k('q'), KeyCmd::Nothing);
        // Alt still held from Alt+F4 does not block; Ctrl / Super do.
        assert_eq!(key_command('s' as u32, false, true, false), KeyCmd::Fire(Act::Shutdown));
        assert_eq!(key_command('s' as u32, false, false, true), KeyCmd::Nothing);
    }

    #[test]
    fn enter_space_navigation_and_cancel() {
        let k = |ks: u32, shift: bool, alt: bool| key_command(ks, shift, alt, false);
        assert_eq!(k(XK_RETURN, false, false), KeyCmd::FireFocused);
        assert_eq!(k(XK_KP_ENTER, false, false), KeyCmd::FireFocused);
        assert_eq!(k(XK_SPACE, false, false), KeyCmd::FireFocused);
        assert_eq!(k(XK_RIGHT, false, false), KeyCmd::Move(1));
        assert_eq!(k(XK_LEFT, false, false), KeyCmd::Move(-1));
        assert_eq!(k(XK_TAB, false, false), KeyCmd::Move(1));
        assert_eq!(k(XK_TAB, true, false), KeyCmd::Move(-1));
        assert_eq!(k(XK_ISO_LEFT_TAB, true, false), KeyCmd::Move(-1));
        assert_eq!(k(XK_ESCAPE, false, false), KeyCmd::Cancel);
        assert_eq!(k(XK_F4, false, true), KeyCmd::Cancel);
        assert_eq!(k(XK_F4, false, false), KeyCmd::Nothing);
        assert_eq!(moved(0, -1), 4);
        assert_eq!(moved(4, 1), 0);
        assert_eq!(moved(2, 1), 3);
    }

    #[test]
    fn every_tile_runs_a_real_command() {
        assert_eq!(Act::Sleep.argv(), words(&["systemctl", "suspend"]));
        assert_eq!(Act::Lock.argv(), words(&["nfua-lockscreen", "--lock"]));
        assert_eq!(Act::SwitchUser.argv(), words(&["nfua-lockscreen", "--switch-user"]));
        for (a, how) in [(Act::Shutdown, Leave::Poweroff), (Act::Restart, Leave::Reboot), (Act::SignOut, Leave::Logout)] {
            assert_eq!(a.leave(), Some(how));
            assert!(!a.argv().is_empty());
        }
        for t in TILES {
            assert!(!t.act.argv().is_empty(), "{:?}", t.act);
        }
    }

    #[test]
    fn action_words_and_arguments() {
        assert_eq!(Act::from_word("reboot"), Some(Act::Restart));
        assert_eq!(Act::from_word("logout"), Some(Act::SignOut));
        assert_eq!(Act::from_word("poweroff"), Some(Act::Shutdown));
        assert_eq!(Act::from_word("suspend"), Some(Act::Sleep));
        assert_eq!(Act::from_word("switch-user"), Some(Act::SwitchUser));
        assert_eq!(Act::from_word("nope"), None);
        let a = |v: &[&str]| parse_args(&words(v));
        assert_eq!(a(&[]), Ok(DialogArgs::default()));
        assert_eq!(a(&["restart"]).unwrap().action.as_deref(), Some("restart"));
        let shot = a(&["--shot", "/tmp/x.png", "--theme", "light"]).unwrap();
        assert_eq!(shot.shot, Some(PathBuf::from("/tmp/x.png")));
        assert_eq!(shot.light, Some(true));
        assert_eq!(a(&["--theme", "dark", "--dry-run"]).unwrap().light, Some(false));
        assert!(a(&["--dry-run"]).unwrap().dry_run);
        assert!(a(&["--shot"]).is_err());
        assert!(a(&["--theme", "blue"]).is_err());
        assert!(a(&["a", "b"]).is_err());
        assert!(a(&["--what"]).is_err());
    }

    #[test]
    fn layout_fits_one_row_and_hits() {
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let l = layout(scale);
            assert_eq!((l.w, l.h), (px(LOG_W, scale), px(LOG_H, scale)));
            for pair in l.tiles.windows(2) {
                assert!(pair[0].x + pair[0].w < pair[1].x, "gap between tiles at {scale}");
                assert_eq!(pair[0].y, pair[1].y, "one row");
            }
            let last = l.tiles[4];
            assert!(last.x + last.w <= l.w - px(PAD, scale) + 1);
            assert!(l.cancel.x + l.cancel.w <= l.w && l.cancel.y + l.cancel.h <= l.h);
            let t2 = l.tiles[2];
            assert_eq!(l.hit(t2.x + 1, t2.y + 1), Some(Hit::Tile(2)));
            assert_eq!(l.hit(l.cancel.x + 2, l.cancel.y + 2), Some(Hit::Cancel));
            assert_eq!(l.hit(1, 1), None);
        }
    }

    #[test]
    fn description_follows_hover_then_focus_and_drag_off_shows_released() {
        let _lg = crate::tests::LocaleTestGuard::acquire("en");
        let mut v = View {
            focus: 0,
            hover: None,
            pressed: None,
            light: false,
            accent: "#0078d7".into(),
            version: "26.04".into(),
        };
        assert_eq!(v.description(), (Some("Shut down"), TILES[0].desc));
        v.hover = Some(Hit::Tile(2));
        assert_eq!(v.description().1, TILES[2].desc);
        v.hover = Some(Hit::Cancel);
        assert_eq!(v.description(), (None, CANCEL_DESC));
        v.pressed = Some(Hit::Tile(1));
        v.hover = Some(Hit::Tile(1));
        assert!(v.shows_pressed(Hit::Tile(1)));
        v.hover = Some(Hit::Tile(3));
        assert!(!v.shows_pressed(Hit::Tile(1)), "dragged off");
    }

    #[test]
    fn monitor_under_pointer_then_primary() {
        let a = Rect { x: 0, y: 0, w: 1920, h: 1080 };
        let b = Rect { x: 1920, y: 0, w: 3840, h: 2160 };
        let mons = [(a, false), (b, true)];
        assert_eq!(pick_monitor(&mons, Some((100, 100))), Some(a));
        assert_eq!(pick_monitor(&mons, Some((3000, 100))), Some(b));
        assert_eq!(pick_monitor(&mons, None), Some(b));
        assert_eq!(pick_monitor(&mons, Some((-5, -5))), Some(b));
        assert_eq!(pick_monitor(&[(a, false)], None), Some(a));
        assert_eq!(pick_monitor(&[], None), None);
    }

    #[test]
    fn version_tag_from_os_release() {
        assert_eq!(version_from_os_release("NAME=x\nVERSION_ID=\"26.04\"\n").as_deref(), Some("26.04"));
        assert_eq!(version_from_os_release("VERSION_ID=1.2").as_deref(), Some("1.2"));
        assert_eq!(version_from_os_release("VERSION_ID=\"\"\nNAME=x"), None);
    }

    #[test]
    fn logo_is_nine_sharp_squares_in_two_colours() {
        let mut surf = ShmSurface::new_offscreen(64, 64);
        surf.clear((0, 0, 0));
        draw_logo(&mut surf, 2, 2, 60);
        let px = surf.pixels();
        let at = |x: usize, y: usize| {
            let o = (y * 64 + x) * 4;
            (px[o + 2], px[o + 1], px[o])
        };
        let (gap, sq) = (60 / 12, (60 - 2 * (60 / 12)) / 3);
        let total = sq * 3 + gap * 2;
        let x0 = 2 + (60 - total) / 2;
        let x0 = x0 as usize;
        let (sq, gap) = (sq as usize, gap as usize);
        // Every corner pixel of every square is filled: zero rounding.
        for r in 0..3 {
            for c in 0..3 {
                let want = if r == 1 && c == 1 { LOGO_CENTER } else { LOGO_OUTER };
                let (x, y) = (x0 + c * (sq + gap), x0 + r * (sq + gap));
                for (cx, cy) in [(x, y), (x + sq - 1, y), (x, y + sq - 1), (x + sq - 1, y + sq - 1)] {
                    assert_eq!(at(cx, cy), want, "square {r},{c} corner {cx},{cy}");
                }
            }
        }
        assert_eq!(at(x0 + sq, x0), (0, 0, 0), "gap between squares");
    }

    #[test]
    fn renders_both_themes_offscreen() {
        let Some(mut text) = TextEngine::new(None) else { return };
        for light in [false, true] {
            let l = layout(2.0);
            let mut surf = ShmSurface::new_offscreen(l.w as u32, l.h as u32);
            let view = View {
                focus: 0,
                hover: Some(Hit::Tile(1)),
                pressed: None,
                light,
                accent: "#0078d7".into(),
                version: "26.04".into(),
            };
            render(&mut surf, &mut text, 2.0, &view);
            let px = surf.pixels();
            let distinct: std::collections::HashSet<[u8; 4]> =
                px.as_chunks::<4>().0.iter().map(|c| [c[0], c[1], c[2], c[3]]).collect();
            assert!(distinct.len() > 20, "drawn something ({light})");
        }
    }
}
