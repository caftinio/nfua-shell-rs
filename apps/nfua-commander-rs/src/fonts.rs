//! Dynamic system font enumeration (`fc-list`), Fontconfig file resolution
//! (`fc-match`), and dual-mode FreeType text engine (`dlopen libfreetype.so.6`)
//! for NFUA Commander panels and F3 Viewer.
//!
//! - Enumerates all installed system font families via `fc-list : family`
//!   (splitting comma-separated aliases, trimming, deduplicating, sorting
//!   alphabetically, with a clean fallback list when `fc-list` is unavailable).
//! - Resolves any chosen family name to its real `.ttf` / `.otf` / `.ttc` file
//!   via `fc-match -f "%{file}\t%{index}\n" "<family>:style=Regular"` and
//!   `"<family>:style=Bold"`.
//! - Supports live switching of both panel fonts (Regular + Bold) and F3 Viewer
//!   font without restarting Commander, preserving Ukrainian Cyrillic and symbol
//!   fallback glyphs as well as HardPixel / Smooth rendering modes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::process::Command;

use nfua_common_rs::text::{self, FontRole, TextMode};

// Verified FreeType x86_64 Linux ABI offsets & constants (matching nfua-common-rs)
const FT_FACE_GLYPH_OFFSET: usize = 152;
const FT_FACE_SIZE_OFFSET: usize = 160;
const FT_SIZE_METRICS_OFFSET: usize = 24;
const FT_METRICS_ASCENDER_OFFSET: usize = 24;
const FT_METRICS_DESCENDER_OFFSET: usize = 32;
const FT_METRICS_HEIGHT_OFFSET: usize = 40;
const FT_SLOT_ADVANCE_OFFSET: usize = 128;
const FT_SLOT_BITMAP_OFFSET: usize = 152;
const FT_SLOT_BITMAP_LEFT_OFFSET: usize = 192;
const FT_SLOT_BITMAP_TOP_OFFSET: usize = 196;

const FT_LOAD_DEFAULT: i32 = 0;
const FT_LOAD_MONOCHROME: i32 = 1 << 12;
const FT_LOAD_TARGET_LIGHT: i32 = 1 << 16;
const FT_LOAD_TARGET_MONO: i32 = 2 << 16;
const FT_RENDER_MODE_NORMAL: u32 = 0;
const FT_RENDER_MODE_MONO: u32 = 2;
const FT_PIXEL_MODE_MONO: u8 = 1;
const FT_PIXEL_MODE_GRAY: u8 = 2;

const GLYPH_CACHE_CAP: usize = 512;

/// Display sentinel meaning "use the shell / desktop default font".
pub const SYSTEM_DEFAULT_FONT: &str = "System default";

/// Clean fallback list used when `fc-list` is absent or returns no families.
pub const FALLBACK_FONT_FAMILIES: &[&str] = &[
    "Arial",
    "DejaVu Sans",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Liberation Sans",
    "Noto Mono",
    "Noto Sans",
];

/// Returns `true` when `name` refers to the system default font rather than an explicit family.
pub fn is_system_default_font(name: &str) -> bool {
    let t = name.trim();
    t.is_empty()
        || t.eq_ignore_ascii_case("default")
        || t.eq_ignore_ascii_case("system")
        || t.eq_ignore_ascii_case(SYSTEM_DEFAULT_FONT)
}

