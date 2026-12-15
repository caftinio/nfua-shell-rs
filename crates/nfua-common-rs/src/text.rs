//! Dual-Mode FreeType + Fontconfig text engine (`dlopen` `libfreetype.so.6` + `libfontconfig.so.1`).
//!
//! Designed for always-resident NFUA OS X11 shell daemons:
//! - Resolves ONLY the 3–5 needed font paths via `libfontconfig` (zero `fontdb` scan bloat!).
//! - Honors `~/.config/nfua/shell/font-roles.json` and `~/.config/nfua/shell/fonts.json`.
//! - Dual-mode rasterization:
//!   - `TextMode::HardPixel` (`smoothing == "off"`): `FT_LOAD_TARGET_MONO | FT_LOAD_MONOCHROME` +
//!     `FT_RENDER_MODE_MONO` (strictly binary `0` or `255` alpha — zero grey halo pixels!).
//!   - `TextMode::Smooth` (`smoothing == "on"`): `FT_LOAD_TARGET_LIGHT` + `FT_RENDER_MODE_NORMAL`
//!     (crisp 8-bit greyscale AA + slight hinting, 1:1 with GTK/Qt).
//! - Always shapes and lays out in physical device pixels (`phys_px = (logical_px * scale).round()`),
//!   returning integer physical advances and hinted line widths so 200% HiDPI kerning stays exact.
//! - Fixed-cap Clock/LRU glyph cache (2048 entries) keyed by `(face_idx, glyph_id, phys_px, mode)`
//!   with zero-copy `Arc<[u8]>` glyph alpha storage so switching `TextMode` preserves cached bitmaps.

use crate::config;
use crate::paths;
use crate::theme::{self, FontSmoothing};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::sync::Arc;

// Verified FreeType x86_64 Linux ABI offsets & constants
const FT_FACE_FLAGS_OFFSET: usize = 16;
const FT_FACE_NUM_FIXED_SIZES_OFFSET: usize = 56;
const FT_FACE_AVAILABLE_SIZES_OFFSET: usize = 64;
const FT_FACE_GLYPH_OFFSET: usize = 152;
const FT_FACE_SIZE_OFFSET: usize = 160;
const FT_BITMAP_SIZE_STRUCT_SIZE: usize = 32;
const FT_BITMAP_SIZE_HEIGHT_OFFSET: usize = 0;
const FT_BITMAP_SIZE_Y_PPEM_OFFSET: usize = 24;
const FT_SIZE_METRICS_OFFSET: usize = 24;
const FT_METRICS_ASCENDER_OFFSET: usize = 24;
const FT_METRICS_DESCENDER_OFFSET: usize = 32;
const FT_METRICS_HEIGHT_OFFSET: usize = 40;
const FT_SLOT_ADVANCE_OFFSET: usize = 128;
const FT_SLOT_BITMAP_OFFSET: usize = 152;
const FT_SLOT_BITMAP_LEFT_OFFSET: usize = 192;
const FT_SLOT_BITMAP_TOP_OFFSET: usize = 196;

const FT_FACE_FLAG_COLOR: libc::c_long = 1 << 14;
const FT_LOAD_DEFAULT: i32 = 0;
const FT_LOAD_MONOCHROME: i32 = 1 << 12; // 4096
const FT_LOAD_TARGET_LIGHT: i32 = 1 << 16; // 65536
const FT_LOAD_TARGET_MONO: i32 = 2 << 16; // 131072
const FT_LOAD_COLOR: i32 = 1 << 20; // 1048576
const FT_RENDER_MODE_NORMAL: u32 = 0;
const FT_RENDER_MODE_MONO: u32 = 2;
const FT_PIXEL_MODE_MONO: u8 = 1;
const FT_PIXEL_MODE_GRAY: u8 = 2;
const FT_PIXEL_MODE_BGRA: u8 = 7;

const FC_MATCH_PATTERN: libc::c_int = 0;
const GLYPH_CACHE_CAP: usize = 2048;
const MAX_LOADED_FACES: usize = 64;

const HB_DIRECTION_LTR: u32 = 4;
const HB_DIRECTION_RTL: u32 = 5;

#[repr(C)]
#[derive(Copy, Clone)]
struct HbGlyphInfo {
    codepoint: u32,
    mask: u32,
    cluster: u32,
    var1: u32,
    var2: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct HbGlyphPosition {
    x_advance: i32,
    y_advance: i32,
    x_offset: i32,
    y_offset: i32,
    var: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct FtBitmapRaw {
    rows: u32,
    width: u32,
    pitch: i32,
    buffer: *const u8,
    num_grays: u16,
    pixel_mode: u8,
    palette_mode: u8,
    palette: *mut libc::c_void,
}

/// Text rasterization mode matching `~/.config/nfua/shell/fonts.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextMode {
    /// 1-bit hard pixels (`smoothing == "off"`, zero grey halo pixels).
    HardPixel,
    /// Greyscale slight-hinted AA (`smoothing == "on"`).
    Smooth,
}

impl From<FontSmoothing> for TextMode {
    fn from(s: FontSmoothing) -> Self {
        match s {
            FontSmoothing::Off => Self::HardPixel,
            FontSmoothing::On => Self::Smooth,
        }
    }
}

/// Font role / weight slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontRole {
    UiRegular,
    UiBold,
    Mono,
}

#[derive(Debug, Clone)]
pub struct RasterGlyph {
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
    pub advance_phys: i32,
    /// Alpha mask (`width * height` bytes). In `HardPixel` mode every byte is strictly `0` or `255`
    /// for monochrome/greyscale faces; color emoji faces also populate `bgra`.
    pub alpha: Arc<[u8]>,
    /// Premultiplied BGRA color bitmap (`width * height * 4` bytes) for `FT_PIXEL_MODE_BGRA` glyphs.
    pub bgra: Option<Arc<[u8]>>,
}

#[derive(Debug, Clone)]
struct CacheSlot {
    key: CacheKey,
    glyph: RasterGlyph,
    used: bool,
}

#[derive(Debug, Clone)]
struct ShapedChar {
    ch: char,
    face_idx: usize,
    glyph_id: u32,
    x_phys: i32,
    y_offset_phys: i32,
    advance_phys: i32,
    raster: RasterGlyph,
}

#[derive(Debug, Clone)]
pub struct LayoutGlyph {
    pub ch: char,
    pub face_idx: usize,
    pub glyph_id: u32,
    pub x_phys: i32,
    pub x_logical: f32,
    pub advance_phys: i32,
    pub left_phys: i32,
    pub top_phys: i32,
    pub width_phys: u32,
    pub height_phys: u32,
}

#[derive(Debug, Clone)]
pub struct TextLayout {
    pub glyphs: Vec<LayoutGlyph>,
    pub phys_px: u32,
    pub scale: f32,
    pub ascent_phys: i32,
    pub descent_phys: i32,
    pub line_height_phys: i32,
    /// Hinted physical line width (`max(x_phys + max(advance_phys, left_phys + width_phys))`).
    pub width_phys: i32,
    pub width_logical: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    face_idx: usize,
    glyph_id: u32,
    phys_px: u32,
    mode: TextMode,
}

// ---------------------------------------------------------------------------
// Thin Fontconfig `dlopen` resolver (resolves only 3–5 needed font file paths)
// ---------------------------------------------------------------------------

struct FcLib {
    handle: *mut libc::c_void,
    init_load: unsafe extern "C" fn() -> *mut libc::c_void,
    name_parse: unsafe extern "C" fn(*const u8) -> *mut libc::c_void,
    config_sub: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, libc::c_int) -> libc::c_int,
    default_sub: unsafe extern "C" fn(*mut libc::c_void),
    font_match: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, *mut libc::c_int) -> *mut libc::c_void,
    pattern_get_str: unsafe extern "C" fn(
        *const libc::c_void,
        *const libc::c_char,
        libc::c_int,
        *mut *const libc::c_char,
    ) -> libc::c_int,
    pattern_destroy: unsafe extern "C" fn(*mut libc::c_void),
    config_destroy: unsafe extern "C" fn(*mut libc::c_void),
}

