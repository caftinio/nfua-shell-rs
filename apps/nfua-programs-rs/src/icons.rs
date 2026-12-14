//! Crisp anti-aliased vector icons and glyphs matching `nfua-programs/appicon.py` and `icons.py`.
//!
//! - Software box with disc in front of a program window (`build_app_icon`: exact pixel grid
//!   at small sizes 16–48px, full anti-aliased vector drawing at 56px+ for HiDPI details pane)
//! - Anti-aliased plain program window & system component cog fallback icons
//! - Anti-aliased protected shield badge (lower-right) & CPU ISA gap amber chip badge (lower-left)
//! - Razor-sharp `resvg`-rasterized anti-aliased nav/toolbar/header glyphs (`back`, `forward`,
//!   `up`, `down`, `right`, `search`, `clear`, `view`, `refresh`, `sort_asc`, `sort_desc`)
//! - Integration with `nfua_common_rs::icon_loader::IconLoader` for real app PNG/SVG icons.

use crate::theme::Rgb;
use nfua_common_rs::icon_loader::{self, IconLoader, IconPixmap};
use nfua_common_rs::shm_surface::ShmSurface;
use std::collections::HashMap;

fn hex_rgb(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

fn mix_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    (
        (a.0 as f32 + (b.0 as f32 - a.0 as f32) * t).round() as u8,
        (a.1 as f32 + (b.1 as f32 - a.1 as f32) * t).round() as u8,
        (a.2 as f32 + (b.2 as f32 - a.2 as f32) * t).round() as u8,
    )
}

fn render_svg(svg: &str, size: u32) -> IconPixmap {
    icon_loader::decode_svg_bytes(svg.as_bytes(), size.max(1)).unwrap_or_else(|| IconPixmap {
        w: size.max(1),
        h: size.max(1),
        rgba: vec![0u8; (size.max(1) as usize) * (size.max(1) as usize) * 4],
    })
}

/// Alpha-composite `overlay` (straight RGBA8) onto `base` (straight RGBA8) at `(ox, oy)`.
fn composite_rgba(base: &IconPixmap, overlay: &IconPixmap, ox: i32, oy: i32) -> IconPixmap {
    let mut out = base.rgba.clone();
    let bw = base.w as i32;
    let bh = base.h as i32;
    for sy in 0..overlay.h as i32 {
        let dy = oy + sy;
        if dy < 0 || dy >= bh {
            continue;
        }
        for sx in 0..overlay.w as i32 {
            let dx = ox + sx;
            if dx < 0 || dx >= bw {
                continue;
            }
            let si = (sy as usize * overlay.w as usize + sx as usize) * 4;
            let sa = overlay.rgba[si + 3] as u32;
            if sa == 0 {
                continue;
            }
            let di = (dy as usize * base.w as usize + dx as usize) * 4;
            let sr = overlay.rgba[si] as u32;
            let sg = overlay.rgba[si + 1] as u32;
            let sb = overlay.rgba[si + 2] as u32;
            if sa == 255 || out[di + 3] == 0 {
                out[di] = sr as u8;
                out[di + 1] = sg as u8;
                out[di + 2] = sb as u8;
                out[di + 3] = sa as u8;
            } else {
                let da = out[di + 3] as u32;
                let inv = 255 - sa;
                let out_a = sa + (da * inv + 127) / 255;
                if out_a > 0 {
                    let blend = |sc: u32, dc: u8| -> u8 {
                        ((sc * sa * 255 + dc as u32 * da * inv + (out_a * 255) / 2)
                            / (out_a * 255))
                            .min(255) as u8
                    };
                    out[di] = blend(sr, out[di]);
                    out[di + 1] = blend(sg, out[di + 1]);
                    out[di + 2] = blend(sb, out[di + 2]);
                    out[di + 3] = out_a.min(255) as u8;
                }
            }
        }
    }
    IconPixmap {
        w: base.w,
        h: base.h,
        rgba: out,
    }
}

struct RgbaBuf {
    w: u32,
    h: u32,
    data: Vec<u8>,
}