/// Strip Fontconfig pattern metacharacters from a user-supplied font family name.
pub fn sanitize_fc_family(family: &str) -> String {
    family
        .replace([':', ',', '\\', '\n', '\r'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse raw stdout of `fc-list : family` by splitting comma-separated aliases,
/// trimming, deduplicating case-insensitively, and sorting alphabetically.
pub fn parse_fc_list_families(raw: &str) -> Vec<String> {
    let mut seen = HashSet::<String>::new();
    let mut out = Vec::<String>::new();

    for line in raw.lines() {
        for part in line.split(',') {
            let name = part.trim();
            if name.is_empty() {
                continue;
            }
            let key = name.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(name.to_string());
            }
        }
    }

    out.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
    out
}

/// Return `parsed` if non-empty, or the sorted clean fallback family list.
pub fn families_or_fallback(parsed: Vec<String>) -> Vec<String> {
    if !parsed.is_empty() {
        return parsed;
    }
    let mut fb: Vec<String> = FALLBACK_FONT_FAMILIES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    fb.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
    fb
}

/// Enumerate all installed system font families dynamically via `fc-list : family`,
/// falling back cleanly in minimal environments where `fc-list` is absent.
pub fn enumerate_system_fonts() -> Vec<String> {
    let parsed = match Command::new("fc-list").args([":", "family"]).output() {
        Ok(out) if out.status.success() => {
            parse_fc_list_families(&String::from_utf8_lossy(&out.stdout))
        }
        _ => Vec::new(),
    };
    families_or_fallback(parsed)
}

/// Case-insensitive multi-token substring filter for the Font Picker search box.
pub fn filter_font_families(all: &[String], query: &str) -> Vec<String> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return all.to_vec();
    }
    all.iter()
        .filter(|fam| {
            let low = fam.to_ascii_lowercase();
            tokens.iter().all(|tok| low.contains(tok))
        })
        .cloned()
        .collect()
}

/// Parse output of `fc-match -f "%{file}\t%{index}\n" ...` (or `%{file}\n`) into `(path, face_index)`.
pub fn parse_fc_match_output(raw: &str) -> Option<(PathBuf, i64)> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let (file_part, idx_part) = match line.split_once('\t') {
        Some((f, i)) => (f.trim(), Some(i.trim())),
        None => (line, None),
    };
    if file_part.is_empty() {
        return None;
    }
    let idx = idx_part
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    Some((PathBuf::from(file_part), idx))
}

fn run_fc_match(pattern: &str) -> Option<(PathBuf, i64)> {
    let out = Command::new("fc-match")
        .args(["-f", "%{file}\t%{index}\n", pattern])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let (path, idx) = parse_fc_match_output(&String::from_utf8_lossy(&out.stdout))?;
    path.is_file().then_some((path, idx))
}

/// Resolve a font family name to its `.ttf` / `.otf` / `.ttc` file and face index
/// using `fc-match -f "%{file}\t%{index}\n" "<family>:style=Regular|Bold"`.
/// Falls back to `nfua_common_rs::text::resolve_font_paths` when `fc-match` is unavailable.
pub fn resolve_font_file(family: &str, bold: bool) -> Option<(PathBuf, i64)> {
    if is_system_default_font(family) {
        return None;
    }
    let clean = sanitize_fc_family(family);
    if clean.is_empty() {
        return None;
    }

    let style_pat = if bold {
        format!("{clean}:style=Bold")
    } else {
        format!("{clean}:style=Regular")
    };
    if let Some(hit) = run_fc_match(&style_pat) {
        if bold {
            // Some variable/non-standard families respond better to weight=bold than style=Bold.
            if let Some(reg_hit) = run_fc_match(&format!("{clean}:style=Regular")) {
                if hit == reg_hit {
                    if let Some(weight_hit) = run_fc_match(&format!("{clean}:weight=bold")) {
                        return Some(weight_hit);
                    }
                }
            }
        }
        return Some(hit);
    }

    // Minimal-environment fallback via libfontconfig dlopen in nfua-common-rs
    let (ui_reg, ui_bold, _mono, _fb) = text::resolve_font_paths(Some(&clean));
    let chosen = if bold { ui_bold.or(ui_reg) } else { ui_reg };
    chosen.filter(|p| p.is_file()).map(|p| (p, 0))
}

// ---------------------------------------------------------------------------
// FreeType dual-mode text engine supporting live custom panel + viewer fonts
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone)]
struct FtBitmapRaw {
    rows: u32,
    width: u32,
    pitch: i32,
    buffer: *const u8,
    _num_grays: u16,
    pixel_mode: u8,
    _palette_mode: u8,
    _palette: *mut libc::c_void,
}

