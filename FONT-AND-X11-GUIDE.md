# NFUA Rust Lab — Font Rendering & X11 HiDPI Engineering Guide

Here is the battle-tested Rust font-rendering & X11 HiDPI cheat-sheet distilled from our 4 GPUI clients (`Rust_Youtube`, `Rust_Twitch`, `Rust_Reddit`, `Rust_HomeAssistant`), `aichat-rs`, and our X11 font-tuning notes ([font-rendering/README.md](repo://Claude/font-rendering/README.md)).

---

## 1. Best Rust Crate Stack for Lightweight X11 Shell Apps (`nfua-common-rs`)

For always-resident desktop shell daemons (OSD, Alt+Tab, Start Menu, Taskbar, Desktop), **do not use GPUI/wgpu (66–70 MB binaries, GPU context RAM per process) or egui/eframe (25 MB + OpenGL context)**. Stick to **CPU rendering over `x11rb` + MIT-SHM (`PutImage`)** so each resident daemon sits at **~3–10 MB RSS** and avoids NVIDIA X11 EGL tearing completely.

### Recommended Text Stacks (choose one)

| Stack | RAM / Binary | Dual-Mode (`hintslight` + 1-bit hard-pixel) | Verdict for `nfua-common-rs` |
|---|---|---|---|
| **Option A (Recommended for NFUA OS Linux-only): `freetype-sys` (or thin FFI) + `fontconfig-sys` + `harfbuzz` (or `rustybuzz`)** | **Lowest** (`libfreetype.so` / `libfontconfig.so` are already shared in RAM by the X11 session) | **Native 1:1 parity with GTK/Qt:** `FT_LOAD_TARGET_LIGHT` (smooth) vs `FT_LOAD_TARGET_MONO \| FT_LOAD_MONOCHROME` + `FT_RENDER_MODE_MONO` (1-bit with FreeType dropout control) | **Best match** for pixel-exact OS-wide consistency, native fontconfig `<match>` rules, and smallest footprint. |
| **Option B (Pure Rust, zero C deps): `skrifa` (`0.44+`) + `rustybuzz` + tiny scanline rasterizer (or `zeno`) + `fc-match`/minimal fontconfig** | Low (~3–6 MB binary) | **Native runtime toggle without vendoring:** `Target::Smooth { mode: SmoothMode::Light, .. }` vs `Target::Mono` + 1-bit pixel-center (`+0.5`) scanline fill | Best if you want 100% pure Rust. See [aichat-rs/src/fonts.rs](repo://Claude/aichat-rs/src/fonts.rs#L182-L343). |
| **Option C (`cosmic-text` + `swash`)** | Medium (watch `fontdb` RAM!) | **Broken out-of-the-box for hard-pixel** — requires vendoring `swash` + patching layout scaling and width math | Only worth it if you need full multi-line rich text/bidi editing (not needed for OSD/Taskbar/Alt+Tab). |
| **Avoid: `fontdue` / `ab_glyph`** | Low | No TrueType bytecode hinting, no OpenType shaping, uneven stems in hard-pixel mode | Skip. |

### Exact Gotchas & Vendored Patches We Had to Carry
If the team uses `cosmic-text` / `swash`, these were all **mandatory** patches across our 4 GPUI clients:
1. **`swash` hardcodes smooth hinting** — we had to vendor `swash` and patch [hinting_cache.rs](repo://Projects/rust-clients/Rust_Reddit/vendor/swash/src/scale/hinting_cache.rs#L27-L28) to `HintingMode::Strong` for classic TrueType grid-fitting. Using `skrifa` or FreeType directly avoids vendoring because you pass the hinting target per call.
2. **`swash` produces greyscale AA even with strong hinting** — in [cosmic_text_system.rs](repo://Projects/rust-clients/Rust_Reddit/vendor/gpui-pre-wgpu/src/cosmic_text_system.rs#L515-L563), we had to force `offset(Vector::new(0.0, 0.0))` and threshold non-emoji alpha (`*px = if *px >= 128 { 255 } else { 0 }`). Note: FreeType `FT_RENDER_MODE_MONO` or `skrifa` `Target::Mono` + pixel-center scanline winding gives cleaner small-size stems (`< 16px`) than thresholding a smooth mask.
3. **`swash` subpixel B/R swap bug** — `Format::subpixel_bgra()` has swapped B/R channels vs `Content::Color` RGBA (requires swapping `pixel.swap(0, 2)` when converting to X11 BGRA).

---

## 2. 200% HiDPI Kerning, Integer Advances, Hinted Widths & Dual-Mode Rules

### A. Always Shape & Layout in Physical Pixels (The #1 HiDPI Kerning Bug)
Never lay out text at logical `15px` and multiply positions by `scale = 2.0`. When a shaper rounds advances to integer pixels at `1x` and you scale by `2x`, every glyph snaps to **2-physical-pixel jumps**, making kerning visibly uneven.
- **Fix** (from [cosmic_text_system.rs](repo://Projects/rust-clients/Rust_Reddit/vendor/gpui-pre-wgpu/src/cosmic_text_system.rs#L778-L872)):
  ```rust
  let phys_size = logical_font_size * scale_factor; // e.g. 15.0 * 2.0 = 30.0
  // Shape + hint + advance-round at phys_size (1 physical px = 0.5 logical px at 2x)
  // Divide glyph.x, glyph.y, width, ascent, descent back by scale_factor for logical layout
  ```
- **Unit test to ship in `nfua-common-rs`**: at `scale = 2.0`, assert every logical `glyph.x` is an exact multiple of `0.5` (`(x * 2.0).fract().abs() < 1e-4`) AND at least some glyphs land on `.5` logical coordinates.

### B. Hinted Line-Width Measurement (Clipped Last Glyph / Caret Bug)
`cosmic_text::LayoutLine::w` (and naive summed unhinted advances) can be **narrower** than the rightmost hinted glyph's actual ink/advance end, clipping the last character or letting carets collide with it.
- **Fix** (from [cosmic_text_system.rs](repo://Projects/rust-clients/Rust_Reddit/vendor/gpui-pre-wgpu/src/cosmic_text_system.rs#L1173-L1183)):
  ```rust
  fn hinted_line_width(glyphs: &[LayoutGlyph], fallback_w: f32) -> f32 {
      if glyphs.is_empty() {
          fallback_w
      } else {
          glyphs.iter().map(|g| g.x + g.w).fold(0.0f32, f32::max)
      }
  }
  ```

### C. Dual-Mode Rendering Rules (Hard-Pixel vs Smooth `hintslight`)

| Property | Hard-Pixel Mode (Zero Grey Halos) | Smooth Mode (`hintslight`) |
|---|---|---|
| **Hinting target** | `FT_LOAD_TARGET_MONO` / `skrifa::outline::Target::Mono` | `FT_LOAD_TARGET_LIGHT` / `Target::Smooth { mode: SmoothMode::Light, .. }` |
| **Rasterizer** | 1-bit pixel-center (`+0.5`, nonzero winding) or `FT_RENDER_MODE_MONO` | 8-bit greyscale coverage (`rgba=none`) |
| **Subpixel positioning / binning** | **OFF** — offset `(0.0, 0.0)`, `subpixel_binning = false` | Optional (typically 4x horizontal subpixel bins or off) |
| **Glyph origin & advances** | **Integer physical pixels only** (`advance.round()`, `x.round()`, `y.round()`) | Subpixel or integer physical pixels |
| **Letter spacing** | **Whole physical pixels only** (a `0.5px` spacing makes identical stems alternate 2px/3px!) | Fractional OK |
| **Point → physical px math at 2x** | `phys_px = pt * 8 / 3` (at 96 DPI × 2). Whole points **and** whole device px only at multiples of `3 pt` (`9pt = 24px`, `12pt = 32px`). Pick sizes with uniform stem widths (e.g., `24–26px` all 2px stems, `32px` all 3px stems). | Any size works |
| **Color emoji** | **NEVER hard-pixelize or threshold** — always keep smooth RGBA/BGRA (`ColorBitmap` / `ColorOutline`) | Same |
| **Automated regression check** | Assert every rendered non-emoji text pixel has alpha `0` or `255` (**0 intermediate grey levels**). | Assert `> 10` distinct alpha levels on curved glyphs (`O`, `e`). |

---

## 3. System Fontconfig, Fallback, Cyrillic & Color Emoji (Zero Hardcoding)

1. **Resolve system fonts & rendering mode dynamically (clean naming — never hardcode proprietary font names):**
   - **Font family priority**: `nfua_common` role config / `fontconfig` (`fc-match sans-serif` / `FcFontMatch`) → GTK/Qt session config (`~/.config/gtk-3.0/settings.ini` `gtk-font-name`, `~/.config/qt6ct/qt6ct.conf` `general=`) → free metric-compatible fallback (`Liberation Sans`, `Arimo`, `Noto Sans`, `DejaVu Sans`). See [store.rs](repo://Projects/rust-clients/Rust_HomeAssistant/src/store.rs#L55-L93).
   - **Antialias & hintstyle priority on X11/Xfce**: Read **XSETTINGS** (`/Xft/Antialias`, `/Xft/HintStyle`) → **Xrdb** (`Xft.antialias`, `Xft.hintstyle`) → **fontconfig**. *(Trap: under Xfce, XSETTINGS/Xrdb override `~/.config/fontconfig/fonts.conf`; ignoring XSETTINGS causes shell apps to disagree with GTK/Qt.)*
2. **Per-glyph fallback chain (Latin + Cyrillic/Ukrainian + Symbols + Emoji):**
   - Always check `charmap.map(ch) != 0` per cluster across an ordered chain: `[primary_ui, fallback_sans (DejaVu Sans / Noto Sans for full Cyrillic `є і ї ґ` + math/UI symbols), symbols (Noto Sans Symbols 2), color_emoji (Noto Color Emoji)]`.
   - **Emoji Pitfall #1 (`no_latin` filter)**: Never reject fallback fonts because `charmap.map('m') == 0`! Color emoji and symbol fonts have no Latin glyphs — rejecting them silently breaks emoji (fixed in [cosmic_text_system.rs](repo://Projects/rust-clients/Rust_HomeAssistant/vendor/gpui-pre-wgpu/src/cosmic_text_system.rs#L341-L450)).
   - **Emoji Pitfall #2 (weight/style mismatch)**: When selecting a color emoji font during a **Bold** or **Italic** run, reset weight/style to `Regular/Normal` — `Noto Color Emoji` only ships a Regular face, so querying `Bold` fails and renders tofu boxes.
   - **Emoji Pitfall #3 (multi-codepoint clusters)**: Detect emoji presentation (`has_emoji_presentation` / ZWJ / variation selector `U+FE0F`) *before* routing a cluster to the 1-bit monochrome rasterizer so emoji falls through to the color bitmap/outline path.

---

## 4. X11, DPI, Input & Memory-Footprint Traps to Avoid from Day One

### X11 HiDPI Scale Detection (from [Rust_Twitch/src/display.rs](repo://Projects/rust-clients/Rust_Twitch/src/display.rs#L74-L157))
- **Resolution order**:
  1. Explicit override env var (e.g. `NFUA_SCALE_FACTOR`)
  2. `QT_SCREEN_SCALE_FACTORS` *(parse `"2"` AND `"HDMI-0=2;DP-0=1"`)* → `QT_SCALE_FACTOR`
  3. `GDK_SCALE` × `GDK_DPI_SCALE`
  4. XSETTINGS: `/Gdk/WindowScalingFactor` × (`/Xft/DPI` ÷ `96.0`)
- **XSETTINGS `/Xft/DPI` gotcha**: XSETTINGS stores `/Xft/DPI` in **1024ths of a DPI** (e.g., `98304` = `96 DPI`). Normalize: `if v > 1000.0 { v / 1024.0 } else { v }`.
- **Never trust RandR EDID physical mm (`width_px / width_mm`)**: 4K monitors/TVs report bogus EDID DPI and break explicit `1.0` (100%) setups. Always propagate an explicit `1.0` when 100% is detected.

### X11 Compositor-Off Rendering & Lifecycle Traps
- **Assume compositor is OFF** (Xfce runs with xfwm4 compositor disabled):
  - Set `background_pixmap = None` and `bit_gravity = NorthWestGravity` on X11 windows to eliminate black flashes on resize/scroll.
  - Match the parent/root visual & depth (24-bit TrueColor); don't assume 32-bit ARGB visuals blend transparently without a compositor (use X11 `SHAPE` for non-rectangular popups/OSD when compositor is off, or opaque surfaces).
- **DestroyNotify zombie trap**: Watch both `WM_DELETE_WINDOW` and `DestroyNotify`, and pair shutdown with a bounded exit watchdog so no daemon hangs after WM teardown.
- **If any app ever uses GPU/EGL on NVIDIA X11**: See the 5 mandatory EGL fixes in [vendor/wgpu-hal/PATCHES.md](repo://Projects/rust-clients/Rust_Reddit/vendor/wgpu-hal/PATCHES.md) (`EGL_NATIVE_VISUAL_ID` matching, `EGL_KHR_no_config_context`, `EGL_BACK_BUFFER`, `eglSwapInterval(1)`, NVIDIA config tier).
- **Atlas / icon scaling trap**: When downscaling icons or packing into an atlas, add a 1–2 px transparent guard band and downscale with premultiplied Lanczos3 to exact `2x` native physical pixels so edges don't bleed or fringe.

### Input & Keyboard Layout Traps
- **Non-Latin layout hotkeys (US + Ukrainian)**: X11 keysyms change when Ukrainian is active (`f` → `а`, `q` → `й`, `m` → `ь`, `c` → `с`). For shortcuts (Alt+Tab, Start Menu navigation, `Ctrl+C`/`V`/`A`, OSD hotkeys), match **physical X11 keycode** (or XKB group-0 keysym), NOT the translated character — reserve XKB-translated UTF-8 strictly for text entry.
- **Focus & grabs**: OSD windows must be override-redirect / non-focus-stealing; Alt+Tab and Start Menu must unconditionally release keyboard/pointer grabs on `Escape`, `FocusOut`, or `Drop`.

### Memory-Footprint Traps (Critical for Resident Shell Daemons)
- **NEVER call `fontdb::Database::load_system_fonts()` in resident shell daemons!** Scanning and indexing `/usr/share/fonts` adds **15–30+ MB RSS** and slow cold-start latency to *every* process. Instead, query fontconfig for only the **3–5 needed font file paths** (UI regular, UI bold, mono, Cyrillic/symbol fallback, color emoji) and `mmap` only those files.
- **Drop/shrink SHM backbuffers when hidden**: Popups that live resident in the background (OSD, Alt+Tab, Start Menu) should release or shrink their pixel/SHM buffers when unmapped so idle RSS stays tiny.
- **Cap the glyph cache**: Use a small fixed LRU (e.g. 512–1024 glyphs) keyed by `(font_id, glyph_id, phys_size_bits, mode)` and flush it on live DPI or font-mode change.
- **Headless pixel testing trap**: Always start test `Xvfb` on display `:100+` with **`-noreset`** (otherwise `Xvfb` wipes `xrdb` resources when the last client exits) and explicitly seed `Xft.*` / `XSETTINGS` in tests so test pixels match `:0` exactly.