impl RgbaBuf {
    fn new(size: u32) -> Self {
        Self {
            w: size,
            h: size,
            data: vec![0u8; (size as usize) * (size as usize) * 4],
        }
    }

    #[inline]
    fn put(&mut self, x: i32, y: i32, rgb: Rgb, a: u8) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || a == 0 {
            return;
        }
        let off = ((y as usize) * (self.w as usize) + (x as usize)) * 4;
        self.data[off] = rgb.0;
        self.data[off + 1] = rgb.1;
        self.data[off + 2] = rgb.2;
        self.data[off + 3] = a;
    }

    fn rect_incl(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, rgb: Rgb) {
        for y in y0..=y1 {
            for x in x0..=x1 {
                self.put(x, y, rgb, 255);
            }
        }
    }

    fn into_pixmap(self) -> IconPixmap {
        IconPixmap {
            w: self.w,
            h: self.h,
            rgba: self.data,
        }
    }
}

/// App icon matching `appicon.py`: exact pixel-grid tables at small sizes (16..48)
/// and full smooth anti-aliased vector drawing at 56px+ (e.g. 96px at 200% HiDPI).
pub fn build_app_icon(target_size: u32) -> IconPixmap {
    if target_size >= 56 {
        return build_app_icon_large(target_size);
    }
    let base_size = if target_size <= 20 {
        16u32
    } else if target_size <= 40 {
        32u32
    } else {
        48u32
    };
    let base = build_app_icon_exact(base_size);
    if base_size == target_size {
        return base;
    }
    scale_rgba_nn(&base, target_size)
}