impl FcLib {
    fn open() -> Option<Self> {
        unsafe {
            let h = libc::dlopen(c"libfontconfig.so.1".as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(p)
                }};
            }
            Some(Self {
                handle: h,
                init_load: sym!(c"FcInitLoadConfigAndFonts", unsafe extern "C" fn() -> *mut libc::c_void),
                name_parse: sym!(c"FcNameParse", unsafe extern "C" fn(*const u8) -> *mut libc::c_void),
                config_sub: sym!(
                    c"FcConfigSubstitute",
                    unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, libc::c_int) -> libc::c_int
                ),
                default_sub: sym!(c"FcDefaultSubstitute", unsafe extern "C" fn(*mut libc::c_void)),
                font_match: sym!(
                    c"FcFontMatch",
                    unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, *mut libc::c_int) -> *mut libc::c_void
                ),
                pattern_get_str: sym!(
                    c"FcPatternGetString",
                    unsafe extern "C" fn(
                        *const libc::c_void,
                        *const libc::c_char,
                        libc::c_int,
                        *mut *const libc::c_char,
                    ) -> libc::c_int
                ),
                pattern_destroy: sym!(c"FcPatternDestroy", unsafe extern "C" fn(*mut libc::c_void)),
                config_destroy: sym!(c"FcConfigDestroy", unsafe extern "C" fn(*mut libc::c_void)),
            })
        }
    }

    fn open_config(&self) -> Option<*mut libc::c_void> {
        let cfg = unsafe { (self.init_load)() };
        if cfg.is_null() { None } else { Some(cfg) }
    }

    fn close_config(&self, cfg: *mut libc::c_void) {
        unsafe {
            (self.config_destroy)(cfg);
        }
    }

    fn match_file_and_family_with(
        &self,
        cfg: *mut libc::c_void,
        pattern_str: &str,
    ) -> Option<(PathBuf, String)> {
        let c_pat = CString::new(pattern_str).ok()?;
        unsafe {
            let pat = (self.name_parse)(c_pat.as_ptr().cast());
            if pat.is_null() {
                return None;
            }
            (self.config_sub)(cfg, pat, FC_MATCH_PATTERN);
            (self.default_sub)(pat);
            let mut result: libc::c_int = 0;
            let matched = (self.font_match)(cfg, pat, &mut result);
            let out = if !matched.is_null() {
                let mut file_ptr: *const libc::c_char = std::ptr::null();
                let mut fam_ptr: *const libc::c_char = std::ptr::null();
                let file_ok = (self.pattern_get_str)(matched, c"file".as_ptr(), 0, &mut file_ptr)
                    == 0
                    && !file_ptr.is_null();
                let fam = if (self.pattern_get_str)(matched, c"family".as_ptr(), 0, &mut fam_ptr)
                    == 0
                    && !fam_ptr.is_null()
                {
                    CStr::from_ptr(fam_ptr).to_string_lossy().into_owned()
                } else {
                    String::new()
                };
                if file_ok {
                    let s = CStr::from_ptr(file_ptr).to_string_lossy().into_owned();
                    if !s.is_empty() {
                        Some((PathBuf::from(s), fam))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if !matched.is_null() {
                (self.pattern_destroy)(matched);
            }
            (self.pattern_destroy)(pat);
            out
        }
    }

    fn match_file_with(&self, cfg: *mut libc::c_void, pattern_str: &str) -> Option<PathBuf> {
        self.match_file_and_family_with(cfg, pattern_str).map(|(p, _)| p)
    }

    /// Match a font family ONLY if fontconfig actually resolved that family (not a generic fallback).
    fn match_exact_family(
        &self,
        cfg: *mut libc::c_void,
        family: &str,
        weight: &str,
    ) -> Option<PathBuf> {
        let (path, matched_fam) =
            self.match_file_and_family_with(cfg, &format!("{family}:weight={weight}"))?;
        if matched_fam.eq_ignore_ascii_case(family) {
            Some(path)
        } else {
            None
        }
    }
}

impl Drop for FcLib {
    fn drop(&mut self) {
        unsafe {
            libc::dlclose(self.handle);
        }
    }
}

/// Long-lived lazy Fontconfig session opened only when a glyph misses all preloaded faces.
struct FcSession {
    fc: FcLib,
    cfg: *mut libc::c_void,
}

impl FcSession {
    fn open() -> Option<Self> {
        let fc = FcLib::open()?;
        let cfg = fc.open_config()?;
        Some(Self { fc, cfg })
    }

    fn resolve_for_char(&self, ch: char, bold: bool) -> Option<PathBuf> {
        let weight = if bold { "bold" } else { "regular" };
        for &fam in preferred_script_families(ch) {
            if let Some(p) = self.fc.match_exact_family(self.cfg, fam, weight) {
                return Some(p);
            }
            if bold {
                if let Some(p) = self.fc.match_exact_family(self.cfg, fam, "regular") {
                    return Some(p);
                }
            }
        }
        let cp = ch as u32;
        if let Some(p) = self
            .fc
            .match_file_with(self.cfg, &format!("sans-serif:charset={cp:x}:weight={weight}"))
        {
            return Some(p);
        }
        if bold {
            self.fc
                .match_file_with(self.cfg, &format!("sans-serif:charset={cp:x}:weight=regular"))
        } else {
            None
        }
    }
}

impl Drop for FcSession {
    fn drop(&mut self) {
        self.fc.close_config(self.cfg);
    }
}

/// Preferred crisp Noto Sans families for major Unicode scripts so fontconfig selects
/// modern OpenType-capable sans-serif faces instead of legacy FreeSerif/FreeSans fallbacks.
fn preferred_script_families(ch: char) -> &'static [&'static str] {
    match ch as u32 {
        0x0530..=0x058F => &["Noto Sans Armenian"],
        0x0590..=0x05FF => &["Noto Sans Hebrew"],
        0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => {
            &["Noto Sans Arabic", "Noto Sans Arabic UI"]
        }
        0x0700..=0x074F => &["Noto Sans Syriac"],
        0x0780..=0x07BF => &["Noto Sans Thaana"],
        0x0900..=0x097F => &["Noto Sans Devanagari"],
        0x0980..=0x09FF => &["Noto Sans Bengali"],
        0x0A00..=0x0A7F => &["Noto Sans Gurmukhi"],
        0x0A80..=0x0AFF => &["Noto Sans Gujarati"],
        0x0B00..=0x0B7F => &["Noto Sans Oriya"],
        0x0B80..=0x0BFF => &["Noto Sans Tamil"],
        0x0C00..=0x0C7F => &["Noto Sans Telugu"],
        0x0C80..=0x0CFF => &["Noto Sans Kannada"],
        0x0D00..=0x0D7F => &["Noto Sans Malayalam"],
        0x0D80..=0x0DFF => &["Noto Sans Sinhala"],
        0x0E00..=0x0E7F => &["Noto Sans Thai"],
        0x0E80..=0x0EFF => &["Noto Sans Lao"],
        0x0F00..=0x0FFF => &["Noto Serif Tibetan", "Noto Sans Tibetan"],
        0x1000..=0x109F => &["Noto Sans Myanmar"],
        0x10A0..=0x10FF | 0x1C90..=0x1CBF => &["Noto Sans Georgian"],
        0x1200..=0x137F => &["Noto Sans Ethiopic"],
        0x13A0..=0x13FF => &["Noto Sans Cherokee"],
        0x1400..=0x167F => &["Noto Sans Canadian Aboriginal"],
        0x1780..=0x17FF => &["Noto Sans Khmer"],
        0x1800..=0x18AF => &["Noto Sans Mongolian"],
        0x2D30..=0x2D7F => &["Noto Sans Tifinagh"],
        0xA980..=0xA9DF => &["Noto Sans Javanese"],
        _ => &[],
    }
}

/// `true` for strong right-to-left alphabetic characters (Arabic, Persian, Urdu, Hebrew, Syriac, Thaana, N'Ko).
/// Digits (`0-9`, Arabic-Indic digits) are intentionally excluded so numbers remain LTR.
fn is_rtl_char(ch: char) -> bool {
    let cp = ch as u32;
    if matches!(cp, 0x0660..=0x0669 | 0x06F0..=0x06F9) {
        return false;
    }
    matches!(
        cp,
        0x0590..=0x05FF
            | 0x0600..=0x06FF
            | 0x0700..=0x07FF
            | 0x08A0..=0x08FF
            | 0xFB1D..=0xFDFF
            | 0xFE70..=0xFEFF
    )
}

/// `true` for Unicode combining marks / zero-width joiners that must stick to the preceding run & face.
fn is_combining_or_joiner(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x0900..=0x0903
            | 0x093A..=0x094F
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0981..=0x0983
            | 0x09BC..=0x09CD
            | 0x09D7
            | 0x0A01..=0x0A03
            | 0x0A3C..=0x0A4D
            | 0x0A70..=0x0A71
            | 0x0A81..=0x0A83
            | 0x0ABC..=0x0ACD
            | 0x0B01..=0x0B03
            | 0x0B3C..=0x0B4D
            | 0x0B55..=0x0B57
            | 0x0B82
            | 0x0BBE..=0x0BCD
            | 0x0BD7
            | 0x0C00..=0x0C04
            | 0x0C3E..=0x0C4D
            | 0x0C55..=0x0C56
            | 0x0C81..=0x0C83
            | 0x0CBC..=0x0CCD
            | 0x0CD5..=0x0CD6
            | 0x0D00..=0x0D03
            | 0x0D3B..=0x0D4D
            | 0x0D57
            | 0x0D81..=0x0D83
            | 0x0DCA..=0x0DDF
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x0EB1
            | 0x0EB4..=0x0EBC
            | 0x0EC8..=0x0ECD
            | 0x0F71..=0x0F84
            | 0x102B..=0x103E
            | 0x17B4..=0x17D3
            | 0x200C..=0x200D
            | 0xFE00..=0xFE0F
    )
}

/// `true` for zero-width variation selectors and invisible format characters that must never
/// produce tofu glyphs or phantom blank advances on the simple shaping path.
fn is_zero_width_ignorable(ch: char) -> bool {
    matches!(
        ch as u32,
        0x200B | 0x200C | 0x200D | 0x2060 | 0xFE00..=0xFE0F | 0xFEFF
    )
}

/// Area-averaged resampling of a FreeType premultiplied `FT_PIXEL_MODE_BGRA` bitmap.
/// Returns `(alpha_mask, premultiplied_bgra)` sized `dst_w x dst_h`.
unsafe fn resample_ft_bgra(
    bm: &FtBitmapRaw,
    dst_w: u32,
    dst_h: u32,
) -> (Vec<u8>, Vec<u8>) {
    let sw = bm.width as usize;
    let sh = bm.rows as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let mut alpha = vec![0u8; dw * dh];
    let mut bgra = vec![0u8; dw * dh * 4];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || bm.buffer.is_null() {
        return (alpha, bgra);
    }
    let pitch = bm.pitch;
    let row_ptr = |row: usize| -> *const u8 {
        if pitch >= 0 {
            bm.buffer.add(row * (pitch as usize))
        } else {
            bm.buffer.add(((sh - 1) - row) * ((-pitch) as usize))
        }
    };
    if sw == dw && sh == dh {
        for y in 0..dh {
            let src = std::slice::from_raw_parts(row_ptr(y), sw * 4);
            let dst_row = y * dw;
            bgra[dst_row * 4..(dst_row + dw) * 4].copy_from_slice(src);
            for x in 0..dw {
                alpha[dst_row + x] = src[x * 4 + 3];
            }
        }
        return (alpha, bgra);
    }
    let sx_scale = sw as f32 / dw as f32;
    let sy_scale = sh as f32 / dh as f32;
    for dy in 0..dh {
        let sy0 = dy as f32 * sy_scale;
        let sy1 = (dy + 1) as f32 * sy_scale;
        let iy0 = (sy0.floor() as usize).min(sh - 1);
        let iy1 = (sy1.ceil() as usize).clamp(iy0 + 1, sh);
        for dx in 0..dw {
            let sx0 = dx as f32 * sx_scale;
            let sx1 = (dx + 1) as f32 * sx_scale;
            let ix0 = (sx0.floor() as usize).min(sw - 1);
            let ix1 = (sx1.ceil() as usize).clamp(ix0 + 1, sw);
            let mut sb = 0.0f32;
            let mut sg = 0.0f32;
            let mut sr = 0.0f32;
            let mut sa = 0.0f32;
            let mut sw_tot = 0.0f32;
            for iy in iy0..iy1 {
                let wy = (sy1.min((iy + 1) as f32) - sy0.max(iy as f32)).max(0.0);
                if wy <= 0.0 {
                    continue;
                }
                let rptr = row_ptr(iy);
                for ix in ix0..ix1 {
                    let wx = (sx1.min((ix + 1) as f32) - sx0.max(ix as f32)).max(0.0);
                    let w = wx * wy;
                    if w <= 0.0 {
                        continue;
                    }
                    let px = rptr.add(ix * 4);
                    sb += *px as f32 * w;
                    sg += *px.add(1) as f32 * w;
                    sr += *px.add(2) as f32 * w;
                    sa += *px.add(3) as f32 * w;
                    sw_tot += w;
                }
            }
            if sw_tot > 0.0 {
                let a = (sa / sw_tot).round().clamp(0.0, 255.0) as u8;
                let b = (sb / sw_tot).round().clamp(0.0, a as f32) as u8;
                let g = (sg / sw_tot).round().clamp(0.0, a as f32) as u8;
                let r = (sr / sw_tot).round().clamp(0.0, a as f32) as u8;
                let di = dy * dw + dx;
                alpha[di] = a;
                let doff = di * 4;
                bgra[doff] = b;
                bgra[doff + 1] = g;
                bgra[doff + 2] = r;
                bgra[doff + 3] = a;
            }
        }
    }
    (alpha, bgra)
}

/// `true` when a character belongs to an RTL or complex OpenType script (Indic, Arabic/Persian,
/// Hebrew, Thai/Lao, Tibetan, Myanmar, Khmer, Javanese, combining marks) that benefits from
/// HarfBuzz GSUB/GPOS shaping. Fast-path Latin/Cyrillic/Greek/CJK stays 100% HarfBuzz-free.
fn needs_complex_shaping(ch: char) -> bool {
    if ch.is_ascii() {
        return false;
    }
    let cp = ch as u32;
    is_rtl_char(ch)
        || matches!(
            cp,
            0x0300..=0x036F       // Combining Diacritical Marks
            | 0x0900..=0x0DFF     // Devanagari, Bengali, Gurmukhi, Gujarati, Oriya, Tamil, Telugu, Kannada, Malayalam, Sinhala
            | 0x0E00..=0x0EFF     // Thai, Lao
            | 0x0F00..=0x0FFF     // Tibetan
            | 0x1000..=0x109F     // Myanmar
            | 0x1780..=0x17FF     // Khmer
            | 0x200C..=0x200D     // ZWNJ / ZWJ
            | 0xA980..=0xA9DF     // Javanese
        )
}

/// Thin lazy `dlopen("libharfbuzz.so.0")` shaper (opened only when a complex/RTL line is drawn).
struct HbLib {
    handle: *mut libc::c_void,
    ft_font_create: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void) -> *mut libc::c_void,
    ft_font_changed: unsafe extern "C" fn(*mut libc::c_void),
    ft_font_set_load_flags: unsafe extern "C" fn(*mut libc::c_void, i32),
    font_destroy: unsafe extern "C" fn(*mut libc::c_void),
    buffer_destroy: unsafe extern "C" fn(*mut libc::c_void),
    buffer_clear_contents: unsafe extern "C" fn(*mut libc::c_void),
    buffer_add_utf8: unsafe extern "C" fn(*mut libc::c_void, *const libc::c_char, i32, u32, i32),
    buffer_guess_segment_properties: unsafe extern "C" fn(*mut libc::c_void),
    buffer_set_direction: unsafe extern "C" fn(*mut libc::c_void, u32),
    shape: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, *const libc::c_void, u32),
    buffer_get_glyph_infos: unsafe extern "C" fn(*mut libc::c_void, *mut u32) -> *const HbGlyphInfo,
    buffer_get_glyph_positions:
        unsafe extern "C" fn(*mut libc::c_void, *mut u32) -> *const HbGlyphPosition,
    scratch_buf: *mut libc::c_void,
}