#[derive(Debug, Clone)]
struct RasterGlyph {
    width: u32,
    height: u32,
    left: i32,
    top: i32,
    advance_phys: i32,
    alpha: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    face_idx: usize,
    glyph_id: u32,
    phys_px: u32,
    mode: TextMode,
}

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
                done_face: sym!(
                    c"FT_Done_Face",
                    unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
                ),
                done_ft: sym!(
                    c"FT_Done_FreeType",
                    unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
                ),
                set_pixel_sizes: sym!(
                    c"FT_Set_Pixel_Sizes",
                    unsafe extern "C" fn(*mut libc::c_void, u32, u32) -> libc::c_int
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
    face_index: i64,
    last_phys_px: u32,
}

struct LayoutGlyph {
    face_idx: usize,
    glyph_id: u32,
    x_phys: i32,
    advance_phys: i32,
    left_phys: i32,
    width_phys: u32,
}

struct LineLayout {
    glyphs: Vec<LayoutGlyph>,
    phys_px: u32,
    width_phys: i32,
}

/// Dual-mode FreeType text engine with hot-swappable custom system fonts
/// for both the dual file panels (`UiRegular` / `UiBold`) and F3 Viewer (`Mono`).
pub struct CommanderFontEngine {
    ft: FtLib,
    faces: Vec<LoadedFace>,
    default_ui_regular_idx: usize,
    default_ui_bold_idx: usize,
    default_mono_idx: usize,
    ui_regular_idx: usize,
    ui_bold_idx: usize,
    mono_idx: usize,
    fallback_indices: Vec<usize>,
    fc_cache: HashMap<(String, bool), Option<(PathBuf, i64)>>,
    mode: TextMode,
    cache: HashMap<CacheKey, RasterGlyph>,
    lru: VecDeque<CacheKey>,
}

impl CommanderFontEngine {
    /// Initialize with system defaults plus optional custom panel & viewer font families.
    pub fn new(
        panel_family: Option<&str>,
        viewer_family: Option<&str>,
        mode: TextMode,
    ) -> Option<Self> {
        let ft = FtLib::open()?;
        let (ui_reg, ui_bold, mono, fallbacks) = text::resolve_font_paths(None);

        let mut eng = Self {
            ft,
            faces: Vec::new(),
            default_ui_regular_idx: 0,
            default_ui_bold_idx: 0,
            default_mono_idx: 0,
            ui_regular_idx: 0,
            ui_bold_idx: 0,
            mono_idx: 0,
            fallback_indices: Vec::new(),
            fc_cache: HashMap::new(),
            mode,
            cache: HashMap::with_capacity(GLYPH_CACHE_CAP),
            lru: VecDeque::with_capacity(GLYPH_CACHE_CAP),
        };

        let def_reg = ui_reg.and_then(|p| eng.ensure_face(&p, 0))?;
        let def_bold = ui_bold
            .and_then(|p| eng.ensure_face(&p, 0))
            .unwrap_or(def_reg);
        let def_mono = mono
            .and_then(|p| eng.ensure_face(&p, 0))
            .unwrap_or(def_reg);

        eng.default_ui_regular_idx = def_reg;
        eng.default_ui_bold_idx = def_bold;
        eng.default_mono_idx = def_mono;
        eng.ui_regular_idx = def_reg;
        eng.ui_bold_idx = def_bold;
        eng.mono_idx = def_mono;

        for fb in fallbacks {
            if let Some(idx) = eng.ensure_face(&fb, 0) {
                if !eng.fallback_indices.contains(&idx) {
                    eng.fallback_indices.push(idx);
                }
            }
        }

        eng.set_panel_font(panel_family);
        eng.set_viewer_font(viewer_family);
        Some(eng)
    }