/// Full anti-aliased 256-grid vector app icon matching `appicon._large` (for 56px+).
fn build_app_icon_large(size: u32) -> IconPixmap {
    let lw = (256.0 / size as f32).max(2.0);
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256">
  <defs>
    <linearGradient id="wt" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="#ffb629"/>
      <stop offset="100%" stop-color="#f08a00"/>
    </linearGradient>
    <linearGradient id="bf" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#ffc93c"/>
      <stop offset="100%" stop-color="#f28c0a"/>
    </linearGradient>
    <linearGradient id="bs" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="#d9780a"/>
      <stop offset="100%" stop-color="#a85400"/>
    </linearGradient>
    <linearGradient id="bt" x1="0" y1="0" x2="1" y2="0">
      <stop offset="0%" stop-color="#ffe9a3"/>
      <stop offset="100%" stop-color="#ffcf5a"/>
    </linearGradient>
    <linearGradient id="db" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#fafbfc"/>
      <stop offset="100%" stop-color="#b9c2cc"/>
    </linearGradient>
    <linearGradient id="band" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#fff8e6"/>
      <stop offset="30%" stop-color="#f6cf85"/>
      <stop offset="55%" stop-color="#fffaf0"/>
      <stop offset="80%" stop-color="#eeb85c"/>
      <stop offset="100%" stop-color="#ffebc4"/>
    </linearGradient>
    <radialGradient id="glow" cx="32%" cy="32%" r="60%">
      <stop offset="0%" stop-color="#ffffff" stop-opacity="0.6"/>
      <stop offset="100%" stop-color="#ffffff" stop-opacity="0"/>
    </radialGradient>
    <mask id="disc-hole">
      <rect x="0" y="0" width="256" height="256" fill="#ffffff"/>
      <circle cx="176" cy="176" r="9.1" fill="#000000"/>
    </mask>
  </defs>

  <!-- Program window behind (upper right) -->
  <rect x="70" y="16" width="182" height="150" fill="#000000" fill-opacity="0.16"/>
  <rect x="66" y="10" width="182" height="150" fill="#ffffff" stroke="#5d6b7a" stroke-width="{lw:.2}" stroke-linejoin="miter"/>
  <rect x="67.5" y="11.5" width="179" height="30" fill="url(#wt)"/>
  <rect x="228" y="21" width="9" height="9" fill="#fff3da"/>
  <rect x="211" y="21" width="9" height="9" fill="#fff3da"/>
  <rect x="194" y="21" width="9" height="9" fill="#fff3da"/>
  <rect x="67.5" y="41.5" width="179" height="14" fill="#eef2f6"/>
  <rect x="140" y="80" width="100" height="14" fill="#ffe7b8"/>
  <rect x="146" y="68" width="96" height="6" fill="#c3ccd6"/>
  <rect x="146" y="84" width="80" height="6" fill="#7f8c99"/>
  <rect x="146" y="100" width="100" height="6" fill="#c3ccd6"/>
  <rect x="146" y="116" width="70" height="6" fill="#c3ccd6"/>
  <rect x="146" y="132" width="88" height="6" fill="#c3ccd6"/>

  <!-- Software box (front left) -->
  <polygon points="17,84 47,68 147,68 147,234 117,250 17,250" fill="#000000" fill-opacity="0.18"/>
  <polygon points="112,78 142,62 142,228 112,244" fill="url(#bs)" stroke="#8a4a00" stroke-width="{lw:.2}" stroke-linejoin="miter"/>
  <polygon points="12,78 42,62 142,62 112,78" fill="url(#bt)" stroke="#8a4a00" stroke-width="{lw:.2}" stroke-linejoin="miter"/>
  <polygon points="12,78 112,78 112,244 12,244" fill="url(#bf)" stroke="#8a4a00" stroke-width="{lw:.2}" stroke-linejoin="miter"/>
  <rect x="13.5" y="79.5" width="97" height="5" fill="#ffffff" fill-opacity="0.28"/>
  <rect x="26" y="104" width="72" height="52" fill="#ffffff"/>
  <rect x="34" y="113" width="20" height="20" fill="#e88a00"/>
  <rect x="39" y="118" width="10" height="10" fill="#ffffff"/>
  <rect x="60" y="115" width="30" height="6" fill="#e88a00"/>
  <rect x="60" y="126" width="22" height="5" fill="#f6c065"/>
  <rect x="34" y="141" width="52" height="5" fill="#f6c065"/>
  <rect x="26" y="198" width="62" height="4" fill="#ffffff" fill-opacity="0.43"/>
  <rect x="26" y="210" width="50" height="4" fill="#ffffff" fill-opacity="0.43"/>
  <rect x="26" y="222" width="56" height="4" fill="#ffffff" fill-opacity="0.43"/>

  <!-- Optical disc (lower right) -->
  <circle cx="181" cy="183" r="70" fill="#000000" fill-opacity="0.18"/>
  <g mask="url(#disc-hole)">
    <circle cx="176" cy="176" r="70" fill="url(#db)" stroke="#66727f" stroke-width="{lw:.2}"/>
    <circle cx="176" cy="176" r="56" fill="url(#band)" stroke="#9aa6b2" stroke-width="{lw_thin:.2}"/>
    <circle cx="176" cy="176" r="56" fill="url(#glow)"/>
    <circle cx="176" cy="176" r="25.2" fill="#eef1f4" stroke="#9aa6b2" stroke-width="{lw_thin:.2}"/>
    <circle cx="176" cy="176" r="16.8" fill="#dfe4e9"/>
  </g>
  <circle cx="176" cy="176" r="9.1" fill="none" stroke="#7d8996" stroke-width="{lw_hole:.2}"/>
</svg>"##,
        lw = lw,
        lw_thin = lw * 0.6,
        lw_hole = lw * 0.7,
    );
    render_svg(&svg, size)
}