impl HbLib {
    fn open() -> Option<Self> {
        unsafe {
            let h = libc::dlopen(c"libharfbuzz.so.0".as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(p)
                }};
            }
            let buffer_create =
                sym!(c"hb_buffer_create", unsafe extern "C" fn() -> *mut libc::c_void);
            let scratch_buf = buffer_create();
            if scratch_buf.is_null() {
                libc::dlclose(h);
                return None;
            }
            Some(Self {
                handle: h,
                ft_font_create: sym!(
                    c"hb_ft_font_create",
                    unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void) -> *mut libc::c_void
                ),
                ft_font_changed: sym!(c"hb_ft_font_changed", unsafe extern "C" fn(*mut libc::c_void)),
                ft_font_set_load_flags: sym!(
                    c"hb_ft_font_set_load_flags",
                    unsafe extern "C" fn(*mut libc::c_void, i32)
                ),
                font_destroy: sym!(c"hb_font_destroy", unsafe extern "C" fn(*mut libc::c_void)),
                buffer_destroy: sym!(c"hb_buffer_destroy", unsafe extern "C" fn(*mut libc::c_void)),
                buffer_clear_contents: sym!(
                    c"hb_buffer_clear_contents",
                    unsafe extern "C" fn(*mut libc::c_void)
                ),
                buffer_add_utf8: sym!(
                    c"hb_buffer_add_utf8",
                    unsafe extern "C" fn(*mut libc::c_void, *const libc::c_char, i32, u32, i32)
                ),
                buffer_guess_segment_properties: sym!(
                    c"hb_buffer_guess_segment_properties",
                    unsafe extern "C" fn(*mut libc::c_void)
                ),
                buffer_set_direction: sym!(
                    c"hb_buffer_set_direction",
                    unsafe extern "C" fn(*mut libc::c_void, u32)
                ),
                shape: sym!(
                    c"hb_shape",
                    unsafe extern "C" fn(
                        *mut libc::c_void,
                        *mut libc::c_void,
                        *const libc::c_void,
                        u32,
                    )
                ),
                buffer_get_glyph_infos: sym!(
                    c"hb_buffer_get_glyph_infos",
                    unsafe extern "C" fn(*mut libc::c_void, *mut u32) -> *const HbGlyphInfo
                ),
                buffer_get_glyph_positions: sym!(
                    c"hb_buffer_get_glyph_positions",
                    unsafe extern "C" fn(*mut libc::c_void, *mut u32) -> *const HbGlyphPosition
                ),
                scratch_buf,
            })
        }
    }
}

impl Drop for HbLib {
    fn drop(&mut self) {
        unsafe {
            if !self.scratch_buf.is_null() {
                (self.buffer_destroy)(self.scratch_buf);
            }
            libc::dlclose(self.handle);
        }
    }
}

/// Read desktop UI/mono family from Xfce `xsettings.xml` (`/Gtk/FontName` or `/Gtk/MonospaceFontName`),
/// matching `nfua_common/fonts.py`'s `DESKTOP_KEYS` lookup!
fn read_xsettings_font_family(prop_name: &str) -> Option<String> {
    let p = paths::xdg_base(paths::XdgKind::Config)
        .join("xfce4/xfconf/xfce-perchannel-xml/xsettings.xml");
    let raw = std::fs::read_to_string(p).ok()?;
    let needle = format!("name=\"{prop_name}\"");
    let idx = raw.find(&needle)?;
    let tail = &raw[idx..];
    let v_idx = tail.find("value=\"")?;
    let rest = &tail[v_idx + 7..];
    let end = rest.find('"')?;
    let full = rest[..end].trim();
    if full.is_empty() {
        return None;
    }
    // Strip trailing point size & style words (e.g. "Arial 10" -> "Arial", "Liberation Sans Regular 10" -> "Liberation Sans")
    let mut parts: Vec<&str> = full.split_whitespace().collect();
    while let Some(&last) = parts.last() {
        let is_size = last.chars().all(|c| c.is_ascii_digit() || c == '.');
        let is_style = matches!(
            last.to_ascii_lowercase().as_str(),
            "regular" | "bold" | "italic" | "oblique" | "medium" | "light" | "semibold"
        );
        if is_size || is_style {
            parts.pop();
        } else {
            break;
        }
    }
    let fam = parts.join(" ");
    if fam.is_empty() { None } else { Some(fam) }
}

/// Resolve a font family pattern via `libfontconfig`, honoring `~/.config/nfua/shell/font-roles.json`.
pub fn resolve_role_family(role: &str) -> Option<String> {
    let roles_path = paths::shell_file("font-roles.json");
    let map = config::read(&roles_path);
    map.get(role)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Resolve the small ordered set of font paths for `(ui_regular, ui_bold, mono, fallbacks)`.
/// Matches `nfua_common/fonts.py` exact preference chain:
/// - `ui`: override -> `font-roles.json` -> xsettings `/Gtk/FontName` -> exact `"Arial"` if installed -> `"Liberation Sans"` -> `"Arimo"` -> `"Selawik"` -> `"sans-serif"`.
/// - `mono`: `font-roles.json` -> xsettings `/Gtk/MonospaceFontName` -> exact `"Noto Mono"` -> `"Liberation Mono"` -> `"monospace"`.
pub fn resolve_font_paths(
    override_ui: Option<&str>,
) -> (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>, Vec<PathBuf>) {
    let Some(fc) = FcLib::open() else {
        return (None, None, None, Vec::new());
    };
    let Some(cfg) = fc.open_config() else {
        return (None, None, None, Vec::new());
    };

    let explicit_ui = override_ui
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| resolve_role_family("ui"))
        .or_else(|| read_xsettings_font_family("FontName"));

    let mut ui_candidates: Vec<String> = Vec::new();
    if let Some(f) = explicit_ui {
        ui_candidates.push(f);
    }
    for fam in ["Arial", "Liberation Sans", "Arimo", "Selawik"] {
        if !ui_candidates.iter().any(|c| c.eq_ignore_ascii_case(fam)) {
            ui_candidates.push(fam.to_string());
        }
    }

    let mut chosen_ui_fam: Option<String> = None;
    let mut ui_reg: Option<PathBuf> = None;
    for fam in &ui_candidates {
        if let Some(p) = fc.match_exact_family(cfg, fam, "regular") {
            chosen_ui_fam = Some(fam.clone());
            ui_reg = Some(p);
            break;
        }
    }
    if ui_reg.is_none() {
        ui_reg = fc.match_file_with(cfg, "sans-serif:weight=regular");
    }
    let ui_bold = if let Some(ref fam) = chosen_ui_fam {
        fc.match_exact_family(cfg, fam, "bold")
            .or_else(|| fc.match_file_with(cfg, &format!("{fam}:weight=bold")))
    } else {
        fc.match_file_with(cfg, "sans-serif:weight=bold")
    };

    let explicit_mono = resolve_role_family("mono")
        .or_else(|| read_xsettings_font_family("MonospaceFontName"));
    let mut mono_candidates: Vec<String> = Vec::new();
    if let Some(f) = explicit_mono {
        mono_candidates.push(f);
    }
    for fam in ["Noto Mono", "Liberation Mono"] {
        if !mono_candidates.iter().any(|c| c.eq_ignore_ascii_case(fam)) {
            mono_candidates.push(fam.to_string());
        }
    }
    let mut mono: Option<PathBuf> = None;
    for fam in &mono_candidates {
        if let Some(p) = fc.match_exact_family(cfg, fam, "regular") {
            mono = Some(p);
            break;
        }
    }
    if mono.is_none() {
        mono = fc.match_file_with(cfg, "monospace:weight=regular");
    }

    // Compact fallback chain for full Ukrainian Cyrillic (`є і ї ґ`) and UI symbols
    let mut fallbacks = Vec::new();
    for query in [
        "Liberation Sans:weight=regular",
        "DejaVu Sans:weight=regular",
        "Noto Sans:weight=regular",
        "Noto Sans Symbols 2:weight=regular",
    ] {
        if let Some(p) = fc.match_file_with(cfg, query) {
            if Some(&p) != ui_reg.as_ref() && !fallbacks.contains(&p) {
                fallbacks.push(p);
            }
        }
    }
    fc.close_config(cfg);
    (ui_reg, ui_bold, mono, fallbacks)
}

/// Ordered CJK fallback families (first installed one wins).
pub const CJK_FALLBACK_FAMILIES: [&str; 8] = [
    "Noto Sans CJK SC",
    "Noto Sans CJK JP",
    "Noto Sans CJK KR",
    "Noto Serif CJK SC",
    "Source Han Sans SC",
    "WenQuanYi Zen Hei",
    "WenQuanYi Micro Hei",
    "Droid Sans Fallback",
];

/// Known CJK fallback font file names (used only when fontconfig is unavailable).
pub const CJK_FALLBACK_FILES: [&str; 7] = [
    "NotoSansCJK-Regular.ttc",
    "NotoSansCJKsc-Regular.otf",
    "NotoSerifCJK-Regular.ttc",
    "wqy-zenhei.ttc",
    "wqy-microhei.ttc",
    "DroidSansFallbackFull.ttf",
    "DroidSansFallback.ttf",
];

/// `true` for code points that need a CJK-capable font (Han, Kana, Hangul, CJK
/// punctuation / full-width forms). Used to keep the CJK face lazy: it is only
/// resolved + loaded the first time such a glyph misses every regular face.
pub fn is_cjk_char(ch: char) -> bool {
    matches!(ch as u32,
        0x1100..=0x11FF       // Hangul Jamo
        | 0x2E80..=0x2FDF     // CJK radicals, Kangxi
        | 0x2FF0..=0x303F     // ideographic description, CJK symbols & punctuation
        | 0x3040..=0x30FF     // Hiragana, Katakana
        | 0x3100..=0x31FF     // Bopomofo, Hangul compat, Kanbun, Katakana ext
        | 0x3200..=0x4DBF     // enclosed CJK, compat, Ext A
        | 0x4E00..=0x9FFF     // CJK Unified Ideographs
        | 0xA960..=0xA97F     // Hangul Jamo Ext A
        | 0xAC00..=0xD7FF     // Hangul syllables + Jamo Ext B
        | 0xF900..=0xFAFF     // CJK compat ideographs
        | 0xFE30..=0xFE4F     // CJK compat forms
        | 0xFF00..=0xFFEF     // half/full-width forms
        | 0x20000..=0x3134F   // Ext B..G
    )
}

/// Standard font directories (system + per-user, from env; no hardcoded user paths).
fn font_search_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
    ];
    if let Some(d) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(d).join("fonts"));
    } else if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(h).join(".local/share/fonts"));
    }
    dirs
}

/// Depth-limited search for the first file whose name is in `names` (priority = `names` order).
fn find_font_file_in(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    fn walk(dir: &std::path::Path, depth: u32, names: &[&str], best: &mut Option<(usize, PathBuf)>) {
        if depth > 4 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for ent in rd.flatten() {
            let path = ent.path();
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_dir() {
                walk(&path, depth + 1, names, best);
            } else if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
                if let Some(rank) = names.iter().position(|n| n.eq_ignore_ascii_case(fname)) {
                    if best.as_ref().is_none_or(|(r, _)| rank < *r) {
                        *best = Some((rank, path));
                    }
                }
            }
        }
    }
    let mut best = None;
    for d in dirs {
        walk(d, 0, names, &mut best);
        if matches!(best, Some((0, _))) {
            break;
        }
    }
    best.map(|(_, p)| p)
}

/// Resolve an installed CJK-capable fallback font file (fontconfig exact family first,
/// then a scan of the standard font directories). `None` when no CJK font is installed.
pub fn resolve_cjk_font_path() -> Option<PathBuf> {
    if let Some(fc) = FcLib::open() {
        if let Some(cfg) = fc.open_config() {
            let mut found = None;
            for fam in CJK_FALLBACK_FAMILIES {
                if let Some(p) = fc.match_exact_family(cfg, fam, "regular") {
                    found = Some(p);
                    break;
                }
            }
            fc.close_config(cfg);
            if found.is_some() {
                return found;
            }
        }
    }
    find_font_file_in(&font_search_dirs(), &CJK_FALLBACK_FILES)
}

// ---------------------------------------------------------------------------
// Thin FreeType `dlopen` engine + 512-entry LRU glyph cache
// ---------------------------------------------------------------------------

struct FtLib {
    handle: *mut libc::c_void,
    library: *mut libc::c_void,
    new_face: unsafe extern "C" fn(
        *mut libc::c_void,
        *const libc::c_char,
        libc::c_long,
        *mut *mut libc::c_void,
    ) -> libc::c_int,
    done_face: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    done_ft: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    set_pixel_sizes: unsafe extern "C" fn(*mut libc::c_void, u32, u32) -> libc::c_int,
    select_size: unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_int,
    get_char_index: unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> u32,
    load_glyph: unsafe extern "C" fn(*mut libc::c_void, u32, i32) -> libc::c_int,
    render_glyph: unsafe extern "C" fn(*mut libc::c_void, u32) -> libc::c_int,
}

impl FtLib {
    fn open() -> Option<Self> {
        unsafe {
            let h = libc::dlopen(c"libfreetype.so.6".as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(p)
                }};
            }
            let init_ft = sym!(
                c"FT_Init_FreeType",
                unsafe extern "C" fn(*mut *mut libc::c_void) -> libc::c_int
            );
            let mut library: *mut libc::c_void = std::ptr::null_mut();
            if init_ft(&mut library) != 0 || library.is_null() {
                libc::dlclose(h);
                return None;
            }
            Some(Self {
                handle: h,
                library,
                new_face: sym!(
                    c"FT_New_Face",
                    unsafe extern "C" fn(
                        *mut libc::c_void,
                        *const libc::c_char,
                        libc::c_long,
                        *mut *mut libc::c_void,
                    ) -> libc::c_int
                ),
                done_face: sym!(c"FT_Done_Face", unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int),
                done_ft: sym!(c"FT_Done_FreeType", unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int),
                set_pixel_sizes: sym!(
                    c"FT_Set_Pixel_Sizes",
                    unsafe extern "C" fn(*mut libc::c_void, u32, u32) -> libc::c_int
                ),
                select_size: sym!(
                    c"FT_Select_Size",
                    unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_int
                ),
                get_char_index: sym!(
                    c"FT_Get_Char_Index",
                    unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> u32
                ),
                load_glyph: sym!(
                    c"FT_Load_Glyph",
                    unsafe extern "C" fn(*mut libc::c_void, u32, i32) -> libc::c_int
                ),
                render_glyph: sym!(
                    c"FT_Render_Glyph",
                    unsafe extern "C" fn(*mut libc::c_void, u32) -> libc::c_int
                ),
            })
        }
    }
}

