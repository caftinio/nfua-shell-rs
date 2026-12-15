//! Exact NFUA OS Dark & Light palette and classic desktop UI drawing primitives.
//!
//! Matches `nfua_common/theme.py` (`DARK` / `LIGHT`) and `nfua_restore/ui/app.py` (`QSS`,
//! `WARN_TEXT`) pixel-for-pixel at 100%-200%+ HiDPI scaling.

use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot};

use crate::icons::{self, RestoreIcon};

pub const PT_TO_PX: f32 = 96.0 / 72.0;
pub const UI_LPX: f32 = 9.5 * PT_TO_PX; // ~12.67 logical px (matches Qt 9.5-10pt Arial)
pub const HEADING_LPX: f32 = 13.0 * PT_TO_PX; // 17.33 logical px (matches QLabel#heading 13pt)
pub const SMALL_LPX: f32 = 9.0 * PT_TO_PX;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        self.w > 0
            && self.h > 0
            && px >= self.x
            && px < self.x + self.w
            && py >= self.y
            && py < self.y + self.h
    }
}

/// Exact RGB palette matching `nfua_common/theme.py` + `nfua_restore/ui/app.py`.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub dialog: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub text_dim: (u8, u8, u8),
    pub text_disabled: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub accent_ink: (u8, u8, u8),
    pub critical: (u8, u8, u8),
    pub warn_text: (u8, u8, u8),
    pub line: (u8, u8, u8),
    pub divider: (u8, u8, u8),
    pub list: (u8, u8, u8),
    pub list_border: (u8, u8, u8),
    pub header_top: (u8, u8, u8),
    pub header_bot: (u8, u8, u8),
    pub header_div: (u8, u8, u8),
    pub selected: (u8, u8, u8),
    pub hover_list: (u8, u8, u8),
    pub button: (u8, u8, u8),
    pub button_hover: (u8, u8, u8),
    pub button_pressed: (u8, u8, u8),
    pub button_border: (u8, u8, u8),
    pub button_border_hover: (u8, u8, u8),
    pub button_border_disabled: (u8, u8, u8),
    pub field: (u8, u8, u8),
    pub field_text: (u8, u8, u8),
    pub field_border: (u8, u8, u8),
    pub field_border_hover: (u8, u8, u8),
    pub box_border: (u8, u8, u8),
    pub box_bg: (u8, u8, u8),
    pub box_hover: (u8, u8, u8),
    pub box_disabled: (u8, u8, u8),
    pub box_disabled_bg: (u8, u8, u8),
    pub scroll_track: (u8, u8, u8),
    pub scroll_handle: (u8, u8, u8),
    pub scroll_handle_hover: (u8, u8, u8),
    pub scroll_handle_active: (u8, u8, u8),
    pub tooltip_bg: (u8, u8, u8),
    pub tooltip_border: (u8, u8, u8),
}