    fn ensure_face(&mut self, path: &Path, face_index: i64) -> Option<usize> {
        if let Some(pos) = self
            .faces
            .iter()
            .position(|f| f.path == path && f.face_index == face_index)
        {
            return Some(pos);
        }
        let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
        let mut ptr: *mut libc::c_void = std::ptr::null_mut();
        let rc = unsafe {
            (self.ft.new_face)(
                self.ft.library,
                c_path.as_ptr(),
                face_index as libc::c_long,
                &mut ptr,
            )
        };
        if rc != 0 || ptr.is_null() {
            return None;
        }
        let idx = self.faces.len();
        self.faces.push(LoadedFace {
            ptr,
            path: path.to_path_buf(),
            face_index,
            last_phys_px: 0,
        });
        Some(idx)
    }

    fn resolve_cached(&mut self, family: &str, bold: bool) -> Option<(PathBuf, i64)> {
        let key = (family.trim().to_ascii_lowercase(), bold);
        if let Some(cached) = self.fc_cache.get(&key) {
            return cached.clone();
        }
        let resolved = resolve_font_file(family, bold);
        self.fc_cache.insert(key, resolved.clone());
        resolved
    }

    /// Switch the panel font (`UiRegular` + `UiBold`) live. Passing `None` or
    /// `"System default"` restores the system default UI font immediately.
    pub fn set_panel_font(&mut self, family: Option<&str>) {
        let fam = family.map(str::trim).filter(|s| !is_system_default_font(s));
        let (new_reg, new_bold) = match fam {
            None => (self.default_ui_regular_idx, self.default_ui_bold_idx),
            Some(f) => {
                let reg_idx = self
                    .resolve_cached(f, false)
                    .and_then(|(p, idx)| self.ensure_face(&p, idx))
                    .unwrap_or(self.default_ui_regular_idx);
                let bold_idx = self
                    .resolve_cached(f, true)
                    .and_then(|(p, idx)| self.ensure_face(&p, idx))
                    .unwrap_or(reg_idx);
                (reg_idx, bold_idx)
            }
        };
        self.ui_regular_idx = new_reg;
        self.ui_bold_idx = new_bold;
    }

    /// Switch the F3 Viewer font (`Mono`) live. Passing `None` or
    /// `"System default"` restores the system default monospace font immediately.
    pub fn set_viewer_font(&mut self, family: Option<&str>) {
        let fam = family.map(str::trim).filter(|s| !is_system_default_font(s));
        let new_mono = match fam {
            None => self.default_mono_idx,
            Some(f) => self
                .resolve_cached(f, false)
                .and_then(|(p, idx)| self.ensure_face(&p, idx))
                .unwrap_or(self.default_mono_idx),
        };
        self.mono_idx = new_mono;
    }

    /// Active font file path for the panel face (`bold` selects Bold vs Regular).
    pub fn panel_path_for(&self, bold: bool) -> Option<&Path> {
        let idx = if bold {
            self.ui_bold_idx
        } else {
            self.ui_regular_idx
        };
        self.faces.get(idx).map(|f| f.path.as_path())
    }

    /// Active font file path for the F3 Viewer face.
    pub fn viewer_path(&self) -> Option<&Path> {
        self.faces.get(self.mono_idx).map(|f| f.path.as_path())
    }