impl Drop for FtLib {
    fn drop(&mut self) {
        unsafe {
            (self.done_ft)(self.library);
            libc::dlclose(self.handle);
        }
    }
}

struct LoadedFace {
    ptr: *mut libc::c_void,
    path: PathBuf,
    last_phys_px: u32,
    strike_scale: f32,
    has_color: bool,
    hb_font: *mut libc::c_void,
    hb_px: u32,
    hb_load_flags: i32,
}

unsafe fn face_has_color(face_ptr: *mut libc::c_void) -> bool {
    let flags = *(face_ptr.cast::<u8>().add(FT_FACE_FLAGS_OFFSET).cast::<libc::c_long>());
    (flags & FT_FACE_FLAG_COLOR) != 0
}

/// Shared dual-mode FreeType + Fontconfig (+ lazy HarfBuzz) text engine.
pub struct TextEngine {
    ft: FtLib,
    faces: Vec<LoadedFace>,
    ui_regular_idx: usize,
    ui_bold_idx: usize,
    mono_idx: usize,
    fallback_indices: Vec<usize>,
    static_fallback_count: usize,
    bold_fallback_indices: Vec<usize>,
    /// Lazy CJK face: `None` = not tried yet, `Some(None)` = none installed.
    cjk_face: Option<Option<usize>>,
    /// Lazy Fontconfig session for dynamic per-script/per-codepoint fallback.
    fc_cache: Option<Option<FcSession>>,
    /// Negative cache for `(is_bold, codepoint)` pairs with no installed glyph.
    missed_cps: HashSet<(bool, u32)>,
    /// Lazy HarfBuzz shaper (opened only when an RTL or complex-script line is drawn).
    hb: Option<Option<HbLib>>,
    override_ui_family: Option<String>,
    roles_sig: Option<crate::config::FileSig>,
    mode: TextMode,
    cache: HashMap<CacheKey, usize>,
    slots: Vec<CacheSlot>,
    clock_hand: usize,
}

impl TextEngine {
    /// Initialize the engine with font paths resolved via `libfontconfig` and smoothing
    /// read from `~/.config/nfua/shell/fonts.json`.
    pub fn new(override_ui_family: Option<&str>) -> Option<Self> {
        let ft = FtLib::open()?;
        let (ui_reg, ui_bold, mono, fallbacks) = resolve_font_paths(override_ui_family);
        let mut faces: Vec<LoadedFace> = Vec::new();

        let mut add_face = |opt_path: Option<PathBuf>| -> Option<usize> {
            let path = opt_path?;
            if let Some(pos) = faces.iter().position(|f| f.path == path) {
                return Some(pos);
            }
            let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
            let mut ptr: *mut libc::c_void = std::ptr::null_mut();
            let rc = unsafe { (ft.new_face)(ft.library, c_path.as_ptr(), 0, &mut ptr) };
            if rc != 0 || ptr.is_null() {
                return None;
            }
            let idx = faces.len();
            let has_color = unsafe { face_has_color(ptr) };
            faces.push(LoadedFace {
                ptr,
                path,
                last_phys_px: 0,
                strike_scale: 1.0,
                has_color,
                hb_font: std::ptr::null_mut(),
                hb_px: 0,
                hb_load_flags: 0,
            });
            Some(idx)
        };

        let ui_regular_idx = add_face(ui_reg)?;
        let ui_bold_idx = add_face(ui_bold).unwrap_or(ui_regular_idx);
        let mono_idx = add_face(mono).unwrap_or(ui_regular_idx);
        let mut fallback_indices = Vec::new();
        for fb in fallbacks {
            if let Some(idx) = add_face(Some(fb)) {
                if !fallback_indices.contains(&idx) {
                    fallback_indices.push(idx);
                }
            }
        }
        let static_fallback_count = fallback_indices.len();

        let mode = TextMode::from(theme::font_smoothing());
        let roles_sig = crate::config::signature(&paths::shell_file("font-roles.json"));
        Some(Self {
            ft,
            faces,
            ui_regular_idx,
            ui_bold_idx,
            mono_idx,
            fallback_indices,
            static_fallback_count,
            bold_fallback_indices: Vec::new(),
            cjk_face: None,
            fc_cache: None,
            missed_cps: HashSet::new(),
            hb: None,
            override_ui_family: override_ui_family.map(str::to_string),
            roles_sig,
            mode,
            cache: HashMap::with_capacity(GLYPH_CACHE_CAP),
            slots: Vec::with_capacity(GLYPH_CACHE_CAP),
            clock_hand: 0,
        })
    }

    pub fn mode(&self) -> TextMode {
        self.mode
    }

    /// Update rendering mode (`mode` is part of [`CacheKey`], so switching preserves cached glyphs).
    pub fn set_mode(&mut self, mode: TextMode) {
        self.mode = mode;
    }

    /// Re-read `~/.config/nfua/shell/fonts.json` and `font-roles.json`, reloading faces if
    /// configured system font families changed.
    pub fn reload_smoothing(&mut self) {
        let cur_roles = crate::config::signature(&paths::shell_file("font-roles.json"));
        if cur_roles != self.roles_sig {
            if let Some(fresh) = Self::new(self.override_ui_family.as_deref()) {
                *self = fresh;
                return;
            }
            self.roles_sig = cur_roles;
        }
        self.set_mode(TextMode::from(theme::font_smoothing()));
    }

    /// Drop all cached glyph bitmaps (call on DPI/scale or font face change).
    pub fn flush_cache(&mut self) {
        self.cache.clear();
        self.slots.clear();
        self.clock_hand = 0;
    }

    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    /// Primary font file path (useful for `--status` / diagnostics).
    pub fn primary_font_path(&self) -> &PathBuf {
        &self.faces[self.ui_regular_idx].path
    }

    fn role_face_idx(&self, role: FontRole) -> usize {
        match role {
            FontRole::UiRegular => self.ui_regular_idx,
            FontRole::UiBold => self.ui_bold_idx,
            FontRole::Mono => self.mono_idx,
        }
    }

    fn ensure_face_size(&mut self, face_idx: usize, phys_px: u32) {
        let px = phys_px.max(1);
        if self.faces[face_idx].last_phys_px != px {
            let face_ptr = self.faces[face_idx].ptr;
            let strike_scale = unsafe {
                if (self.ft.set_pixel_sizes)(face_ptr, 0, px) == 0 {
                    1.0f32
                } else {
                    // Fixed-strike bitmap face (e.g. NotoColorEmoji.ttf): select the best strike
                    // via FT_Select_Size and compute the scale factor to target `px`.
                    let face_bytes = face_ptr.cast::<u8>();
                    let num_fixed = *(face_bytes
                        .add(FT_FACE_NUM_FIXED_SIZES_OFFSET)
                        .cast::<libc::c_int>());
                    let avail_ptr = *(face_bytes
                        .add(FT_FACE_AVAILABLE_SIZES_OFFSET)
                        .cast::<*const u8>());
                    if num_fixed > 0 && !avail_ptr.is_null() {
                        let mut best_ge: Option<(libc::c_int, i32)> = None;
                        let mut largest: (libc::c_int, i32) = (0, 0);
                        for i in 0..num_fixed {
                            let entry = avail_ptr.add((i as usize) * FT_BITMAP_SIZE_STRUCT_SIZE);
                            let h_raw = *(entry
                                .add(FT_BITMAP_SIZE_HEIGHT_OFFSET)
                                .cast::<i16>()) as i32;
                            let y_ppem = *(entry
                                .add(FT_BITMAP_SIZE_Y_PPEM_OFFSET)
                                .cast::<libc::c_long>());
                            let sh = if h_raw > 0 {
                                h_raw
                            } else {
                                ((y_ppem + 32) >> 6).max(1) as i32
                            };
                            if sh >= px as i32 && best_ge.is_none_or(|(_, bh)| sh < bh) {
                                best_ge = Some((i, sh));
                            }
                            if sh > largest.1 {
                                largest = (i, sh);
                            }
                        }
                        let (best_idx, best_h) = best_ge.unwrap_or(largest);
                        if (self.ft.select_size)(face_ptr, best_idx) == 0 && best_h > 0 {
                            (px as f32) / (best_h as f32)
                        } else {
                            1.0f32
                        }
                    } else {
                        1.0f32
                    }
                }
            };
            self.faces[face_idx].last_phys_px = px;
            self.faces[face_idx].strike_scale = strike_scale;
        }
    }

    fn face_metrics(&mut self, face_idx: usize, phys_px: u32) -> (i32, i32, i32) {
        self.ensure_face_size(face_idx, phys_px);
        unsafe {
            let face_bytes = self.faces[face_idx].ptr.cast::<u8>();
            let size_ptr = *(face_bytes.add(FT_FACE_SIZE_OFFSET).cast::<*const u8>());
            if size_ptr.is_null() {
                let asc = ((phys_px as f32) * 0.8).round() as i32;
                let desc = ((phys_px as f32) * 0.2).round() as i32;
                return (asc, desc, phys_px as i32);
            }
            let metrics_ptr = size_ptr.add(FT_SIZE_METRICS_OFFSET);
            let asc_26_6 = *(metrics_ptr.add(FT_METRICS_ASCENDER_OFFSET).cast::<libc::c_long>());
            let desc_26_6 = *(metrics_ptr.add(FT_METRICS_DESCENDER_OFFSET).cast::<libc::c_long>());
            let h_26_6 = *(metrics_ptr.add(FT_METRICS_HEIGHT_OFFSET).cast::<libc::c_long>());
            let asc = ((asc_26_6 + 32) >> 6) as i32;
            let desc = ((-desc_26_6 + 32) >> 6) as i32;
            let lh = ((h_26_6 + 32) >> 6).max(phys_px as libc::c_long) as i32;
            (asc, desc, lh)
        }
    }

    /// Load a font face from `path` (deduplicated by path, bounded at `MAX_LOADED_FACES`).
    fn load_face(&mut self, path: PathBuf) -> Option<usize> {
        if let Some(pos) = self.faces.iter().position(|f| f.path == path) {
            return Some(pos);
        }
        if self.faces.len() >= MAX_LOADED_FACES {
            return None;
        }
        let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
        let mut ptr: *mut libc::c_void = std::ptr::null_mut();
        let rc = unsafe { (self.ft.new_face)(self.ft.library, c_path.as_ptr(), 0, &mut ptr) };
        if rc != 0 || ptr.is_null() {
            return None;
        }
        let has_color = unsafe { face_has_color(ptr) };
        self.faces.push(LoadedFace {
            ptr,
            path,
            last_phys_px: 0,
            strike_scale: 1.0,
            has_color,
            hb_font: std::ptr::null_mut(),
            hb_px: 0,
            hb_load_flags: 0,
        });
        Some(self.faces.len() - 1)
    }

    /// Lazily resolve + load the CJK fallback face (zero cost until a CJK glyph misses).
    fn cjk_face_idx(&mut self) -> Option<usize> {
        if let Some(state) = self.cjk_face {
            return state;
        }
        let idx = resolve_cjk_font_path().and_then(|p| self.load_face(p));
        self.cjk_face = Some(idx);
        idx
    }

    /// `true` once the lazy CJK face has been looked up (for diagnostics / tests).
    pub fn cjk_fallback_loaded(&self) -> bool {
        matches!(self.cjk_face, Some(Some(_)))
    }

    /// Lazily resolve a font for `ch` via `libfontconfig` (opened only on first glyph miss).
    fn resolve_dynamic_fallback(&mut self, ch: char, bold: bool) -> Option<(usize, u32)> {
        if ch.is_control() || self.faces.len() >= MAX_LOADED_FACES {
            return None;
        }
        let cp = ch as u32;
        if self.missed_cps.contains(&(bold, cp)) {
            return None;
        }
        if self.fc_cache.is_none() {
            self.fc_cache = Some(FcSession::open());
        }
        let path = self
            .fc_cache
            .as_ref()
            .and_then(|opt| opt.as_ref())
            .and_then(|sess| sess.resolve_for_char(ch, bold));
        if let Some(p) = path {
            if let Some(idx) = self.load_face(p) {
                let gid = unsafe { (self.ft.get_char_index)(self.faces[idx].ptr, cp as libc::c_ulong) };
                if gid != 0 {
                    if bold {
                        if !self.bold_fallback_indices.contains(&idx) {
                            self.bold_fallback_indices.push(idx);
                        }
                    } else if !self.fallback_indices.contains(&idx) {
                        self.fallback_indices.push(idx);
                    }
                    return Some((idx, gid));
                }
            }
        }
        self.missed_cps.insert((bold, cp));
        None
    }