fn build_app_icon_exact(size: u32) -> IconPixmap {
    const WIN_LINE: Rgb = (0x5d, 0x6b, 0x7a);
    const WIN_FILL: Rgb = (0xff, 0xff, 0xff);
    const WIN_TITLE_TOP: Rgb = (0xff, 0xb6, 0x29);
    const WIN_TITLE_BOT: Rgb = (0xf0, 0x8a, 0x00);
    const WIN_TEXT: Rgb = (0xc3, 0xcc, 0xd6);
    const BOX_LINE: Rgb = (0x8a, 0x4a, 0x00);
    const BOX_FACE_TOP: Rgb = (0xff, 0xc9, 0x3c);
    const BOX_FACE_BOT: Rgb = (0xf2, 0x8c, 0x0a);
    const BOX_EDGE: Rgb = (0xff, 0xe3, 0x8a);
    const BOX_SIDE_TOP: Rgb = (0xd9, 0x78, 0x0a);
    const BOX_SIDE_BOT: Rgb = (0xa8, 0x54, 0x00);
    const LABEL: Rgb = (0xff, 0xff, 0xff);
    const LABEL_INK: Rgb = (0xe8, 0x8a, 0x00);
    const DISC_LINE: Rgb = (0x66, 0x72, 0x7f);
    const DISC_LIT: Rgb = (0xfa, 0xfb, 0xfc);
    const DISC_SHADED: Rgb = (0xb9, 0xc2, 0xcc);
    const DISC_BAND_LIT: Rgb = (0xff, 0xf1, 0xcf);
    const DISC_BAND_SHADED: Rgb = (0xf3, 0xc5, 0x6e);
    const DISC_HUB: Rgb = (0xee, 0xf1, 0xf4);
    const DISC_HOLE_LINE: Rgb = (0x7d, 0x89, 0x96);

    let mut img = RgbaBuf::new(size);
    #[allow(clippy::type_complexity)]
    let (win, title, lines, bx, side, label, ink, disc, band, hub, hole, open): (
        (i32, i32, i32, i32),
        i32,
        &[(i32, i32, i32)],
        (i32, i32, i32, i32),
        i32,
        (i32, i32, i32, i32),
        Option<(i32, i32, i32)>,
        (f32, f32, f32),
        f32,
        f32,
        f32,
        f32,
    ) = match size {
        16 => (
            (4, 0, 15, 10),
            2,
            &[(5, 10, 13)],
            (0, 4, 7, 15),
            2,
            (2, 7, 5, 8),
            None,
            (11.5, 11.5, 4.5),
            3.2,
            1.6,
            0.0,
            0.0,
        ),
        32 => (
            (8, 1, 31, 20),
            4,
            &[(9, 19, 28), (11, 19, 26), (13, 19, 28)],
            (1, 9, 14, 30),
            4,
            (3, 13, 12, 17),
            Some((15, 5, 10)),
            (22.0, 22.0, 8.45),
            6.6,
            3.3,
            1.0,
            0.0,
        ),
        _ => (
            (12, 2, 47, 30),
            6,
            &[(13, 28, 43), (16, 28, 40), (19, 28, 43), (22, 28, 38)],
            (2, 13, 21, 45),
            6,
            (5, 19, 18, 26),
            Some((22, 7, 15)),
            (34.0, 34.0, 12.5),
            9.6,
            4.8,
            2.4,
            1.5,
        ),
    };

    // Window behind
    let (wx0, wy0, wx1, wy1) = win;
    img.rect_incl(wx0, wy0, wx1, wy1, WIN_LINE);
    img.rect_incl(wx0 + 1, wy0 + 1, wx1 - 1, wy1 - 1, WIN_FILL);
    for i in 0..title {
        let t = i as f32 / (title - 1).max(1) as f32;
        img.rect_incl(
            wx0 + 1,
            wy0 + 1 + i,
            wx1 - 1,
            wy0 + 1 + i,
            mix_rgb(WIN_TITLE_TOP, WIN_TITLE_BOT, t),
        );
    }
    if size >= 32 {
        for k in 0..3 {
            img.put(wx1 - 2 - 2 * k, wy0 + 1 + title / 2, (0xff, 0xf0, 0xd0), 255);
        }
    }
    for &(ly, a, b) in lines {
        img.rect_incl(a, ly, b, ly, WIN_TEXT);
    }

    // Box in front
    let (bx0, by0, bx1, by1) = bx;
    let bh = (by1 - by0).max(1);
    img.rect_incl(bx0, by0, bx1, by1, BOX_LINE);
    for y in (by0 + 1)..by1 {
        let t = (y - by0 - 1) as f32 / (bh - 2).max(1) as f32;
        img.rect_incl(bx0 + 1, y, bx1 - 1, y, mix_rgb(BOX_FACE_TOP, BOX_FACE_BOT, t));
    }
    img.rect_incl(bx0 + 1, by0 + 1, bx1 - 1, by0 + 1, BOX_EDGE);
    for i in 1..=side {
        let x = bx1 + i;
        let drop = if size >= 32 { (i + 1) / 2 } else { 1 };
        img.rect_incl(x, by0 + drop, x, by1 - drop, BOX_LINE);
        if i < side {
            for y in (by0 + drop + 1)..(by1 - drop) {
                let t = (y - by0) as f32 / bh as f32;
                img.put(x, y, mix_rgb(BOX_SIDE_TOP, BOX_SIDE_BOT, t), 255);
            }
        }
    }
    let (lx0, ly0, lx1, ly1) = label;
    img.rect_incl(lx0, ly0, lx1, ly1, LABEL);
    if let Some((iy, ia, ib)) = ink {
        img.rect_incl(ia, iy, ib, iy, LABEL_INK);
        if size >= 32 {
            img.rect_incl(ia, iy + 2, ib - 2, iy + 2, (0xf6, 0xc0, 0x65));
        }
    }
    if size >= 24 {
        img.rect_incl(bx0 + 2, by1 - 4, bx1 - 3, by1 - 4, (0xff, 0xd7, 0x6a));
        img.rect_incl(bx0 + 2, by1 - 2, bx1 - 4, by1 - 2, (0xf9, 0xb5, 0x3a));
    }

    // Disc in front
    let (cx, cy, r) = disc;
    for y in 0..size as i32 {
        for x in 0..size as i32 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let d = dx.hypot(dy);
            if d > r || d < open {
                continue;
            }
            let lit = ((dx + dy) / (2.0 * r)) * 0.5 + 0.5;
            let c = if d > r - 1.0 {
                DISC_LINE
            } else if d < hole {
                DISC_HOLE_LINE
            } else if d < hub {
                DISC_HUB
            } else if d < band {
                mix_rgb(DISC_BAND_LIT, DISC_BAND_SHADED, lit)
            } else {
                mix_rgb(DISC_LIT, DISC_SHADED, lit)
            };
            img.put(x, y, c, 255);
        }
    }
    if size >= 22 {
        let g = band * 0.72;
        img.put((cx - g * 0.72) as i32, (cy - g * 0.72) as i32, (0xff, 0xff, 0xff), 255);
    }

    img.into_pixmap()
}