    pub fn set_mode(&mut self, mode: TextMode) {
        if self.mode != mode {
            self.mode = mode;
            self.cache.clear();
            self.lru.clear();
        }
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
            unsafe {
                let _ = (self.ft.set_pixel_sizes)(self.faces[face_idx].ptr, 0, px);
            }
            self.faces[face_idx].last_phys_px = px;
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
            let asc_26_6 = *(metrics_ptr
                .add(FT_METRICS_ASCENDER_OFFSET)
                .cast::<libc::c_long>());
            let desc_26_6 = *(metrics_ptr
                .add(FT_METRICS_DESCENDER_OFFSET)
                .cast::<libc::c_long>());
            let h_26_6 = *(metrics_ptr
                .add(FT_METRICS_HEIGHT_OFFSET)
                .cast::<libc::c_long>());
            let asc = ((asc_26_6 + 32) >> 6) as i32;
            let desc = ((-desc_26_6 + 32) >> 6) as i32;
            let lh = ((h_26_6 + 32) >> 6).max(phys_px as libc::c_long) as i32;
            (asc, desc, lh)
        }
    }

    fn resolve_glyph(&self, role: FontRole, ch: char) -> (usize, u32) {
        let primary = self.role_face_idx(role);
        let cp = ch as libc::c_ulong;
        let gid = unsafe { (self.ft.get_char_index)(self.faces[primary].ptr, cp) };
        if gid != 0 {
            return (primary, gid);
        }
        if primary != self.ui_regular_idx {
            let gid_r =
                unsafe { (self.ft.get_char_index)(self.faces[self.ui_regular_idx].ptr, cp) };
            if gid_r != 0 {
                return (self.ui_regular_idx, gid_r);
            }
        }
        if primary != self.default_ui_regular_idx
            && self.default_ui_regular_idx != self.ui_regular_idx
        {
            let gid_d = unsafe {
                (self.ft.get_char_index)(self.faces[self.default_ui_regular_idx].ptr, cp)
            };
            if gid_d != 0 {
                return (self.default_ui_regular_idx, gid_d);
            }
        }
        for &fb in &self.fallback_indices {
            if fb == primary {
                continue;
            }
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
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }

        self.ensure_face_size(face_idx, phys_px);
        let (load_flags, render_mode) = match self.mode {
            TextMode::HardPixel => (
                FT_LOAD_DEFAULT | FT_LOAD_TARGET_MONO | FT_LOAD_MONOCHROME,
                FT_RENDER_MODE_MONO,
            ),
            TextMode::Smooth => (
                FT_LOAD_DEFAULT | FT_LOAD_TARGET_LIGHT,
                FT_RENDER_MODE_NORMAL,
            ),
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
                    alpha: Vec::new(),
                }
            } else {
                let slot_ptr = *(face_ptr
                    .cast::<u8>()
                    .add(FT_FACE_GLYPH_OFFSET)
                    .cast::<*mut u8>());
                let _ = (self.ft.render_glyph)(slot_ptr.cast(), render_mode);
                let adv_x = *(slot_ptr.add(FT_SLOT_ADVANCE_OFFSET).cast::<libc::c_long>());
                let advance_phys = ((adv_x + 32) >> 6) as i32;
                let left = *(slot_ptr
                    .add(FT_SLOT_BITMAP_LEFT_OFFSET)
                    .cast::<libc::c_int>());
                let top = *(slot_ptr
                    .add(FT_SLOT_BITMAP_TOP_OFFSET)
                    .cast::<libc::c_int>());
                let bm = *(slot_ptr.add(FT_SLOT_BITMAP_OFFSET).cast::<FtBitmapRaw>());
                let w = bm.width;
                let h = bm.rows;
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
                                for col in 0..w as usize {
                                    let byte = *row_ptr.add(col >> 3);
                                    let bit = (byte >> (7 - (col & 7))) & 1;
                                    alpha[row * (w as usize) + col] = if bit != 0 { 255 } else { 0 };
                                }
                            }
                            FT_PIXEL_MODE_GRAY => {
                                let src = std::slice::from_raw_parts(row_ptr, w as usize);
                                let dst =
                                    &mut alpha[row * (w as usize)..(row + 1) * (w as usize)];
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
                    left,
                    top,
                    advance_phys,
                    alpha,
                }
            }
        };

        if self.cache.len() >= GLYPH_CACHE_CAP {
            if let Some(evict) = self.lru.pop_front() {
                self.cache.remove(&evict);
            }
        }
        self.lru.push_back(key);
        self.cache.insert(key, glyph.clone());
        glyph
    }

    fn layout_line(&mut self, text: &str, logical_px: f32, scale: f32, role: FontRole) -> LineLayout {
        let scale = scale.max(0.5);
        let phys_px = (logical_px * scale).round().max(1.0) as u32;
        let mut glyphs = Vec::with_capacity(text.chars().count());
        let mut pen_x: i32 = 0;
        let mut max_right: i32 = 0;

        for ch in text.chars() {
            let (face_idx, glyph_id) = self.resolve_glyph(role, ch);
            let rg = self.rasterize_cached(face_idx, glyph_id, phys_px);
            let x_phys = pen_x;
            let ink_right = x_phys + rg.left + rg.width as i32;
            let adv_right = x_phys + rg.advance_phys;
            max_right = max_right.max(ink_right).max(adv_right);
            glyphs.push(LayoutGlyph {
                face_idx,
                glyph_id,
                x_phys,
                advance_phys: rg.advance_phys,
                left_phys: rg.left,
                width_phys: rg.width,
            });
            pen_x += rg.advance_phys;
        }

        let width_phys = max_right.max(pen_x).max(0);
        LineLayout {
            glyphs,
            phys_px,
            width_phys,
        }
    }

    /// Return `(ascent_phys, descent_phys, line_height_phys)` for `logical_px` at `scale`.
    pub fn line_metrics(&mut self, logical_px: f32, scale: f32, role: FontRole) -> (i32, i32, i32) {
        let phys_px = (logical_px * scale.max(0.5)).round().max(1.0) as u32;
        let primary = self.role_face_idx(role);
        self.face_metrics(primary, phys_px)
    }

    /// Compute the baseline Y in physical pixels that optically centers the rendered lowercase `'x'`
    /// glyph ink box inside `[top, top + height)`.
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

    /// Return hinted physical pixel width of `text`.
    pub fn measure_width(&mut self, text: &str, logical_px: f32, scale: f32, role: FontRole) -> i32 {
        self.layout_line(text, logical_px, scale, role).width_phys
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
        let mut cut = 0usize;
        for (i, g) in full.glyphs.iter().enumerate() {
            let right = g.x_phys + g.advance_phys.max(g.left_phys + g.width_phys as i32);
            if right <= budget {
                cut = i + 1;
            } else {
                break;
            }
        }
        let mut out: String = text.chars().take(cut).collect();
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('…');
        out
    }

    /// Blend a single line of text into a BGRA/BGRX32 pixel buffer.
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
        let layout = self.layout_line(text, logical_px, scale, role);
        let (cr, cg, cb) = color_rgb;
        let max_x = clip_max_x.min(buf_w as i32);

        for g in &layout.glyphs {
            let rg = self.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
            if rg.width == 0 || rg.height == 0 {
                continue;
            }
            let gx0 = origin_x + g.x_phys + rg.left;
            let gy0 = baseline_y - rg.top;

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
        layout.width_phys
    }
}