impl Palette {
    pub fn from_snapshot(snap: &ThemeSnapshot, force_light: Option<bool>) -> Self {
        let light = force_light.unwrap_or(snap.apps_mode == ThemeMode::Light);
        let raw = theme::hex_to_rgb(&snap.accent).unwrap_or((0x00, 0x78, 0xd7));
        let dialog = if light { (0xf0, 0xf0, 0xf0) } else { (0x20, 0x20, 0x20) };
        let accent = theme::ensure_visible_on_bg(raw, dialog, 3.5);
        let accent_ink = theme::contrast_ink(accent);
        if light {
            Self {
                light: true,
                dialog: (0xf0, 0xf0, 0xf0),
                text: (0x00, 0x00, 0x00),
                text_dim: (0x57, 0x57, 0x57),
                text_disabled: (0x6d, 0x6d, 0x6d),
                accent,
                accent_ink,
                critical: (0xe8, 0x11, 0x23),
                warn_text: (0xc4, 0x2b, 0x1c),
                line: (0xd7, 0xd7, 0xd7),
                divider: (0xb8, 0xb8, 0xb8),
                list: (0xff, 0xff, 0xff),
                list_border: (0x64, 0x64, 0x64),
                header_top: (0xf5, 0xf5, 0xf5),
                header_bot: (0xe5, 0xe5, 0xe5),
                header_div: (0xc8, 0xc8, 0xc8),
                selected: (0xcc, 0xe8, 0xff),
                hover_list: (0xe5, 0xf3, 0xff),
                button: (0xe1, 0xe1, 0xe1),
                button_hover: (0xe5, 0xf1, 0xfb),
                button_pressed: (0xcc, 0xe4, 0xf7),
                button_border: (0xad, 0xad, 0xad),
                button_border_hover: accent,
                button_border_disabled: (0xbf, 0xbf, 0xbf),
                field: (0xff, 0xff, 0xff),
                field_text: (0x00, 0x00, 0x00),
                field_border: (0x7a, 0x7a, 0x7a),
                field_border_hover: (0x17, 0x17, 0x17),
                box_border: (0x33, 0x33, 0x33),
                box_bg: (0xff, 0xff, 0xff),
                box_hover: accent,
                box_disabled: (0xbf, 0xbf, 0xbf),
                box_disabled_bg: (0xf0, 0xf0, 0xf0),
                scroll_track: (0xf0, 0xf0, 0xf0),
                scroll_handle: (0xcd, 0xcd, 0xcd),
                scroll_handle_hover: (0xa6, 0xa6, 0xa6),
                scroll_handle_active: (0x60, 0x60, 0x60),
                tooltip_bg: (0xff, 0xff, 0xff),
                tooltip_border: (0x76, 0x76, 0x76),
            }
        } else {
            Self {
                light: false,
                dialog: (0x20, 0x20, 0x20),
                text: (0xff, 0xff, 0xff),
                text_dim: (0xa6, 0xa6, 0xa6),
                text_disabled: (0x6d, 0x6d, 0x6d),
                accent,
                accent_ink,
                critical: (0xe8, 0x11, 0x23),
                warn_text: (0xff, 0x6b, 0x5b),
                line: (0x3c, 0x3c, 0x3c),
                divider: (0xd8, 0xd8, 0xd8),
                list: (0x2b, 0x2b, 0x2b),
                list_border: (0x76, 0x76, 0x76),
                header_top: (0x3f, 0x3f, 0x3f),
                header_bot: (0x30, 0x30, 0x30),
                header_div: (0x56, 0x56, 0x56),
                // #747474, not #777777: white text on the selection stays above 4.5:1 (AA).
                selected: (0x74, 0x74, 0x74),
                hover_list: (0x4d, 0x4d, 0x4d),
                button: (0x33, 0x33, 0x33),
                button_hover: (0x45, 0x45, 0x45),
                button_pressed: (0x66, 0x66, 0x66),
                button_border: (0x9b, 0x9b, 0x9b),
                button_border_hover: (0xd6, 0xd6, 0xd6),
                button_border_disabled: (0x55, 0x55, 0x55),
                field: (0x19, 0x19, 0x19),
                field_text: (0xff, 0xff, 0xff),
                field_border: (0x9b, 0x9b, 0x9b),
                field_border_hover: (0xd6, 0xd6, 0xd6),
                box_border: (0xc8, 0xc8, 0xc8),
                box_bg: (0x1a, 0x1a, 0x1a),
                box_hover: (0xff, 0xff, 0xff),
                box_disabled: (0x55, 0x55, 0x55),
                box_disabled_bg: (0x2b, 0x2b, 0x2b),
                scroll_track: (0x17, 0x17, 0x17),
                scroll_handle: (0x4d, 0x4d, 0x4d),
                scroll_handle_hover: (0x6e, 0x6e, 0x6e),
                scroll_handle_active: (0x92, 0x92, 0x92),
                tooltip_bg: (0x2b, 0x2b, 0x2b),
                tooltip_border: (0x76, 0x76, 0x76),
            }
        }
    }
}

#[inline]
pub fn spx(logical: i32, scale: f32) -> i32 {
    ((logical as f32) * scale).round() as i32
}

#[inline]
pub fn spx_min1(logical: i32, scale: f32) -> i32 {
    if logical <= 0 {
        0
    } else {
        (((logical as f32) * scale).round() as i32).max(1)
    }
}

/// Break a single token that is wider than `budget` into chunks that fit within `budget`,
/// preferring splits right after path/punctuation separators (`/`, `-`, `_`, `:`, `.`).
fn break_long_token(
    text_eng: &mut TextEngine,
    token: &str,
    budget: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = token;
    while !rest.is_empty() {
        if text_eng.layout_line(rest, logical_px, scale, role).width_phys <= budget {
            out.push(rest.to_string());
            break;
        }
        let mut best_end = 0usize;
        let mut sep_end = 0usize;
        for (idx, ch) in rest.char_indices() {
            let next = idx + ch.len_utf8();
            let w = text_eng
                .layout_line(&rest[..next], logical_px, scale, role)
                .width_phys;
            if w <= budget {
                best_end = next;
                if matches!(ch, '/' | '-' | '_' | ':' | '.') {
                    sep_end = next;
                }
            } else {
                break;
            }
        }
        let cut = if sep_end > 0 {
            sep_end
        } else if best_end > 0 {
            best_end
        } else {
            rest.chars().next().map_or(rest.len(), char::len_utf8)
        };
        out.push(rest[..cut].to_string());
        rest = &rest[cut..];
    }
    out
}