/// Plain program icon (small classic window, matching `icons._program`, anti-aliased SVG).
pub fn build_program_icon(size: u32) -> IconPixmap {
    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <rect x="1.5" y="2.5" width="13" height="11" fill="#f2f4f7" stroke="#8a8f96" stroke-width="0.7" stroke-linejoin="miter"/>
  <rect x="1.9" y="2.9" width="12.2" height="2.4" fill="#3a8fd8"/>
  <rect x="3.2" y="6.8" width="8" height="0.9" fill="#c9d1d9"/>
  <rect x="3.2" y="8.9" width="6" height="0.9" fill="#c9d1d9"/>
  <rect x="3.2" y="11.0" width="9" height="0.9" fill="#c9d1d9"/>
</svg>"##;
    render_svg(SVG, size)
}

/// System component icon (cog-like block, matching `icons._component`, anti-aliased SVG).
pub fn build_component_icon(size: u32) -> IconPixmap {
    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <rect x="7" y="1.2" width="2" height="1.8" fill="#6d747c"/>
  <rect x="7" y="13" width="2" height="1.8" fill="#6d747c"/>
  <rect x="1.2" y="7" width="2" height="1.8" fill="#6d747c"/>
  <rect x="13" y="7" width="2" height="1.8" fill="#6d747c"/>
  <rect x="3" y="3" width="10" height="10" fill="#aab2bb" stroke="#6d747c" stroke-width="0.7" stroke-linejoin="miter"/>
  <rect x="5.5" y="5.5" width="5" height="5" fill="#e9edf1" stroke="#6d747c" stroke-width="0.7" stroke-linejoin="miter"/>
</svg>"##;
    render_svg(SVG, size)
}