    fn resolve_glyph(&mut self, role: FontRole, ch: char) -> (usize, u32) {
        let is_bold = matches!(role, FontRole::UiBold);
        let (face, gid) = self.resolve_glyph_regular(role, ch);
        if gid != 0 {
            return (face, gid);
        }
        if is_cjk_char(ch) {
            if let Some(cjk) = self.cjk_face_idx() {
                let cgid =
                    unsafe { (self.ft.get_char_index)(self.faces[cjk].ptr, ch as libc::c_ulong) };
                if cgid != 0 {
                    return (cjk, cgid);
                }
            }
        }
        // Dynamic per-script / per-codepoint fontconfig fallback (Tamil, Indic, Arabic, Thai, etc.).
        if let Some(hit) = self.resolve_dynamic_fallback(ch, is_bold) {
            return hit;
        }
        // If bold lookup didn't find a bold script face, check already-loaded dynamic regular fallbacks
        // and try a regular dynamic lookup as last resort.
        if is_bold {
            let cp = ch as libc::c_ulong;
            for &fb in &self.fallback_indices[self.static_fallback_count..] {
                let fgid = unsafe { (self.ft.get_char_index)(self.faces[fb].ptr, cp) };
                if fgid != 0 {
                    return (fb, fgid);
                }
            }
            if let Some(hit) = self.resolve_dynamic_fallback(ch, false) {
                return hit;
            }
        }
        (face, 0)
    }

    fn resolve_glyph_regular(&self, role: FontRole, ch: char) -> (usize, u32) {
        let primary = self.role_face_idx(role);
        let cp = ch as libc::c_ulong;
        let gid = unsafe { (self.ft.get_char_index)(self.faces[primary].ptr, cp) };
        if gid != 0 {
            return (primary, gid);
        }
        if matches!(role, FontRole::UiBold) {
            for &fb in &self.bold_fallback_indices {
                let fgid = unsafe { (self.ft.get_char_index)(self.faces[fb].ptr, cp) };
                if fgid != 0 {
                    return (fb, fgid);
                }
            }
        }
        if primary != self.ui_regular_idx {
            let gid_r =
                unsafe { (self.ft.get_char_index)(self.faces[self.ui_regular_idx].ptr, cp) };
            if gid_r != 0 {
                return (self.ui_regular_idx, gid_r);
            }
        }
        let search_slice = if matches!(role, FontRole::UiBold) {
            &self.fallback_indices[..self.static_fallback_count]
        } else {
            &self.fallback_indices[..]
        };
        for &fb in search_slice {
            let fgid = unsafe { (self.ft.get_char_index)(self.faces[fb].ptr, cp) };
            if fgid != 0 {
                return (fb, fgid);
            }
        }
        (primary, 0)
    }

