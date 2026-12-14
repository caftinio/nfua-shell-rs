//! A 32-bit top-down DIB section with hard-pixel Arial text: the window's back buffer and the
//! proof card's canvas.

use std::ffi::c_void;
use std::ptr::null_mut;

use nfua_probe_core::card::{Canvas, Rgb};

use crate::ffi::*;
use crate::pixels::bgrx;

pub struct Surface {
    pub dc: HDC,
    bmp: HBITMAP,
    old_bmp: HGDIOBJ,
    /// The DC's own font, selected back before the cached fonts are deleted.
    old_font: HGDIOBJ,
    bits: *mut u32,
    pub w: i32,
    pub h: i32,
    fonts: Vec<((u32, bool), HFONT)>,
    /// GDI text was queued since the last flush; pixels must not be touched before `GdiFlush`.
    pending: bool,
}

impl Surface {
    pub fn new(w: i32, h: i32) -> Option<Self> {
        let (w, h) = (w.max(1), h.max(1));
        // SAFETY: plain GDI object creation; every handle is checked and owned by the result.
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    // Negative: top-down rows.
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [0],
            };
            let mut bits: *mut c_void = null_mut();
            let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                if !bmp.is_null() {
                    DeleteObject(bmp);
                }
                DeleteDC(dc);
                return None;
            }
            let old_bmp = SelectObject(dc, bmp);
            if old_bmp.is_null() {
                DeleteObject(bmp);
                DeleteDC(dc);
                return None;
            }
            let old_font = GetCurrentObject(dc, OBJ_FONT);
            SetBkMode(dc, TRANSPARENT);
            SetTextAlign(dc, TA_BASELINE);
            Some(Self { dc, bmp, old_bmp, old_font, bits: bits.cast(), w, h, fonts: Vec::new(), pending: false })
        }
    }

    fn flush(&mut self) {
        if self.pending {
            // SAFETY: no arguments.
            unsafe { GdiFlush() };
            self.pending = false;
        }
    }

    /// All pixels, `0xXXRRGGBB`, after the queued text is drawn.
    pub fn pixels(&mut self) -> &[u32] {
        self.flush();
        // SAFETY: the DIB section holds `w × h` 32-bit pixels for as long as `self` lives.
        unsafe { std::slice::from_raw_parts(self.bits, (self.w * self.h) as usize) }
    }

    fn pixels_mut(&mut self) -> &mut [u32] {
        self.flush();
        // SAFETY: as in `pixels`, and `&mut self` makes this the only view.
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize) }
    }

    pub fn clear(&mut self, c: Rgb) {
        let v = bgrx(c);
        self.pixels_mut().fill(v);
    }

    /// The Arial font of `px` and weight, selected into the DC (`false` when GDI refused).
    fn select_font(&mut self, px: u32, bold: bool) -> bool {
        let f = self.font(px, bold);
        // SAFETY: valid DC and font handle.
        !f.is_null() && !unsafe { SelectObject(self.dc, f) }.is_null()
    }

    fn font(&mut self, px: u32, bold: bool) -> HFONT {
        if let Some((_, f)) = self.fonts.iter().find(|(k, _)| *k == (px, bold)) {
            return *f;
        }
        let face = wide("Arial");
        // SAFETY: valid NUL-terminated face name; the font is owned by `self.fonts`.
        let f = unsafe {
            CreateFontW(
                -(px.max(1) as i32),
                0,
                0,
                0,
                if bold { FW_BOLD } else { FW_NORMAL },
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_TT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                NONANTIALIASED_QUALITY,
                0,
                face.as_ptr(),
            )
        };
        // A refused font is not cached: the next call tries again.
        if !f.is_null() {
            self.fonts.push(((px, bold), f));
        }
        f
    }

    /// Copy `w × h` from the top-left to `dst`.
    pub fn blit(&mut self, dst: HDC, w: i32, h: i32) {
        self.flush();
        // SAFETY: both DCs are valid for the call.
        unsafe { BitBlt(dst, 0, 0, w.min(self.w), h.min(self.h), self.dc, 0, 0, SRCCOPY) };
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: the objects were created by `new` / `font` and are released once.
        unsafe {
            GdiFlush();
            // Nothing of ours stays selected: a selected object cannot be deleted.
            if !self.old_font.is_null() {
                SelectObject(self.dc, self.old_font);
            }
            SelectObject(self.dc, self.old_bmp);
            DeleteObject(self.bmp);
            for (_, f) in &self.fonts {
                DeleteObject(*f);
            }
            DeleteDC(self.dc);
        }
    }
}

impl Canvas for Surface {
    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = ((x + w).min(self.w), (y + h).min(self.h));
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let v = bgrx(c);
        let stride = self.w as usize;
        let px = self.pixels_mut();
        for row in y0..y1 {
            let a = row as usize * stride;
            px[a + x0 as usize..a + x1 as usize].fill(v);
        }
    }

    fn measure(&mut self, text: &str, px: u32, bold: bool) -> i32 {
        if text.is_empty() {
            return 0;
        }
        if !self.select_font(px, bold) {
            return 0;
        }
        let t: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE::default();
        // SAFETY: valid DC with its font selected and a UTF-16 buffer of the given length.
        if unsafe { GetTextExtentPoint32W(self.dc, t.as_ptr(), t.len() as i32, &mut size) } == 0 {
            return 0;
        }
        size.cx
    }

    fn draw(&mut self, x: i32, baseline: i32, clip_x1: i32, text: &str, px: u32, bold: bool, c: Rgb) -> i32 {
        if text.is_empty() || clip_x1 <= x {
            return 0;
        }
        if !self.select_font(px, bold) {
            return 0;
        }
        let t: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE::default();
        let clip = RECT { left: x.max(0), top: 0, right: clip_x1.min(self.w), bottom: self.h };
        // SAFETY: valid DC with its font selected, rectangle and UTF-16 buffer.
        let w = unsafe {
            let got = GetTextExtentPoint32W(self.dc, t.as_ptr(), t.len() as i32, &mut size);
            SetTextColor(self.dc, u32::from(c.0) | (u32::from(c.1) << 8) | (u32::from(c.2) << 16));
            ExtTextOutW(self.dc, x, baseline, ETO_CLIPPED, &clip, t.as_ptr(), t.len() as u32, std::ptr::null());
            if got != 0 { size.cx } else { 0 }
        };
        self.pending = true;
        w.min(clip_x1 - x)
    }
}