/// Protected yellow/blue shield overlay at lower-right corner (matching `icons._shield`).
pub fn overlay_shield(base: &IconPixmap) -> IconPixmap {
    const SHIELD_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <path d="M 8 1 L 14 3 C 14 9 11.5 13 8 15 C 4.5 13 2 9 2 3 Z" fill="#f2c94c" stroke="#1b1b1b" stroke-width="0.8" stroke-linejoin="miter"/>
  <path d="M 8 1.9 L 13.1 3.6 C 13 8.6 11 12 8 13.9 Z" fill="#2f80d0"/>
</svg>"##;
    let badge_sz = ((base.w as f32 * 0.56).round() as u32).max(8);
    let badge = render_svg(SHIELD_SVG, badge_sz);
    let ox = base.w as i32 - badge.w as i32;
    let oy = base.h as i32 - badge.h as i32;
    composite_rgba(base, &badge, ox, oy)
}

/// CPU ISA gap warning chip overlay at lower-left corner (matching `icons._cpu_gap`).
pub fn overlay_cpu_gap(base: &IconPixmap) -> IconPixmap {
    const CPU_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <rect x="4.5" y="1" width="1.3" height="2" fill="#1b1b1b"/>
  <rect x="7.1" y="1" width="1.3" height="2" fill="#1b1b1b"/>
  <rect x="9.7" y="1" width="1.3" height="2" fill="#1b1b1b"/>
  <rect x="4.5" y="13" width="1.3" height="2" fill="#1b1b1b"/>
  <rect x="7.1" y="13" width="1.3" height="2" fill="#1b1b1b"/>
  <rect x="9.7" y="13" width="1.3" height="2" fill="#1b1b1b"/>
  <rect x="1" y="4.5" width="2" height="1.3" fill="#1b1b1b"/>
  <rect x="1" y="7.1" width="2" height="1.3" fill="#1b1b1b"/>
  <rect x="1" y="9.7" width="2" height="1.3" fill="#1b1b1b"/>
  <rect x="13" y="4.5" width="2" height="1.3" fill="#1b1b1b"/>
  <rect x="13" y="7.1" width="2" height="1.3" fill="#1b1b1b"/>
  <rect x="13" y="9.7" width="2" height="1.3" fill="#1b1b1b"/>
  <rect x="2.8" y="2.8" width="10.4" height="10.4" rx="1.2" ry="1.2" fill="#f2994a" stroke="#1b1b1b" stroke-width="0.9"/>
  <rect x="7.2" y="4.8" width="1.6" height="4.2" fill="#1b1b1b"/>
  <rect x="7.2" y="9.8" width="1.6" height="1.5" fill="#1b1b1b"/>
</svg>"##;
    let badge_sz = ((base.w as f32 * 0.56).round() as u32).max(8);
    let badge = render_svg(CPU_SVG, badge_sz);
    let oy = base.h as i32 - badge.h as i32;
    composite_rgba(base, &badge, 0, oy)
}

fn scale_rgba_nn(src: &IconPixmap, dst_size: u32) -> IconPixmap {
    let mut dst = vec![0u8; (dst_size as usize) * (dst_size as usize) * 4];
    for dy in 0..dst_size {
        let sy = ((dy as u64 * src.h as u64) / dst_size as u64).min(src.h as u64 - 1) as usize;
        for dx in 0..dst_size {
            let sx = ((dx as u64 * src.w as u64) / dst_size as u64).min(src.w as u64 - 1) as usize;
            let soff = (sy * src.w as usize + sx) * 4;
            let doff = (dy as usize * dst_size as usize + dx as usize) * 4;
            dst[doff..doff + 4].copy_from_slice(&src.rgba[soff..soff + 4]);
        }
    }
    IconPixmap {
        w: dst_size,
        h: dst_size,
        rgba: dst,
    }
}