    fn rasterize_cached(&mut self, face_idx: usize, glyph_id: u32, phys_px: u32) -> RasterGlyph {
        let key = CacheKey {
            face_idx,
            glyph_id,
            phys_px,
            mode: self.mode,
        };
        if let Some(&idx) = self.cache.get(&key) {
            self.slots[idx].used = true;
            return self.slots[idx].glyph.clone();
        }

        self.ensure_face_size(face_idx, phys_px);
        let has_color = self.faces[face_idx].has_color;
        let strike_scale = self.faces[face_idx].strike_scale;
        let (load_flags, render_mode) = if has_color {
            (FT_LOAD_DEFAULT | FT_LOAD_COLOR, FT_RENDER_MODE_NORMAL)
        } else {
            match self.mode {
                TextMode::HardPixel => (
                    FT_LOAD_DEFAULT | FT_LOAD_TARGET_MONO | FT_LOAD_MONOCHROME,
                    FT_RENDER_MODE_MONO,
                ),
                TextMode::Smooth => (FT_LOAD_DEFAULT | FT_LOAD_TARGET_LIGHT, FT_RENDER_MODE_NORMAL),
            }
        };

        let glyph = unsafe {
            let face_ptr = self.faces[face_idx].ptr;
            if (self.ft.load_glyph)(face_ptr, glyph_id, load_flags) != 0 {
                RasterGlyph {
                    width: 0,
                    height: 0,
                    left: 0,
                    top: 0,
                    advance_phys: (phys_px / 2) as i32,
                    alpha: Arc::from([]),
                    bgra: None,
                }
            } else {
                let slot_ptr = *(face_ptr.cast::<u8>().add(FT_FACE_GLYPH_OFFSET).cast::<*mut u8>());
                let pre_bm = *(slot_ptr.add(FT_SLOT_BITMAP_OFFSET).cast::<FtBitmapRaw>());
                if pre_bm.pixel_mode != FT_PIXEL_MODE_BGRA {
                    let _ = (self.ft.render_glyph)(slot_ptr.cast(), render_mode);
                }
                let adv_x = *(slot_ptr.add(FT_SLOT_ADVANCE_OFFSET).cast::<libc::c_long>());
                let raw_advance = ((adv_x + 32) >> 6) as i32;
                let raw_left = *(slot_ptr.add(FT_SLOT_BITMAP_LEFT_OFFSET).cast::<libc::c_int>());
                let raw_top = *(slot_ptr.add(FT_SLOT_BITMAP_TOP_OFFSET).cast::<libc::c_int>());
                let bm = *(slot_ptr.add(FT_SLOT_BITMAP_OFFSET).cast::<FtBitmapRaw>());
                let w = bm.width;
                let h = bm.rows;
                if bm.pixel_mode == FT_PIXEL_MODE_BGRA && w > 0 && h > 0 && !bm.buffer.is_null() {
                    let (dst_w, dst_h, left, top, advance_phys) = if (strike_scale - 1.0).abs() > 1e-4 {
                        let dw = ((w as f32) * strike_scale).round().max(1.0) as u32;
                        let dh = ((h as f32) * strike_scale).round().max(1.0) as u32;
                        let sl = ((raw_left as f32) * strike_scale).round() as i32;
                        let st = ((raw_top as f32) * strike_scale).round() as i32;
                        let sa = ((raw_advance as f32) * strike_scale).round().max(dw as f32) as i32;
                        (dw, dh, sl, st, sa)
                    } else {
                        (w, h, raw_left, raw_top, raw_advance.max(w as i32))
                    };
                    let (alpha, bgra) = resample_ft_bgra(&bm, dst_w, dst_h);
                    RasterGlyph {
                        width: dst_w,
                        height: dst_h,
                        left,
                        top,
                        advance_phys,
                        alpha: Arc::<[u8]>::from(alpha),
                        bgra: Some(Arc::<[u8]>::from(bgra)),
                    }
                } else {
                    let mut alpha = vec![0u8; (w as usize) * (h as usize)];
                    if w > 0 && h > 0 && !bm.buffer.is_null() {
                        let pitch = bm.pitch;
                        for row in 0..h as usize {
                            let row_ptr = if pitch >= 0 {
                                bm.buffer.add(row * (pitch as usize))
                            } else {
                                bm.buffer.add(((h as usize - 1) - row) * ((-pitch) as usize))
                            };
                            match bm.pixel_mode {
                                FT_PIXEL_MODE_MONO => {
                                    // Strictly 1-bit MSB-first unpacking -> ONLY 0 or 255!
                                    for col in 0..w as usize {
                                        let byte = *row_ptr.add(col >> 3);
                                        let bit = (byte >> (7 - (col & 7))) & 1;
                                        alpha[row * (w as usize) + col] = if bit != 0 { 255 } else { 0 };
                                    }
                                }
                                FT_PIXEL_MODE_GRAY => {
                                    let src = std::slice::from_raw_parts(row_ptr, w as usize);
                                    let dst = &mut alpha[row * (w as usize)..(row + 1) * (w as usize)];
                                    if self.mode == TextMode::HardPixel {
                                        for (d, &s) in dst.iter_mut().zip(src.iter()) {
                                            *d = if s >= 128 { 255 } else { 0 };
                                        }
                                    } else {
                                        dst.copy_from_slice(src);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    RasterGlyph {
                        width: w,
                        height: h,
                        left: raw_left,
                        top: raw_top,
                        advance_phys: raw_advance,
                        alpha: Arc::<[u8]>::from(alpha),
                        bgra: None,
                    }
                }
            }
        };

        if self.slots.len() < GLYPH_CACHE_CAP {
            let idx = self.slots.len();
            self.slots.push(CacheSlot {
                key,
                glyph: glyph.clone(),
                used: true,
            });
            self.cache.insert(key, idx);
        } else {
            loop {
                if !self.slots[self.clock_hand].used {
                    let old_key = self.slots[self.clock_hand].key;
                    self.cache.remove(&old_key);
                    self.slots[self.clock_hand] = CacheSlot {
                        key,
                        glyph: glyph.clone(),
                        used: true,
                    };
                    self.cache.insert(key, self.clock_hand);
                    self.clock_hand = (self.clock_hand + 1) % self.slots.len();
                    break;
                }
                self.slots[self.clock_hand].used = false;
                self.clock_hand = (self.clock_hand + 1) % self.slots.len();
            }
        }
        glyph
    }

    /// Return `(ascent_phys, descent_phys, line_height_phys)` for `logical_px` at `scale`.
    pub fn line_metrics(&mut self, logical_px: f32, scale: f32, role: FontRole) -> (i32, i32, i32) {
        let phys_px = (logical_px * scale.max(0.5)).round().max(1.0) as u32;
        let primary = self.role_face_idx(role);
        self.face_metrics(primary, phys_px)
    }

    /// Compute the baseline Y in physical pixels that optically centers the rendered lowercase `'x'`
    /// glyph ink box inside `[top, top + height)`.
    ///
    /// Falls back to `'e'`, `'H'`, or `line_metrics` if `'x'` has an empty bitmap.
    pub fn optical_baseline_y(
        &mut self,
        top: i32,
        height: i32,
        logical_px: f32,
        scale: f32,
        role: FontRole,
    ) -> i32 {
        let phys_px = (logical_px * scale.max(0.5)).round().max(1.0) as u32;
        for ch in ['x', 'e', 'H'] {
            let (face_idx, gid) = self.resolve_glyph(role, ch);
            if gid != 0 {
                let rg = self.rasterize_cached(face_idx, gid, phys_px);
                if rg.height > 0 {
                    return top + (height - rg.height as i32) / 2 + rg.top;
                }
            }
        }
        let primary = self.role_face_idx(role);
        let (asc, _, lh) = self.face_metrics(primary, phys_px);
        top + (height - lh) / 2 + asc
    }

    /// Return the rendered cap height in physical pixels for `logical_px` at `scale`.
    pub fn cap_height_phys(&mut self, logical_px: f32, scale: f32, role: FontRole) -> i32 {
        let phys_px = (logical_px * scale.max(0.5)).round().max(1.0) as u32;
        for ch in ['H', 'T'] {
            let (face_idx, gid) = self.resolve_glyph(role, ch);
            if gid != 0 {
                let rg = self.rasterize_cached(face_idx, gid, phys_px);
                if rg.height > 0 {
                    return rg.height as i32;
                }
            }
        }
        let primary = self.role_face_idx(role);
        let (asc, _, _) = self.face_metrics(primary, phys_px);
        ((asc as f32) * 0.72).round().max(1.0) as i32
    }

    /// Return hinted physical pixel width of `text`.
    pub fn measure_width(&mut self, text: &str, logical_px: f32, scale: f32, role: FontRole) -> i32 {
        self.layout_line(text, logical_px, scale, role).width_phys
    }

    fn ensure_hb_font(&mut self, face_idx: usize, phys_px: u32) -> Option<*mut libc::c_void> {
        if self.hb.is_none() {
            self.hb = Some(HbLib::open());
        }
        let load_flags = if self.faces[face_idx].has_color {
            FT_LOAD_DEFAULT | FT_LOAD_COLOR
        } else {
            match self.mode {
                TextMode::HardPixel => FT_LOAD_DEFAULT | FT_LOAD_TARGET_MONO | FT_LOAD_MONOCHROME,
                TextMode::Smooth => FT_LOAD_DEFAULT | FT_LOAD_TARGET_LIGHT,
            }
        };
        self.ensure_face_size(face_idx, phys_px);
        let hb = self.hb.as_ref()?.as_ref()?;
        let face = &mut self.faces[face_idx];
        if face.hb_font.is_null() {
            face.hb_font = unsafe { (hb.ft_font_create)(face.ptr, std::ptr::null_mut()) };
            if face.hb_font.is_null() {
                return None;
            }
            unsafe {
                (hb.ft_font_set_load_flags)(face.hb_font, load_flags);
                (hb.ft_font_changed)(face.hb_font);
            }
            face.hb_px = phys_px;
            face.hb_load_flags = load_flags;
        } else if face.hb_px != phys_px || face.hb_load_flags != load_flags {
            unsafe {
                (hb.ft_font_set_load_flags)(face.hb_font, load_flags);
                (hb.ft_font_changed)(face.hb_font);
            }
            face.hb_px = phys_px;
            face.hb_load_flags = load_flags;
        }
        Some(face.hb_font)
    }

    fn shape_line_chars(
        &mut self,
        text: &str,
        logical_px: f32,
        scale: f32,
        role: FontRole,
    ) -> (u32, f32, i32, i32, i32, i32, Vec<ShapedChar>) {
        let scale = scale.max(0.5);
        let phys_px = (logical_px * scale).round().max(1.0) as u32;
        let primary = self.role_face_idx(role);
        let (ascent_phys, descent_phys, line_height_phys) = self.face_metrics(primary, phys_px);

        if text.chars().any(needs_complex_shaping) {
            return self.shape_line_complex(
                text,
                phys_px,
                scale,
                role,
                ascent_phys,
                descent_phys,
                line_height_phys,
            );
        }

        let mut chars = Vec::with_capacity(text.chars().count());
        let mut pen_x: i32 = 0;
        let mut max_right: i32 = 0;

        for ch in text.chars() {
            if is_zero_width_ignorable(ch) {
                chars.push(ShapedChar {
                    ch,
                    face_idx: primary,
                    glyph_id: 0,
                    x_phys: pen_x,
                    y_offset_phys: 0,
                    advance_phys: 0,
                    raster: RasterGlyph {
                        width: 0,
                        height: 0,
                        left: 0,
                        top: 0,
                        advance_phys: 0,
                        alpha: Arc::from([]),
                        bgra: None,
                    },
                });
                continue;
            }
            let (face_idx, glyph_id) = self.resolve_glyph(role, ch);
            let rg = self.rasterize_cached(face_idx, glyph_id, phys_px);
            let x_phys = pen_x;
            let adv = rg.advance_phys;
            let ink_right = x_phys + rg.left + rg.width as i32;
            let adv_right = x_phys + adv;
            max_right = max_right.max(ink_right).max(adv_right);
            pen_x += adv;
            chars.push(ShapedChar {
                ch,
                face_idx,
                glyph_id,
                x_phys,
                y_offset_phys: 0,
                advance_phys: adv,
                raster: rg,
            });
        }

        let width_phys = max_right.max(pen_x).max(0);
        (
            phys_px,
            scale,
            ascent_phys,
            descent_phys,
            line_height_phys,
            width_phys,
            chars,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn shape_line_complex(
        &mut self,
        text: &str,
        phys_px: u32,
        scale: f32,
        role: FontRole,
        ascent_phys: i32,
        descent_phys: i32,
        line_height_phys: i32,
    ) -> (u32, f32, i32, i32, i32, i32, Vec<ShapedChar>) {
        let items: Vec<(usize, char)> = text.char_indices().collect();
        let n = items.len();
        if n == 0 {
            return (phys_px, scale, ascent_phys, descent_phys, line_height_phys, 0, Vec::new());
        }

        // 1. Directional classification (+1 = RTL, -1 = LTR, 0 = neutral).
        let mut raw_dir = vec![0i8; n];
        for (i, &(_, ch)) in items.iter().enumerate() {
            raw_dir[i] = if is_rtl_char(ch) {
                1
            } else if is_combining_or_joiner(ch) {
                if i > 0 { raw_dir[i - 1] } else { 0 }
            } else if ch.is_alphanumeric()
                || (!ch.is_whitespace() && !ch.is_ascii_punctuation() && ch != '·' && ch != '—' && ch != '–' && ch != '…')
            {
                -1
            } else {
                0
            };
        }
        let mut is_rtl = vec![false; n];
        for i in 0..n {
            if raw_dir[i] == 1 {
                is_rtl[i] = true;
            } else if raw_dir[i] == 0 {
                let prev_rtl = raw_dir[..i].iter().rev().find(|&&d| d != 0).copied() == Some(1);
                let next_rtl = raw_dir[i + 1..].iter().find(|&&d| d != 0).copied() == Some(1);
                is_rtl[i] = prev_rtl && next_rtl;
            }
        }

        // 2. Per-character face resolution, keeping joiners/combining marks & intra-RTL spaces
        //    on the same face so HarfBuzz shapes full syllables and multi-word RTL phrases intact.
        let mut face_ids = vec![0usize; n];
        for (i, &(_, ch)) in items.iter().enumerate() {
            if i > 0 && matches!(ch, '\u{200C}' | '\u{200D}') {
                face_ids[i] = face_ids[i - 1];
                continue;
            }
            if i > 0 && is_rtl[i] && is_rtl[i - 1] && (ch == ' ' || ch.is_ascii_punctuation()) {
                let prev_f = face_ids[i - 1];
                let has = unsafe { (self.ft.get_char_index)(self.faces[prev_f].ptr, ch as libc::c_ulong) };
                if has != 0 {
                    face_ids[i] = prev_f;
                    continue;
                }
            }
            let (f, gid) = self.resolve_glyph(role, ch);
            if gid == 0 && i > 0 && is_combining_or_joiner(ch) {
                face_ids[i] = face_ids[i - 1];
            } else {
                face_ids[i] = f;
            }
        }

        // 3. Group into contiguous (is_rtl, face_idx) runs and shape each run.
        let mut chars = Vec::with_capacity(n);
        let mut pen_x: i32 = 0;
        let mut max_right: i32 = 0;

        let mut run_start = 0usize;
        while run_start < n {
            let run_rtl = is_rtl[run_start];
            let run_face = face_ids[run_start];
            let mut run_end = run_start + 1;
            while run_end < n && is_rtl[run_end] == run_rtl && face_ids[run_end] == run_face {
                run_end += 1;
            }
            let byte_start = items[run_start].0;
            let byte_end = if run_end < n { items[run_end].0 } else { text.len() };
            let run_str = &text[byte_start..byte_end];
            let use_hb = run_rtl || run_str.chars().any(needs_complex_shaping);

            let mut shaped_via_hb = false;
            if use_hb {
                if let Some(hb_font) = self.ensure_hb_font(run_face, phys_px) {
                    let shaped_raw: Vec<(u32, u32, i32, i32, i32)> = {
                        let hb = self.hb.as_ref().unwrap().as_ref().unwrap();
                        unsafe {
                            (hb.buffer_clear_contents)(hb.scratch_buf);
                            (hb.buffer_add_utf8)(
                                hb.scratch_buf,
                                run_str.as_ptr().cast(),
                                run_str.len() as i32,
                                0,
                                run_str.len() as i32,
                            );
                            (hb.buffer_guess_segment_properties)(hb.scratch_buf);
                            (hb.buffer_set_direction)(
                                hb.scratch_buf,
                                if run_rtl { HB_DIRECTION_RTL } else { HB_DIRECTION_LTR },
                            );
                            (hb.shape)(hb_font, hb.scratch_buf, std::ptr::null(), 0);
                            let mut info_len: u32 = 0;
                            let mut pos_len: u32 = 0;
                            let infos = (hb.buffer_get_glyph_infos)(hb.scratch_buf, &mut info_len);
                            let poss = (hb.buffer_get_glyph_positions)(hb.scratch_buf, &mut pos_len);
                            let count = info_len.min(pos_len) as usize;
                            let mut out = Vec::with_capacity(count);
                            if count > 0 && !infos.is_null() && !poss.is_null() {
                                let info_sl = std::slice::from_raw_parts(infos, count);
                                let pos_sl = std::slice::from_raw_parts(poss, count);
                                for k in 0..count {
                                    out.push((
                                        info_sl[k].codepoint,
                                        info_sl[k].cluster,
                                        pos_sl[k].x_advance,
                                        pos_sl[k].x_offset,
                                        pos_sl[k].y_offset,
                                    ));
                                }
                            }
                            out
                        }
                    };
                    shaped_via_hb = true;
                    let run_scale = self.faces[run_face].strike_scale;
                    for (glyph_id, cluster, x_adv, x_off, y_off) in shaped_raw {
                        let ch = run_str
                            .get(cluster as usize..)
                            .and_then(|s| s.chars().next())
                            .unwrap_or(' ');
                        if glyph_id == 0 && is_zero_width_ignorable(ch) {
                            continue;
                        }
                        let rg = self.rasterize_cached(run_face, glyph_id, phys_px);
                        let (adv, xo, yo) = if (run_scale - 1.0).abs() > 1e-4 {
                            (
                                ((((x_adv + 32) >> 6) as f32) * run_scale).round() as i32,
                                ((((x_off + 32) >> 6) as f32) * run_scale).round() as i32,
                                ((((y_off + 32) >> 6) as f32) * run_scale).round() as i32,
                            )
                        } else {
                            ((x_adv + 32) >> 6, (x_off + 32) >> 6, (y_off + 32) >> 6)
                        };
                        let x_phys = pen_x + xo;
                        let ink_right = x_phys + rg.left + rg.width as i32;
                        let adv_right = pen_x + adv;
                        max_right = max_right.max(ink_right).max(adv_right);
                        pen_x += adv;
                        chars.push(ShapedChar {
                            ch,
                            face_idx: run_face,
                            glyph_id,
                            x_phys,
                            y_offset_phys: yo,
                            advance_phys: adv,
                            raster: rg,
                        });
                    }
                }
            }

            if !shaped_via_hb {
                let iter_indices: Box<dyn Iterator<Item = usize>> = if run_rtl {
                    Box::new((run_start..run_end).rev())
                } else {
                    Box::new(run_start..run_end)
                };
                for idx in iter_indices {
                    let ch = items[idx].1;
                    if is_zero_width_ignorable(ch) {
                        continue;
                    }
                    let glyph_id = unsafe {
                        (self.ft.get_char_index)(self.faces[run_face].ptr, ch as libc::c_ulong)
                    };
                    let rg = self.rasterize_cached(run_face, glyph_id, phys_px);
                    let x_phys = pen_x;
                    let adv = rg.advance_phys;
                    let ink_right = x_phys + rg.left + rg.width as i32;
                    let adv_right = x_phys + adv;
                    max_right = max_right.max(ink_right).max(adv_right);
                    pen_x += adv;
                    chars.push(ShapedChar {
                        ch,
                        face_idx: run_face,
                        glyph_id,
                        x_phys,
                        y_offset_phys: 0,
                        advance_phys: adv,
                        raster: rg,
                    });
                }
            }

            run_start = run_end;
        }

        let width_phys = max_right.max(pen_x).max(0);
        (
            phys_px,
            scale,
            ascent_phys,
            descent_phys,
            line_height_phys,
            width_phys,
            chars,
        )
    }

    /// Layout a single line of text in physical device pixels (`phys_px = (logical_px * scale).round()`).
    pub fn layout_line(
        &mut self,
        text: &str,
        logical_px: f32,
        scale: f32,
        role: FontRole,
    ) -> TextLayout {
        let (phys_px, scale, ascent_phys, descent_phys, line_height_phys, width_phys, chars) =
            self.shape_line_chars(text, logical_px, scale, role);

        let glyphs = chars
            .into_iter()
            .map(|sc| LayoutGlyph {
                ch: sc.ch,
                face_idx: sc.face_idx,
                glyph_id: sc.glyph_id,
                x_phys: sc.x_phys,
                x_logical: sc.x_phys as f32 / scale,
                advance_phys: sc.advance_phys,
                left_phys: sc.raster.left,
                top_phys: sc.raster.top,
                width_phys: sc.raster.width,
                height_phys: sc.raster.height,
            })
            .collect();

        TextLayout {
            glyphs,
            phys_px,
            scale,
            ascent_phys,
            descent_phys,
            line_height_phys,
            width_phys,
            width_logical: width_phys as f32 / scale,
        }
    }

    /// Elide `text` with a right-hand ellipsis (`…`) so its hinted physical width fits `max_phys_w`.
    pub fn elide_right(
        &mut self,
        text: &str,
        max_phys_w: i32,
        logical_px: f32,
        scale: f32,
        role: FontRole,
    ) -> String {
        if max_phys_w <= 0 || text.is_empty() {
            return String::new();
        }
        let full = self.layout_line(text, logical_px, scale, role);
        if full.width_phys <= max_phys_w {
            return text.to_string();
        }
        let ell = "…";
        let ell_w = self.layout_line(ell, logical_px, scale, role).width_phys;
        if ell_w >= max_phys_w {
            return ell.to_string();
        }
        let budget = max_phys_w - ell_w;
        let cut = if text.chars().any(needs_complex_shaping) {
            let boundaries: Vec<usize> = text
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(text.len()))
                .collect();
            let mut lo = 0usize;
            let mut hi = boundaries.len().saturating_sub(1);
            while lo < hi {
                let mid = (lo + hi).div_ceil(2);
                let sub = &text[..boundaries[mid]];
                if self.measure_width(sub, logical_px, scale, role) <= budget {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            lo
        } else {
            let mut c = 0usize;
            for (i, g) in full.glyphs.iter().enumerate() {
                let right = g.x_phys + g.advance_phys.max(g.left_phys + g.width_phys as i32);
                if right <= budget {
                    c = i + 1;
                } else {
                    break;
                }
            }
            c
        };
        let mut out: String = text.chars().take(cut).collect();
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('…');
        out
    }

    /// Blend a single line of text into a BGRA/BGRX32 pixel buffer (`buf.len() >= buf_w * buf_h * 4`).
    ///
    /// `(origin_x, baseline_y)` are in physical screen pixels. `color_rgb` is `(r, g, b)`.
    /// Returns the hinted physical width drawn.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_line_bgra(
        &mut self,
        buf: &mut [u8],
        buf_w: u32,
        buf_h: u32,
        origin_x: i32,
        baseline_y: i32,
        clip_max_x: i32,
        text: &str,
        logical_px: f32,
        scale: f32,
        role: FontRole,
        color_rgb: (u8, u8, u8),
    ) -> i32 {
        let (_, _, _, _, _, width_phys, chars) = self.shape_line_chars(text, logical_px, scale, role);
        let (cr, cg, cb) = color_rgb;
        let max_x = clip_max_x.min(buf_w as i32);

        for sc in chars {
            let rg = &sc.raster;
            if rg.width == 0 || rg.height == 0 {
                continue;
            }
            let gx0 = origin_x + sc.x_phys + rg.left;
            let gy0 = baseline_y - sc.y_offset_phys - rg.top;

            if let Some(ref bgra) = rg.bgra {
                for row in 0..rg.height as i32 {
                    let dy = gy0 + row;
                    if dy < 0 || dy >= buf_h as i32 {
                        continue;
                    }
                    let src_row = (row as usize) * (rg.width as usize);
                    let dst_row = (dy as usize) * (buf_w as usize);
                    for col in 0..rg.width as i32 {
                        let dx = gx0 + col;
                        if dx < 0 || dx >= max_x {
                            continue;
                        }
                        let so = (src_row + col as usize) * 4;
                        let sa = bgra[so + 3];
                        if sa == 0 {
                            continue;
                        }
                        let sb = bgra[so];
                        let sg = bgra[so + 1];
                        let sr = bgra[so + 2];
                        let off = (dst_row + dx as usize) * 4;
                        if sa == 255 {
                            buf[off] = sb;
                            buf[off + 1] = sg;
                            buf[off + 2] = sr;
                            buf[off + 3] = 255;
                        } else {
                            let inv = 255u32 - sa as u32;
                            buf[off] = (sb as u32 + (buf[off] as u32 * inv + 127) / 255).min(255) as u8;
                            buf[off + 1] =
                                (sg as u32 + (buf[off + 1] as u32 * inv + 127) / 255).min(255) as u8;
                            buf[off + 2] =
                                (sr as u32 + (buf[off + 2] as u32 * inv + 127) / 255).min(255) as u8;
                            buf[off + 3] = 255;
                        }
                    }
                }
                continue;
            }

            for row in 0..rg.height as i32 {
                let dy = gy0 + row;
                if dy < 0 || dy >= buf_h as i32 {
                    continue;
                }
                let src_row = (row as usize) * (rg.width as usize);
                let dst_row = (dy as usize) * (buf_w as usize);
                for col in 0..rg.width as i32 {
                    let dx = gx0 + col;
                    if dx < 0 || dx >= max_x {
                        continue;
                    }
                    let a = rg.alpha[src_row + col as usize];
                    if a == 0 {
                        continue;
                    }
                    let off = (dst_row + dx as usize) * 4;
                    if a == 255 {
                        buf[off] = cb;
                        buf[off + 1] = cg;
                        buf[off + 2] = cr;
                        buf[off + 3] = 255;
                    } else {
                        let inv = 255u32 - a as u32;
                        let au = a as u32;
                        buf[off] = ((cb as u32 * au + buf[off] as u32 * inv + 127) / 255) as u8;
                        buf[off + 1] =
                            ((cg as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
                        buf[off + 2] =
                            ((cr as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
                        buf[off + 3] = 255;
                    }
                }
            }
        }
        width_phys
    }
}

impl Drop for TextEngine {
    fn drop(&mut self) {
        if let Some(Some(ref hb)) = self.hb {
            for f in &mut self.faces {
                if !f.hb_font.is_null() {
                    unsafe {
                        (hb.font_destroy)(f.hb_font);
                    }
                    f.hb_font = std::ptr::null_mut();
                }
            }
        }
        for f in &self.faces {
            unsafe {
                let _ = (self.ft.done_face)(f.ptr);
            }
        }
    }
}

/// Return `(caret_y, caret_h)` in physical pixels, sized to `~1.25 * cap_h` and optically
/// centered on the `[baseline_y - cap_h, baseline_y)` cap-height band.
#[must_use]
pub fn caret_rect(baseline_y: i32, cap_h: i32) -> (i32, i32) {
    let cap = cap_h.max(1);
    let caret_h = ((cap as f32) * 1.25).round().max(cap as f32) as i32;
    let top_ext = (caret_h - cap) / 2;
    (baseline_y - cap - top_ext, caret_h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_hard_pixel_mode_zero_grey_pixels() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::HardPixel);
        let sample = "Hello World 0123456789 Oeg";
        let layout = eng.layout_line(sample, 12.0, 2.0, FontRole::UiRegular);
        assert!(layout.width_phys > 50);

        let mut total_ink = 0usize;
        for g in &layout.glyphs {
            let rg = eng.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
            for &a in rg.alpha.iter() {
                assert!(
                    a == 0 || a == 255,
                    "HardPixel mode must emit strictly 0 or 255 alpha, got {a} on '{}'",
                    g.ch
                );
                if a == 255 {
                    total_ink += 1;
                }
            }
        }
        assert!(total_ink > 100, "expected visible ink pixels");
    }

    #[test]
    fn test_smooth_mode_has_antialiased_levels() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::Smooth);
        let layout = eng.layout_line("Hello OegQ8", 12.0, 2.0, FontRole::UiRegular);
        let mut levels = HashSet::new();
        for g in &layout.glyphs {
            let rg = eng.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
            for &a in rg.alpha.iter() {
                levels.insert(a);
            }
        }
        assert!(
            levels.len() > 10,
            "Smooth mode should produce >10 distinct alpha levels, got {}",
            levels.len()
        );
    }

    #[test]
    fn test_ukrainian_cyrillic_renders_without_tofu() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::HardPixel);
        let text = "Привіт є і ї ґ Є І Ї Ґ";
        let layout = eng.layout_line(text, 12.0, 2.0, FontRole::UiRegular);
        let mut ink = 0usize;
        for g in &layout.glyphs {
            if !g.ch.is_whitespace() {
                assert_ne!(g.glyph_id, 0, "Cyrillic char '{}' fell back to tofu", g.ch);
                let rg = eng.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
                ink += rg.alpha.iter().filter(|&&a| a > 0).count();
            }
        }
        assert!(ink > 100, "Ukrainian Cyrillic string must draw visible ink");
    }

    #[test]
    fn test_cjk_fallback_lazy_and_renders_without_tofu() {
        assert!(is_cjk_char('日') && is_cjk_char('本') && is_cjk_char('か') && is_cjk_char('한'));
        assert!(!is_cjk_char('A') && !is_cjk_char('ґ') && !is_cjk_char('Ї') && !is_cjk_char(' '));

        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::HardPixel);
        // ASCII + Ukrainian Cyrillic never touch the CJK face.
        let _ = eng.layout_line("Hello Привіт ґ", 12.0, 2.0, FontRole::UiRegular);
        assert!(eng.cjk_face.is_none(), "CJK fallback must stay lazy for Latin/Cyrillic");

        let Some(path) = resolve_cjk_font_path() else {
            eprintln!("no CJK font installed; skipping glyph check");
            return;
        };
        assert!(path.exists(), "resolved CJK font must exist: {}", path.display());
        let layout = eng.layout_line("日本", 12.0, 2.0, FontRole::UiRegular);
        assert!(eng.cjk_fallback_loaded());
        for g in &layout.glyphs {
            assert_ne!(g.glyph_id, 0, "CJK char '{}' fell back to tofu", g.ch);
            let rg = eng.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
            assert!(rg.alpha.iter().any(|&a| a > 0), "CJK char '{}' must draw ink", g.ch);
        }
    }

    #[test]
    fn test_find_font_file_in_prefers_name_order() {
        let dir = std::env::temp_dir().join(format!("nfua-cjk-scan-{}", std::process::id()));
        let sub = dir.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("DroidSansFallbackFull.ttf"), b"x").unwrap();
        std::fs::write(sub.join("NotoSansCJK-Regular.ttc"), b"x").unwrap();
        let got = find_font_file_in(std::slice::from_ref(&dir), &CJK_FALLBACK_FILES).unwrap();
        assert_eq!(got.file_name().unwrap(), "NotoSansCJK-Regular.ttc");
        assert!(find_font_file_in(&[dir.join("missing")], &CJK_FALLBACK_FILES).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_hidpi_physical_pixel_layout_and_hinted_width() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::HardPixel);
        let layout = eng.layout_line(
            "AVATAR iii mmm 1234567890 Firefox Terminal",
            12.0,
            2.0,
            FontRole::UiRegular,
        );
        let mut has_half_logical = false;
        for g in &layout.glyphs {
            // Every logical x at scale=2.0 must be an exact multiple of 0.5
            let doubled = g.x_logical * 2.0;
            assert!(
                (doubled - doubled.round()).abs() < 1e-4,
                "logical x {} is not a multiple of 0.5",
                g.x_logical
            );
            if (g.x_logical.fract().abs() - 0.5).abs() < 1e-4 {
                has_half_logical = true;
            }
            // Hinted line width must cover every glyph's right ink edge
            let right_ink = g.x_phys + g.left_phys + g.width_phys as i32;
            assert!(
                layout.width_phys >= right_ink,
                "hinted width {} < glyph '{}' right edge {}",
                layout.width_phys,
                g.ch,
                right_ink
            );
        }
        assert!(
            has_half_logical,
            "expected at least one glyph to land on a .5 logical coordinate at 2x HiDPI"
        );
    }

    #[test]
    fn test_ui_font_prefers_arial_or_liberation_never_unhinted_noto() {
        let (ui_reg, _ui_bold, mono, _fb) = resolve_font_paths(None);
        let ui_p = ui_reg.expect("ui regular font must resolve");
        let ui_name = ui_p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        assert!(
            ui_name.contains("arial") || ui_name.contains("liberation") || ui_name.contains("arimo"),
            "expected hand-hinted Arial / Liberation Sans / Arimo, got {}",
            ui_p.display()
        );
        if let Some(mp) = mono {
            let mname = mp.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
            assert!(
                !mname.contains("dejavusansmono"),
                "mono role must not default to dotted-zero DejaVuSansMono, got {}",
                mp.display()
            );
        }
    }

    #[test]
    fn test_mode_switch_preserves_cache_and_arc_alpha_is_shared() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::HardPixel);
        let l1 = eng.layout_line("ABC", 12.0, 2.0, FontRole::UiRegular);
        let n_hard = eng.cache_len();
        assert!(n_hard >= 3);

        // Switching mode does NOT flush cached HardPixel bitmaps; Smooth adds its own keys.
        eng.set_mode(TextMode::Smooth);
        assert_eq!(eng.cache_len(), n_hard);
        let l2 = eng.layout_line("ABC", 12.0, 2.0, FontRole::UiRegular);
        assert!(eng.cache_len() >= n_hard * 2);

        // Arc<[u8]> shares the underlying allocation on repeated lookups.
        let g_a = eng.rasterize_cached(l2.glyphs[0].face_idx, l2.glyphs[0].glyph_id, l2.phys_px);
        let g_b = eng.rasterize_cached(l2.glyphs[0].face_idx, l2.glyphs[0].glyph_id, l2.phys_px);
        assert!(Arc::ptr_eq(&g_a.alpha, &g_b.alpha));

        eng.set_mode(TextMode::HardPixel);
        let g_hard = eng.rasterize_cached(l1.glyphs[0].face_idx, l1.glyphs[0].glyph_id, l1.phys_px);
        assert!(g_hard.alpha.iter().all(|&a| a == 0 || a == 255));
        assert_eq!(GLYPH_CACHE_CAP, 2048);
    }

    #[test]
    fn test_world_scripts_dynamic_fallback_zero_tofu_and_lazy_overhead() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::HardPixel);

        // Latin + Ukrainian Cyrillic must NEVER trigger lazy dynamic Fontconfig or HarfBuzz.
        let _ = eng.layout_line("Hello Привіт є і ї ґ 1234", 12.0, 2.0, FontRole::UiRegular);
        assert!(eng.fc_cache.is_none(), "dynamic fontconfig must stay lazy for Latin/Cyrillic");
        assert!(eng.hb.is_none(), "HarfBuzz must stay lazy for Latin/Cyrillic");

        let scripts = [
            ("Tamil", "தமிழ் · அமைப்புகள் · மொழி · பயன்படுத்து"),
            ("Punjabi", "ਪੰਜਾਬੀ · Punjabi"),
            ("Gujarati", "ગુજરાતી · Gujarati"),
            ("Marathi", "मराठी · Marathi"),
            ("Telugu", "తెలుగు · Telugu"),
            ("Kannada", "ಕನ್ನಡ · Kannada"),
            ("Malayalam", "മലയാളം · Malayalam"),
            ("Odia", "ଓଡ଼ିଆ · Odia"),
            ("Bengali", "বাংলা · Bengali"),
            ("Thai", "ไทย · Thai"),
            ("Georgian", "ქართული · Georgian"),
            ("Armenian", "Հայերեն · Armenian"),
            ("Hebrew", "עברית · Hebrew"),
            ("Persian", "فارسی · Persian"),
            ("Arabic", "العربية · Arabic"),
        ];

        for (label, sample) in scripts {
            for role in [FontRole::UiRegular, FontRole::UiBold] {
                let layout = eng.layout_line(sample, 13.0, 2.0, role);
                assert!(
                    layout.width_phys > 20,
                    "{label} ({role:?}) rendered zero width"
                );
                let mut ink = 0usize;
                for g in &layout.glyphs {
                    if !g.ch.is_whitespace() {
                        assert_ne!(
                            g.glyph_id, 0,
                            "{label} ({role:?}) char '{}' (U+{:04X}) fell back to tofu",
                            g.ch, g.ch as u32
                        );
                    }
                    let rg = eng.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
                    ink += rg.alpha.iter().filter(|&&a| a > 0).count();
                }
                assert!(ink > 30, "{label} ({role:?}) drew insufficient ink ({ink})");
            }
        }

        // Verify Persian RTL visual ordering: in "فارسی · Persian", HarfBuzz emits visual
        // glyphs left-to-right starting with the last logical letter ('ی') before 'ف',
        // followed by 'P' of "Persian" to the right.
        let persian = eng.layout_line("فارسی · Persian", 13.0, 2.0, FontRole::UiRegular);
        let pos_yeh = persian.glyphs.iter().find(|g| g.ch == 'ی').map(|g| g.x_phys);
        let pos_feh = persian.glyphs.iter().find(|g| g.ch == 'ف').map(|g| g.x_phys);
        let pos_p = persian.glyphs.iter().find(|g| g.ch == 'P').map(|g| g.x_phys);
        if let (Some(xy), Some(xf), Some(xp)) = (pos_yeh, pos_feh, pos_p) {
            assert!(
                xy < xf && xf < xp,
                "expected visual RTL order ی({xy}) < ف({xf}) < P({xp})"
            );
        }

        // Verify cluster-safe elision on Tamil & Persian strings never panics and fits budget.
        for s in ["தமிழ் அமைப்புகள் பயன்படுத்து", "فارسی · Persian Language"] {
            let el = eng.elide_right(s, 140, 13.0, 2.0, FontRole::UiRegular);
            assert!(el.ends_with('…'), "expected ellipsis on {el:?}");
            assert!(
                eng.measure_width(&el, 13.0, 2.0, FontRole::UiRegular) <= 144,
                "elided complex string exceeded budget: {el:?}"
            );
        }

        // Verify ALL 111 catalog languages render their native name with ZERO tofu boxes!
        for lang in crate::i18n::LOCALES {
            let layout = eng.layout_line(lang.native_name, 13.0, 2.0, FontRole::UiRegular);
            assert!(layout.width_phys > 0, "empty layout for {} ({})", lang.code, lang.english_name);
            for g in &layout.glyphs {
                if !g.ch.is_whitespace() && !matches!(g.ch, '\u{200C}' | '\u{200D}') {
                    assert_ne!(
                        g.glyph_id, 0,
                        "Language {} ({}) native name {:?} had tofu on '{}' (U+{:04X})",
                        lang.code, lang.english_name, lang.native_name, g.ch, g.ch as u32
                    );
                }
            }
        }

        // Optional visual verification dump when NFUA_TEXT_PREVIEW_PPM is set.
        if let Ok(out_path) = std::env::var("NFUA_TEXT_PREVIEW_PPM") {
            let w: u32 = 1320;
            let lines = [
                (FontRole::UiRegular, "தமிழ் · Tamil — அமைப்புகள் · மொழி · பயன்படுத்து"),
                (FontRole::UiBold, "Live shell preview: தமிழ் (Tamil)"),
                (FontRole::UiRegular, "ਪੰਜਾਬੀ · Punjabi  |  ગુજરાતી · Gujarati  |  मराठी · Marathi"),
                (FontRole::UiRegular, "తెలుగు · Telugu  |  ಕನ್ನಡ · Kannada  |  മലയാളം · Malayalam"),
                (FontRole::UiRegular, "ଓଡ଼ିଆ · Odia  |  বাংলা · Bengali  |  ไทย · Thai  |  ქართული · Georgian"),
                (FontRole::UiRegular, "नेपाली · Nepali  |  සිංහල · Sinhala  |  မြန်မာ · Burmese  |  ខ្មែរ · Khmer"),
                (FontRole::UiRegular, "فارسی · Persian  |  العربية · Arabic  |  עברית · Hebrew"),
                (FontRole::UiBold, "العربية · إعدادات النظام · اللغة · لوحة المفاتيح"),
                (FontRole::UiRegular, "简体中文 · 日本語 · 한국어 · Українська (є і ї ґ)"),
            ];
            let row_h: u32 = 52;
            let h: u32 = 24 + (lines.len() as u32) * row_h;
            let mut buf = vec![0u8; (w * h * 4) as usize];
            for px in buf.as_chunks_mut::<4>().0 {
                px[0] = 0x18;
                px[1] = 0x18;
                px[2] = 0x18;
                px[3] = 0xFF;
            }
            eng.set_mode(TextMode::HardPixel);
            for (i, (role, line)) in lines.iter().enumerate() {
                let by = 48 + (i as i32) * (row_h as i32);
                eng.draw_line_bgra(&mut buf, w, h, 24, by, (w - 24) as i32, line, 13.5, 2.0, *role, (240, 240, 240));
            }
            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
            ppm.reserve((w * h * 3) as usize);
            for px in buf.as_chunks::<4>().0 {
                ppm.push(px[2]);
                ppm.push(px[1]);
                ppm.push(px[0]);
            }
            let _ = std::fs::write(&out_path, ppm);
        }
    }