impl Drop for CommanderFontEngine {
    fn drop(&mut self) {
        for f in &self.faces {
            unsafe {
                let _ = (self.ft.done_face)(f.ptr);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_fc_list_splits_aliases_trims_deduplicates_and_sorts() {
        let raw = "\
            Noto Sans,Noto Sans Regular\n\
            \n\
            JetBrains Mono , JetBrains Mono NL \n\
            arial\n\
            Arial,  Liberation Sans \n\
            Fira Code\n\
            jetbrains mono\n\
        ";
        let fams = parse_fc_list_families(raw);
        assert_eq!(
            fams,
            vec![
                "arial",
                "Fira Code",
                "JetBrains Mono",
                "JetBrains Mono NL",
                "Liberation Sans",
                "Noto Sans",
                "Noto Sans Regular",
            ]
        );
    }

    #[test]
    fn families_or_fallback_returns_clean_defaults_when_empty() {
        let empty = parse_fc_list_families("   \n , , \n");
        assert!(empty.is_empty());
        let fb = families_or_fallback(empty);
        assert!(fb.len() >= 5);
        assert!(fb.iter().any(|f| f == "Liberation Sans"));
        assert!(fb.iter().any(|f| f == "DejaVu Sans Mono"));
        // Must remain sorted alphabetically case-insensitively
        let mut sorted = fb.clone();
        sorted.sort_by_key(|a| a.to_ascii_lowercase());
        assert_eq!(fb, sorted);
    }

    #[test]
    fn filter_font_families_matches_case_insensitively_and_multi_token() {
        let all: Vec<String> = vec![
            "System default",
            "Arial",
            "DejaVu Sans Mono",
            "JetBrains Mono",
            "Liberation Mono",
            "Liberation Sans",
            "Noto Sans",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        assert_eq!(filter_font_families(&all, "").len(), all.len());
        assert_eq!(
            filter_font_families(&all, "mono"),
            vec!["DejaVu Sans Mono", "JetBrains Mono", "Liberation Mono"]
        );
        assert_eq!(
            filter_font_families(&all, "lib mono"),
            vec!["Liberation Mono"]
        );
        assert_eq!(filter_font_families(&all, "ARIAL"), vec!["Arial"]);
        assert!(filter_font_families(&all, "nonexistent_xyz").is_empty());
    }

    #[test]
    fn parse_fc_match_output_handles_file_and_index() {
        assert_eq!(
            parse_fc_match_output("/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf\t0\n"),
            Some((
                PathBuf::from("/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf"),
                0
            ))
        );
        assert_eq!(
            parse_fc_match_output("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc\t2\n"),
            Some((
                PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
                2
            ))
        );
        assert_eq!(
            parse_fc_match_output("/usr/share/fonts/custom.otf\n"),
            Some((PathBuf::from("/usr/share/fonts/custom.otf"), 0))
        );
        assert_eq!(parse_fc_match_output("   \n"), None);
    }

    #[test]
    fn system_default_sentinel_and_sanitization() {
        assert!(is_system_default_font(""));
        assert!(is_system_default_font("   "));
        assert!(is_system_default_font("default"));
        assert!(is_system_default_font("System default"));
        assert!(is_system_default_font("SYSTEM"));
        assert!(!is_system_default_font("JetBrains Mono"));
        assert_eq!(sanitize_fc_family("JetBrains:Mono,Bold\\Test"), "JetBrains Mono Bold Test");
    }

    #[test]
    fn engine_loads_and_switches_custom_and_fallback_fonts() {
        let fams = enumerate_system_fonts();
        assert!(!fams.is_empty(), "system font enumeration must never be empty");

        let Some(mut eng) = CommanderFontEngine::new(None, None, TextMode::HardPixel) else {
            return;
        };
        let default_reg = eng.panel_path_for(false).map(Path::to_path_buf);
        assert!(default_reg.is_some());

        // Switch to a known monospace family if installed, else first enumerated family
        let alt_fam = fams
            .iter()
            .find(|f| f.eq_ignore_ascii_case("Liberation Mono") || f.eq_ignore_ascii_case("DejaVu Sans Mono"))
            .unwrap_or(&fams[0]);
        eng.set_panel_font(Some(alt_fam));
        eng.set_viewer_font(Some(alt_fam));
        let w = eng.measure_width("2026-12-02  14:30   1,42 GB   example_file.rs", 12.0, 2.0, FontRole::UiRegular);
        assert!(w > 40, "expected positive measured width in custom font");

        // Switching to a nonexistent family must fall back cleanly without panicking
        eng.set_panel_font(Some("__Definitely_Nonexistent_Font_Family_999__"));
        let w2 = eng.measure_width("fallback check", 12.0, 2.0, FontRole::UiBold);
        assert!(w2 > 20, "fallback rendering must produce valid width");

        // Resetting to System default restores original default path
        eng.set_panel_font(Some(SYSTEM_DEFAULT_FONT));
        assert_eq!(eng.panel_path_for(false).map(Path::to_path_buf), default_reg);
    }
}