/// Render a crisp anti-aliased UI chrome glyph via `resvg` matching `nfua-programs/icons.py` 1:1.
pub fn render_chrome_glyph(name: &str, size: u32, rgb: Rgb) -> IconPixmap {
    let col = hex_rgb(rgb);
    let svg = match name {
        "back" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <polygon points="13,7.4 5.4,7.4 8.4,4.4 7.6,3.6 3,8 7.6,12.4 8.4,11.6 5.4,8.6 13,8.6" fill="{col}"/>
</svg>"##
        ),
        "forward" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <polygon points="3,7.4 10.6,7.4 7.6,4.4 8.4,3.6 13,8 8.4,12.4 7.6,11.6 10.6,8.6 3,8.6" fill="{col}"/>
</svg>"##
        ),
        "up" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <polygon points="7.4,13 7.4,5.4 4.4,8.4 3.6,7.6 8,3 12.4,7.6 11.6,8.4 8.6,5.4 8.6,13" fill="{col}"/>
</svg>"##
        ),
        "down" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <path d="M 4.5 6.5 L 8 10 L 11.5 6.5" fill="none" stroke="{col}" stroke-width="1.05" stroke-linejoin="miter" stroke-linecap="butt"/>
</svg>"##
        ),
        "right" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <path d="M 6.5 4.5 L 10 8 L 6.5 11.5" fill="none" stroke="{col}" stroke-width="1.05" stroke-linejoin="miter" stroke-linecap="butt"/>
</svg>"##
        ),
        "search" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <circle cx="10" cy="6" r="3.5" fill="none" stroke="{col}" stroke-width="1.2"/>
  <line x1="7.4" y1="8.6" x2="2.6" y2="13.4" stroke="{col}" stroke-width="1.2" stroke-linecap="butt"/>
</svg>"##
        ),
        "clear" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <path d="M 4.6 4.6 L 11.4 11.4 M 11.4 4.6 L 4.6 11.4" fill="none" stroke="{col}" stroke-width="1.2" stroke-linecap="round"/>
</svg>"##
        ),
        "refresh" => {
            // Exact `icons.py` refresh glyph: 290-degree arc on QRectF(3, 3, 10, 10)
            // from 40 deg (11.83, 4.79) CCW through top/left/bottom to 330 deg (12.33, 10.50),
            // plus crisp filled triangular arrowhead at the upper-right tip.
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <path d="M 11.83 4.79 A 5 5 0 1 0 12.33 10.50" fill="none" stroke="{col}" stroke-width="1.2" stroke-linecap="butt"/>
  <polygon points="10.2,2.2 14.0,4.2 10.4,6.6" fill="{col}"/>
</svg>"##
            )
        }
        "view" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
  <rect x="2" y="3" width="2" height="1.4" fill="{col}"/>
  <rect x="5.5" y="3" width="8.5" height="1.4" fill="{col}"/>
  <rect x="2" y="6" width="2" height="1.4" fill="{col}"/>
  <rect x="5.5" y="6" width="8.5" height="1.4" fill="{col}"/>
  <rect x="2" y="9" width="2" height="1.4" fill="{col}"/>
  <rect x="5.5" y="9" width="8.5" height="1.4" fill="{col}"/>
  <rect x="2" y="12" width="2" height="1.4" fill="{col}"/>
  <rect x="5.5" y="12" width="8.5" height="1.4" fill="{col}"/>
</svg>"##
        ),
        "sort_asc" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10">
  <polygon points="5,2.5 8.8,7.2 1.2,7.2" fill="{col}"/>
</svg>"##
        ),
        "sort_desc" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10">
  <polygon points="1.2,2.8 8.8,2.8 5,7.5" fill="{col}"/>
</svg>"##
        ),
        _ => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"/>"##.to_string(),
    };
    render_svg(&svg, size)
}