    #[test]
    fn test_color_emoji_fixed_strike_no_blank_gaps_and_zero_width_vs16() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        for mode in [TextMode::HardPixel, TextMode::Smooth] {
            eng.set_mode(mode);
            let sample = "🚀 Launch 🏗️ Build 🔥 Hot 👨‍💻 Dev";
            let layout = eng.layout_line(sample, 13.0, 2.0, FontRole::UiRegular);
            assert!(layout.width_phys > 100, "emoji line must have positive width");

            // Variation selector U+FE0F must NEVER create phantom advance or tofu width.
            for g in &layout.glyphs {
                if g.ch == '\u{FE0F}' {
                    assert_eq!(g.advance_phys, 0, "U+FE0F must have zero advance");
                    assert_eq!(g.width_phys, 0, "U+FE0F must have zero ink width");
                }
            }

            // Every color emoji in the string must render visible pixels (zero blank gaps)
            // when an emoji font is installed, with reasonable scaled advance (~phys_px, not 136px!).
            let emoji_chars = ['🚀', '🏗', '🔥'];
            let mut drew_color = 0usize;
            for ec in emoji_chars {
                let g = layout
                    .glyphs
                    .iter()
                    .find(|g| g.ch == ec)
                    .unwrap_or_else(|| panic!("expected glyph entry for '{ec}'"));
                assert!(
                    g.advance_phys > 0 && g.advance_phys <= (layout.phys_px as i32) * 2,
                    "emoji '{ec}' advance {} out of scaled range for phys_px={}",
                    g.advance_phys,
                    layout.phys_px
                );
                let rg = eng.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
                let ink = rg.alpha.iter().filter(|&&a| a > 0).count();
                assert!(
                    ink > 20,
                    "emoji '{ec}' ({mode:?}) rendered blank gap (ink={ink}, w={}, h={})",
                    rg.width,
                    rg.height
                );
                if rg.bgra.is_some() {
                    drew_color += 1;
                }
            }
            assert!(
                drew_color > 0,
                "expected at least one FT_PIXEL_MODE_BGRA color emoji glyph on system with NotoColorEmoji"
            );

            // Render to a BGRA buffer and verify non-background colored pixels are written!
            let bw = (layout.width_phys + 40).max(200) as u32;
            let bh = 64u32;
            let mut buf = vec![0x20u8; (bw * bh * 4) as usize];
            for px in buf.as_chunks_mut::<4>().0 {
                px[3] = 0xFF;
            }
            eng.draw_line_bgra(
                &mut buf,
                bw,
                bh,
                10,
                42,
                bw as i32,
                "🚀🔥",
                13.0,
                2.0,
                FontRole::UiRegular,
                (0x20, 0x20, 0x20), // same as background so monochrome fallback would be invisible
            );
            let colorful = buf
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] != px[1] || px[1] != px[2])
                .count();
            assert!(
                colorful > 30,
                "draw_line_bgra ({mode:?}) must blend color emoji pixels (got {colorful} chromatic px)"
            );

            // Simple-path (no ZWJ) VS-16 check: U+FE0F has 0 advance and zero ink width.
            let simple = eng.layout_line("🏗️ Build 🚀", 13.0, 2.0, FontRole::UiRegular);
            for g in &simple.glyphs {
                if g.ch == '\u{FE0F}' {
                    assert_eq!(g.advance_phys, 0, "simple-path U+FE0F must have zero advance");
                    assert_eq!(g.width_phys, 0, "simple-path U+FE0F must have zero ink width");
                }
            }
            let el = eng.elide_right("🏗️ Build 🚀 Launch", 120, 13.0, 2.0, FontRole::UiRegular);
            assert!(el.ends_with('…'), "emoji elision should end with ellipsis: {el:?}");
        }
    }

    #[test]
    fn test_optical_baseline_and_caret_rect_200_percent() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        for mode in [TextMode::HardPixel, TextMode::Smooth] {
            eng.set_mode(mode);
            let box_top = 30i32;
            let box_h = 82i32; // 41 lpx at 200%
            let by = eng.optical_baseline_y(box_top, box_h, 15.0, 2.0, FontRole::UiRegular);

            let bw = 120u32;
            let bh = 140u32;
            for ch_s in ["x", "e"] {
                let mut buf = vec![0u8; (bw * bh * 4) as usize];
                eng.draw_line_bgra(
                    &mut buf,
                    bw,
                    bh,
                    16,
                    by,
                    bw as i32,
                    ch_s,
                    15.0,
                    2.0,
                    FontRole::UiRegular,
                    (255, 255, 255),
                );
                let mut min_y = i32::MAX;
                let mut max_y = i32::MIN;
                for y in 0..bh as i32 {
                    for x in 0..bw as i32 {
                        let off = ((y as u32 * bw + x as u32) * 4) as usize;
                        if buf[off] > 0 || buf[off + 1] > 0 || buf[off + 2] > 0 {
                            min_y = min_y.min(y);
                            max_y = max_y.max(y);
                        }
                    }
                }
                assert!(min_y <= max_y, "glyph '{ch_s}' must render ink");
                let top_gap = min_y - box_top;
                let bot_gap = (box_top + box_h - 1) - max_y;
                assert!(
                    (top_gap - bot_gap).abs() <= 1,
                    "mode={mode:?} '{ch_s}' top_gap={top_gap} bot_gap={bot_gap} (min_y={min_y}, max_y={max_y})"
                );
            }

            let cap_h = eng.cap_height_phys(15.0, 2.0, FontRole::UiRegular);
            let (cy, ch) = caret_rect(by, cap_h);
            assert!(ch >= cap_h && (ch as f32) <= (cap_h as f32) * 1.4, "cap_h={cap_h} ch={ch}");
            assert!(cy < by - cap_h + 1 && cy + ch > by - 1, "caret [{cy}..{}) must bracket cap", cy + ch);
        }
    }
}