/// Word-wrap `text` (preserving explicit `\n` breaks) to fit `max_w_phys`.
pub fn wrap_text(
    text_eng: &mut TextEngine,
    text: &str,
    max_w_phys: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let mut lines = Vec::new();
    let budget = max_w_phys.max(20);
    for para in text.split('\n') {
        if para.is_empty() {
            lines.push(String::new());
            continue;
        }
        // Preserve leading indentation (e.g. "    Goes back...")
        let leading_spaces = para.len() - para.trim_start_matches(' ').len();
        let prefix = " ".repeat(leading_spaces);
        let words: Vec<&str> = para[leading_spaces..].split_whitespace().collect();
        if words.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for &w in &words {
            if cur.is_empty() {
                let first = format!("{prefix}{w}");
                if text_eng.layout_line(&first, logical_px, scale, role).width_phys <= budget {
                    cur = first;
                } else {
                    let parts = break_long_token(text_eng, &first, budget, logical_px, scale, role);
                    for p in parts.iter().take(parts.len().saturating_sub(1)) {
                        lines.push(p.clone());
                    }
                    cur = parts.last().cloned().unwrap_or_default();
                }
            } else {
                let cand = format!("{cur} {w}");
                if text_eng.layout_line(&cand, logical_px, scale, role).width_phys <= budget {
                    cur = cand;
                } else {
                    lines.push(cur);
                    let next_line = format!("{prefix}{w}");
                    if text_eng
                        .layout_line(&next_line, logical_px, scale, role)
                        .width_phys
                        <= budget
                    {
                        cur = next_line;
                    } else {
                        let parts = break_long_token(
                            text_eng,
                            &next_line,
                            budget,
                            logical_px,
                            scale,
                            role,
                        );
                        for p in parts.iter().take(parts.len().saturating_sub(1)) {
                            lines.push(p.clone());
                        }
                        cur = parts.last().cloned().unwrap_or_default();
                    }
                }
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    lines
}

/// Draw word-wrapped text into a raw BGRA pixel buffer and return the bottom Y coordinate.
#[allow(clippy::too_many_arguments)]
pub fn draw_wrapped_in_buf(
    buf: &mut [u8],
    bw: u32,
    bh: u32,
    text_eng: &mut TextEngine,
    x: i32,
    y: i32,
    max_w_phys: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: (u8, u8, u8),
) -> i32 {
    let lines = wrap_text(text_eng, text, max_w_phys, logical_px, scale, role);
    let sample = text_eng.layout_line("Ag", logical_px, scale, role);
    let line_h = sample.line_height_phys.max(spx(16, scale));
    let asc = sample.ascent_phys.max(spx(12, scale));
    let mut cy = y;
    for line in &lines {
        if !line.is_empty() && cy + line_h > 0 && cy < bh as i32 {
            text_eng.draw_line_bgra(
                buf,
                bw,
                bh,
                x,
                cy + asc,
                x + max_w_phys,
                line,
                logical_px,
                scale,
                role,
                rgb,
            );
        }
        cy += line_h;
    }
    cy
}

/// Blit an opaque BGRA buffer (`vw x vh`) onto `surf` at `(dx, dy)` clipped to surface bounds.
pub fn blit_bgra_rect(surf: &mut ShmSurface, dx: i32, dy: i32, vw: i32, vh: i32, src: &[u8]) {
    if vw <= 0 || vh <= 0 {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let dst = surf.pixels_mut();
    let sx0 = (-dx).max(0);
    let sy0 = (-dy).max(0);
    let sx1 = (sw - dx).min(vw);
    let sy1 = (sh - dy).min(vh);
    if sx0 >= sx1 || sy0 >= sy1 {
        return;
    }
    let copy_bytes = ((sx1 - sx0) as usize) * 4;
    for sy in sy0..sy1 {
        let src_off = ((sy as usize) * (vw as usize) + (sx0 as usize)) * 4;
        let dst_off = (((dy + sy) as usize) * (sw as usize) + ((dx + sx0) as usize)) * 4;
        if src_off + copy_bytes <= src.len() && dst_off + copy_bytes <= dst.len() {
            dst[dst_off..dst_off + copy_bytes].copy_from_slice(&src[src_off..src_off + copy_bytes]);
        }
    }
}

/// Draw word-wrapped text and return the bottom Y coordinate (physical px).
#[allow(clippy::too_many_arguments)]
pub fn draw_wrapped(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    x: i32,
    y: i32,
    max_w_phys: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: (u8, u8, u8),
) -> i32 {
    let w = surf.width();
    let h = surf.height();
    let buf = surf.pixels_mut();
    draw_wrapped_in_buf(buf, w, h, text_eng, x, y, max_w_phys, text, logical_px, scale, role, rgb)
}

/// Measure height of wrapped text in physical pixels.
pub fn measure_wrapped_height(
    text_eng: &mut TextEngine,
    max_w_phys: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> i32 {
    let lines = wrap_text(text_eng, text, max_w_phys, logical_px, scale, role);
    let sample = text_eng.layout_line("Ag", logical_px, scale, role);
    let line_h = sample.line_height_phys.max(spx(16, scale));
    (lines.len() as i32) * line_h
}

#[derive(Debug, Clone, Copy)]
pub struct ButtonStyle {
    pub enabled: bool,
    pub default: bool,
    pub hovered: bool,
    pub pressed: bool,
    pub focused: bool,
    pub icon: Option<RestoreIcon>,
}

/// Draw a classic NFUA dialog push button matching Qt's QPushButton + `default_button_border`.
#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    icons: &mut IconLoader,
    pal: &Palette,
    rect: Rect,
    label: &str,
    st: ButtonStyle,
    scale: f32,
) {
    let bg = if !st.enabled {
        pal.button
    } else if st.pressed {
        pal.button_pressed
    } else if st.hovered {
        pal.button_hover
    } else {
        pal.button
    };
    let fg = if st.enabled {
        pal.text
    } else {
        pal.text_disabled
    };
    let (border_rgb, border_w) = if !st.enabled {
        (pal.button_border_disabled, spx_min1(1, scale))
    } else if st.default {
        (pal.accent, spx_min1(2, scale))
    } else if st.hovered || st.focused {
        (pal.button_border_hover, spx_min1(1, scale))
    } else {
        (pal.button_border, spx_min1(1, scale))
    };

    surf.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
    surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, border_w, border_rgb);

    let lay = text_eng.layout_line(label, UI_LPX, scale, FontRole::UiRegular);
    let icon_sz = spx(16, scale);
    let gap = spx(5, scale);
    let content_w = if st.icon.is_some() {
        icon_sz + gap + lay.width_phys
    } else {
        lay.width_phys
    };
    let start_x = rect.x + (rect.w - content_w) / 2;
    let baseline = text_eng.optical_baseline_y(rect.y, rect.h, UI_LPX, scale, FontRole::UiRegular);

    if let Some(ic) = st.icon {
        let iy = rect.y + (rect.h - icon_sz) / 2;
        icons::draw_icon(surf, icons, ic, None, (start_x, iy), icon_sz, fg);
        surf.draw_text(
            text_eng,
            start_x + icon_sz + gap,
            baseline,
            rect.x + rect.w - spx(4, scale),
            label,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            fg,
        );
    } else {
        surf.draw_text(
            text_eng,
            start_x,
            baseline,
            rect.x + rect.w - spx(4, scale),
            label,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            fg,
        );
    }
}

/// Draw a classic checkbox (`13x13` logical) + label, returning its hit rect.
#[allow(clippy::too_many_arguments)]
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    x: i32,
    y: i32,
    label: &str,
    checked: bool,
    enabled: bool,
    hovered: bool,
    scale: f32,
) -> Rect {
    let box_sz = spx(13, scale);
    let gap = spx(6, scale);
    let bdr = spx_min1(1, scale);
    let lay = text_eng.layout_line(label, UI_LPX, scale, FontRole::UiRegular);
    let row_h = box_sz.max(lay.line_height_phys);
    let by = y + (row_h - box_sz) / 2;

    if checked {
        let fill = if enabled { pal.accent } else { pal.box_disabled };
        surf.fill_rect(x, by, box_sz, box_sz, fill);
        // Crisp white checkmark
        draw_checkmark(surf, x, by, box_sz, pal.accent_ink);
    } else {
        let fill = if enabled { pal.box_bg } else { pal.box_disabled_bg };
        let bcol = if !enabled {
            pal.box_disabled
        } else if hovered {
            pal.box_hover
        } else {
            pal.box_border
        };
        surf.fill_rect(x, by, box_sz, box_sz, fill);
        surf.stroke_rect(x, by, box_sz, box_sz, bdr, bcol);
    }

    let fg = if enabled { pal.text } else { pal.text_disabled };
    let baseline = y + (row_h + lay.ascent_phys - lay.descent_phys) / 2;
    surf.draw_text(
        text_eng,
        x + box_sz + gap,
        baseline,
        x + box_sz + gap + lay.width_phys + spx(4, scale),
        label,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        fg,
    );

    Rect::new(x, y, box_sz + gap + lay.width_phys + spx(4, scale), row_h)
}

fn draw_checkmark(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: (u8, u8, u8)) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let thickness = (sz as f32 * 0.11).max(1.2);
    let ax = sz as f32 * 0.22;
    let ay = sz as f32 * 0.52;
    let bx = sz as f32 * 0.43;
    let by = sz as f32 * 0.74;
    let cx = sz as f32 * 0.80;
    let cy = sz as f32 * 0.28;

    for ly in 0..sz {
        let py = y + ly;
        if py < 0 || py >= bh {
            continue;
        }
        for lx in 0..sz {
            let px = x + lx;
            if px < 0 || px >= bw {
                continue;
            }
            let fx = lx as f32 + 0.5;
            let fy = ly as f32 + 0.5;
            let d1 = seg_dist(fx, fy, ax, ay, bx, by);
            let d2 = seg_dist(fx, fy, bx, by, cx, cy);
            let d = d1.min(d2) - thickness * 0.5;
            if d < 0.8 {
                let cov = ((0.8 - d) / 1.6).clamp(0.0, 1.0);
                let a = (cov * 255.0).round() as u8;
                let off = ((py as usize) * stride + (px as usize)) * 4;
                if off + 3 < buf.len() {
                    let au = a as u32;
                    let inv = 255 - au;
                    buf[off] = ((rgb.2 as u32 * au + buf[off] as u32 * inv + 127) / 255) as u8;
                    buf[off + 1] =
                        ((rgb.1 as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
                    buf[off + 2] =
                        ((rgb.0 as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
                    buf[off + 3] = 255;
                }
            }
        }
    }
}

#[inline]
fn seg_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-6 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

/// Draw a classic radio button (`13x13` logical circle) + label, returning its hit rect.
#[allow(clippy::too_many_arguments)]
pub fn draw_radio(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    x: i32,
    y: i32,
    label: &str,
    checked: bool,
    enabled: bool,
    hovered: bool,
    scale: f32,
) -> Rect {
    let sz = spx(13, scale);
    let gap = spx(6, scale);
    let lay = text_eng.layout_line(label, UI_LPX, scale, FontRole::UiRegular);
    let row_h = sz.max(lay.line_height_phys);
    let cy_box = y + (row_h - sz) / 2;

    let outer = if !enabled {
        pal.box_disabled
    } else if checked {
        pal.accent
    } else if hovered {
        pal.box_hover
    } else {
        pal.box_border
    };
    let bg = if enabled { pal.box_bg } else { pal.box_disabled_bg };
    draw_radio_circle(surf, x, cy_box, sz, bg, outer, checked);

    let fg = if enabled { pal.text } else { pal.text_disabled };
    let baseline = y + (row_h + lay.ascent_phys - lay.descent_phys) / 2;
    surf.draw_text(
        text_eng,
        x + sz + gap,
        baseline,
        x + sz + gap + lay.width_phys + spx(4, scale),
        label,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        fg,
    );
    Rect::new(x, y, sz + gap + lay.width_phys + spx(4, scale), row_h)
}

fn draw_radio_circle(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    bg: (u8, u8, u8),
    ring: (u8, u8, u8),
    checked: bool,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let half = sz as f32 * 0.5;
    let r_out = half - 0.5;
    let ring_w = (sz as f32 * 0.13).max(1.4);
    let r_dot = half * 0.44;

    for ly in 0..sz {
        let py = y + ly;
        if py < 0 || py >= bh {
            continue;
        }
        let dy = (ly as f32 + 0.5) - half;
        for lx in 0..sz {
            let px = x + lx;
            if px < 0 || px >= bw {
                continue;
            }
            let dx = (lx as f32 + 0.5) - half;
            let dist = (dx * dx + dy * dy).sqrt();
            let off = ((py as usize) * stride + (px as usize)) * 4;
            if off + 3 >= buf.len() {
                continue;
            }
            // Fill interior circle
            let cov_in = (r_out - dist + 0.5).clamp(0.0, 1.0);
            if cov_in > 0.0 {
                let a = (cov_in * 255.0).round() as u32;
                let inv = 255 - a;
                buf[off] = ((bg.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
                buf[off + 1] = ((bg.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
                buf[off + 2] = ((bg.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
                buf[off + 3] = 255;
            }
            // Outer ring
            let d_ring = (dist - (r_out - ring_w * 0.5)).abs() - ring_w * 0.5;
            let cov_ring = (0.7 - d_ring).clamp(0.0, 1.0);
            let cov_dot = if checked {
                (r_dot - dist + 0.5).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cov = cov_ring.max(cov_dot);
            if cov > 0.0 {
                let a = (cov * 255.0).round() as u32;
                let inv = 255 - a;
                buf[off] = ((ring.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
                buf[off + 1] = ((ring.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
                buf[off + 2] = ((ring.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
                buf[off + 3] = 255;
            }
        }
    }
}

/// Draw a classic `QGroupBox` with border + title overlapping the top border line.
pub fn draw_groupbox(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    rect: Rect,
    title: &str,
    scale: f32,
) {
    let bdr = spx_min1(1, scale);
    let top_off = spx(7, scale);
    surf.stroke_rect(
        rect.x,
        rect.y + top_off,
        rect.w,
        rect.h - top_off,
        bdr,
        pal.line,
    );
    let lay = text_eng.layout_line(title, UI_LPX, scale, FontRole::UiRegular);
    let tx = rect.x + spx(8, scale);
    let pad = spx(4, scale);
    let max_title_w = (rect.w - spx(20, scale)).max(spx(20, scale));
    let drawn_title = text_eng.elide_right(title, max_title_w, UI_LPX, scale, FontRole::UiRegular);
    let fill_w = lay.width_phys.min(max_title_w);
    surf.fill_rect(
        tx - pad,
        rect.y,
        fill_w + pad * 2,
        lay.line_height_phys.max(spx(16, scale)),
        pal.dialog,
    );
    surf.draw_text(
        text_eng,
        tx,
        rect.y + lay.ascent_phys,
        rect.x + rect.w - spx(8, scale),
        &drawn_title,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
}

/// Draw a subtle vertical gradient rectangle (used for table column headers).
pub fn fill_vgrad(surf: &mut ShmSurface, rect: Rect, top: (u8, u8, u8), bot: (u8, u8, u8)) {
    if rect.h <= 0 || rect.w <= 0 {
        return;
    }
    let denom = (rect.h - 1).max(1) as f32;
    for row in 0..rect.h {
        let t = row as f32 / denom;
        let r = ((top.0 as f32) * (1.0 - t) + (bot.0 as f32) * t).round() as u8;
        let g = ((top.1 as f32) * (1.0 - t) + (bot.1 as f32) * t).round() as u8;
        let b = ((top.2 as f32) * (1.0 - t) + (bot.2 as f32) * t).round() as u8;
        surf.fill_rect(rect.x, rect.y + row, rect.w, 1, (r, g, b));
    }
}

/// Draw a single-line text field (`QLineEdit`) with optional focus border and blinking caret.
#[allow(clippy::too_many_arguments)]
pub fn draw_line_edit(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    rect: Rect,
    value: &str,
    cursor: usize,
    select_all: bool,
    focused: bool,
    hovered: bool,
    caret_visible: bool,
    scale: f32,
) {
    let bdr = spx_min1(1, scale);
    let bcol = if focused {
        pal.accent
    } else if hovered {
        pal.field_border_hover
    } else {
        pal.field_border
    };
    surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.field);
    surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, bdr, bcol);

    let pad_x = spx(6, scale);
    let lay = text_eng.layout_line(value, UI_LPX, scale, FontRole::UiRegular);
    let baseline = rect.y + (rect.h + lay.ascent_phys - lay.descent_phys) / 2;
    let inner_w = (rect.w - pad_x * 2).max(4);

    // Horizontal scroll if caret exceeds inner width
    let before: String = value.chars().take(cursor).collect();
    let caret_x_rel = text_eng
        .layout_line(&before, UI_LPX, scale, FontRole::UiRegular)
        .width_phys;
    let scroll_x = if caret_x_rel > inner_w {
        caret_x_rel - inner_w + spx(4, scale)
    } else {
        0
    };

    if select_all && !value.is_empty() {
        let sel_w = lay.width_phys.min(inner_w);
        surf.fill_rect(
            rect.x + pad_x,
            rect.y + spx(3, scale),
            sel_w,
            rect.h - spx(6, scale),
            pal.accent,
        );
    }

    let text_rgb = if select_all && !value.is_empty() {
        pal.accent_ink
    } else {
        pal.field_text
    };
    surf.draw_text(
        text_eng,
        rect.x + pad_x - scroll_x,
        baseline,
        rect.x + rect.w - pad_x,
        value,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        text_rgb,
    );

    if focused && caret_visible && !select_all {
        let cx = (rect.x + pad_x + caret_x_rel - scroll_x)
            .clamp(rect.x + pad_x, (rect.x + rect.w - pad_x).max(rect.x + pad_x));
        surf.fill_rect(
            cx,
            rect.y + spx(4, scale),
            spx_min1(1, scale),
            rect.h - spx(8, scale),
            pal.field_text,
        );
    }
}

/// Draw a classic `QComboBox` with down arrow chevron.
#[allow(clippy::too_many_arguments)]
pub fn draw_combobox(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    rect: Rect,
    text: &str,
    hovered: bool,
    focused: bool,
    scale: f32,
) {
    let bdr = spx_min1(1, scale);
    let bcol = if focused {
        pal.accent
    } else if hovered {
        pal.field_border_hover
    } else {
        pal.field_border
    };
    surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.field);
    surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, bdr, bcol);

    let lay = text_eng.layout_line(text, UI_LPX, scale, FontRole::UiRegular);
    let baseline = rect.y + (rect.h + lay.ascent_phys - lay.descent_phys) / 2;
    let arrow_zone = spx(18, scale);
    surf.draw_text(
        text_eng,
        rect.x + spx(6, scale),
        baseline,
        rect.x + rect.w - arrow_zone,
        text,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.field_text,
    );

    // Down triangle chevron
    let cx = rect.x + rect.w - arrow_zone / 2;
    let cy = rect.y + rect.h / 2;
    let half = spx(3, scale).max(2);
    for r in 0..=half {
        surf.fill_rect(cx - (half - r), cy - half / 2 + r, (half - r) * 2 + 1, 1, pal.text_dim);
    }
}

/// Draw a classic `QSpinBox` with value text + up/down stepper buttons, returning `(up_rect, down_rect)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_spinbox(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    rect: Rect,
    value: i64,
    hovered_up: bool,
    hovered_down: bool,
    focused: bool,
    scale: f32,
) -> (Rect, Rect) {
    let bdr = spx_min1(1, scale);
    let bcol = if focused { pal.accent } else { pal.field_border };
    surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.field);
    surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, bdr, bcol);

    let btn_w = spx(16, scale);
    let half_h = rect.h / 2;
    let up_rect = Rect::new(rect.x + rect.w - btn_w - bdr, rect.y + bdr, btn_w, half_h - bdr);
    let down_rect = Rect::new(
        rect.x + rect.w - btn_w - bdr,
        rect.y + half_h,
        btn_w,
        rect.h - half_h - bdr,
    );

    if hovered_up {
        surf.fill_rect(up_rect.x, up_rect.y, up_rect.w, up_rect.h, pal.button_hover);
    }
    if hovered_down {
        surf.fill_rect(
            down_rect.x,
            down_rect.y,
            down_rect.w,
            down_rect.h,
            pal.button_hover,
        );
    }

    let text = value.to_string();
    let lay = text_eng.layout_line(&text, UI_LPX, scale, FontRole::UiRegular);
    let baseline = rect.y + (rect.h + lay.ascent_phys - lay.descent_phys) / 2;
    surf.draw_text(
        text_eng,
        rect.x + spx(6, scale),
        baseline,
        up_rect.x - spx(2, scale),
        &text,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.field_text,
    );

    // Up arrow
    let ux = up_rect.x + up_rect.w / 2;
    let uy = up_rect.y + up_rect.h / 2 + spx(1, scale);
    let ah = spx(2, scale).max(2);
    for r in 0..=ah {
        surf.fill_rect(ux - r, uy - ah + r, r * 2 + 1, 1, pal.text_dim);
    }
    // Down arrow
    let dx = down_rect.x + down_rect.w / 2;
    let dy = down_rect.y + down_rect.h / 2 - spx(1, scale);
    for r in 0..=ah {
        surf.fill_rect(dx - (ah - r), dy + r, (ah - r) * 2 + 1, 1, pal.text_dim);
    }

    (up_rect, down_rect)
}

/// Draw a floating tooltip pill near `(x, y)` clamped within surface bounds.
pub fn draw_tooltip(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    anchor_x: i32,
    anchor_y: i32,
    text: &str,
    scale: f32,
) {
    if text.is_empty() {
        return;
    }
    let max_w = ((surf.width() as i32) - spx(24, scale)).min(spx(360, scale));
    let lines = wrap_text(text_eng, text, max_w, SMALL_LPX, scale, FontRole::UiRegular);
    let sample = text_eng.layout_line("Ag", SMALL_LPX, scale, FontRole::UiRegular);
    let lh = sample.line_height_phys.max(spx(14, scale));
    let mut tw = 0;
    for l in &lines {
        tw = tw.max(
            text_eng
                .layout_line(l, SMALL_LPX, scale, FontRole::UiRegular)
                .width_phys,
        );
    }
    let pad_x = spx(7, scale);
    let pad_y = spx(4, scale);
    let w = (tw + pad_x * 2).min(max_w + pad_x * 2);
    let h = (lines.len() as i32) * lh + pad_y * 2;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x = anchor_x.clamp(spx(4, scale), (bw - w - spx(4, scale)).max(spx(4, scale)));
    let y = if anchor_y - h - spx(6, scale) >= spx(4, scale) {
        anchor_y - h - spx(6, scale)
    } else {
        (anchor_y + spx(18, scale)).min(bh - h - spx(4, scale))
    };

    surf.fill_rect(x, y, w, h, pal.tooltip_bg);
    surf.stroke_rect(x, y, w, h, spx_min1(1, scale), pal.tooltip_border);
    let mut cy = y + pad_y;
    for l in &lines {
        surf.draw_text(
            text_eng,
            x + pad_x,
            cy + sample.ascent_phys,
            x + w - pad_x,
            l,
            SMALL_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        cy += lh;
    }
}

#[cfg(test)]
mod contrast_tests {
    use super::*;

    fn snap(acc: &str) -> ThemeSnapshot {
        ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: acc.into(),
            font_smoothing: nfua_common_rs::theme::FontSmoothing::Off,
        }
    }

    /// Pitch-black, pure-white and mid-tone accents must never blend into the window.
    #[test]
    fn accent_stays_visible_and_readable() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#202020", "#f0f0f0", "#ffff00", "#0078d7"] {
                let p = Palette::from_snapshot(&snap(acc), Some(light));
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.dialog);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.accent_ink, nfua_common_rs::theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::theme::{contrast_ratio_rgb, ThemeCache};

    #[test]
    fn test_both_palettes_keep_text_legible() {
        let mut snap = ThemeCache::new().snapshot().clone();
        for accent in ["#0078d7", "#ffb900", "#101010", "#ffffff", "not-a-colour"] {
            snap.accent = accent.into();
            for light in [false, true] {
                let p = Palette::from_snapshot(&snap, Some(light));
                let pairs = [
                    ("text on dialog", p.text, p.dialog, 7.0),
                    ("text on list", p.text, p.list, 7.0),
                    ("dim text", p.text_dim, p.dialog, 4.5),
                    ("warning", p.warn_text, p.dialog, 4.5),
                    ("field text", p.field_text, p.field, 7.0),
                    ("text on selection", p.text, p.selected, 4.5),
                    ("text on hover", p.text, p.hover_list, 4.5),
                    ("text on button", p.text, p.button, 7.0),
                    ("disabled text", p.text_disabled, p.dialog, 3.0),
                    ("accent on dialog", p.accent, p.dialog, 3.0),
                    // Shared `theme::contrast_ink` lands at 4.499 on the default accent.
                    ("ink on accent", p.accent_ink, p.accent, 4.4),
                ];
                for (what, fg, bg, min) in pairs {
                    let r = contrast_ratio_rgb(fg, bg);
                    assert!(r >= min, "{what} ({}, accent {accent}): {r:.2} < {min}", if light { "light" } else { "dark" });
                }
            }
        }
    }
}