/// Cached program icon and anti-aliased UI chrome glyph manager.
pub struct ProgramIcons {
    pub loader: IconLoader,
    app_cache: HashMap<u32, IconPixmap>,
    plain_cache: HashMap<(u32, bool), IconPixmap>,
    composed_cache: HashMap<(String, u32, bool, bool, bool), IconPixmap>,
    glyph_cache: HashMap<(&'static str, u32, Rgb), IconPixmap>,
}

impl ProgramIcons {
    pub fn new() -> Self {
        Self {
            loader: IconLoader::new(),
            app_cache: HashMap::new(),
            plain_cache: HashMap::new(),
            composed_cache: HashMap::new(),
            glyph_cache: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.loader.clear();
        self.app_cache.clear();
        self.plain_cache.clear();
        self.composed_cache.clear();
        self.glyph_cache.clear();
    }

    pub fn app_icon(&mut self, size: u32) -> &IconPixmap {
        self.app_cache.entry(size).or_insert_with(|| build_app_icon(size))
    }

    pub fn glyph(&mut self, name: &'static str, size: u32, rgb: Rgb) -> &IconPixmap {
        let key = (name, size.max(1), rgb);
        if !self.glyph_cache.contains_key(&key) {
            if self.glyph_cache.len() > 256 {
                self.glyph_cache.clear();
            }
            let pix = render_chrome_glyph(name, key.1, rgb);
            self.glyph_cache.insert(key, pix);
        }
        self.glyph_cache.get(&key).expect("inserted above")
    }

    pub fn draw_glyph(
        &mut self,
        surf: &mut ShmSurface,
        name: &'static str,
        x: i32,
        y: i32,
        size: i32,
        rgb: Rgb,
    ) {
        let sz = size.max(1) as u32;
        let pix = self.glyph(name, sz, rgb).clone();
        surf.blit_icon(x, y, &pix);
    }

    pub fn program_icon(
        &mut self,
        icon_name: &str,
        size: u32,
        system: bool,
        shield: bool,
        cpu_gap: bool,
    ) -> &IconPixmap {
        let key = (icon_name.to_string(), size, system, shield, cpu_gap);
        if !self.composed_cache.contains_key(&key) {
            if self.composed_cache.len() > 768 {
                self.composed_cache.clear();
            }
            let base = if !icon_name.is_empty() {
                self.loader
                    .load(icon_name, size)
                    .filter(|p| has_visible_pixels(p))
                    .cloned()
                    .unwrap_or_else(|| self.plain(size, system))
            } else {
                self.plain(size, system)
            };
            let mut pix = base;
            if shield {
                pix = overlay_shield(&pix);
            }
            if cpu_gap {
                pix = overlay_cpu_gap(&pix);
            }
            self.composed_cache.insert(key.clone(), pix);
        }
        self.composed_cache.get(&key).expect("inserted above")
    }

    fn plain(&mut self, size: u32, system: bool) -> IconPixmap {
        self.plain_cache
            .entry((size, system))
            .or_insert_with(|| {
                if system {
                    build_component_icon(size)
                } else {
                    build_program_icon(size)
                }
            })
            .clone()
    }
}

/// True when an icon has at least one visible pixel. Some themes resolve a name to a file that
/// decodes fully transparent (e.g. `mini.xterm`): such a row used to show no icon at all.
pub fn has_visible_pixels(p: &IconPixmap) -> bool {
    p.w > 0 && p.h > 0 && p.rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 8)
}

#[cfg(test)]
mod qa_icon_tests {
    use super::*;

    #[test]
    fn fully_transparent_icon_falls_back_to_generic_program_icon() {
        let clear = IconPixmap { w: 4, h: 4, rgba: vec![0; 64] };
        assert!(!has_visible_pixels(&clear));
        let mut dot = clear.clone();
        dot.rgba[3] = 255;
        assert!(has_visible_pixels(&dot));
        // The composed row icon for a name that cannot load is never blank.
        let mut mgr = ProgramIcons::new();
        let pix = mgr.program_icon("/nonexistent/qa-blank-icon.png", 32, false, false, false).clone();
        assert!(has_visible_pixels(&pix));
    }
}
