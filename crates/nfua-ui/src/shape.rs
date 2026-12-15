//! X11 SHAPE bounding masks for rounded Modern popups, menus and flyouts.
//!
//! On a non-composited X server an override-redirect window is always a rectangle: the
//! pixels outside an anti-aliased rounded border stay whatever the window was filled with
//! (black corner triangles). Clipping the window with a SHAPE bounding mask that follows
//! the same curve as `modern_ui::fill_rounded_rect` hides them.
//!
//! Classic never gets a mask: [`ShapeCache`] leaves a window that was never shaped alone,
//! and restores the full rectangle when a shaped window switches back to Classic.
//!
//! Two corner profiles exist: [`CornerProfile::Circular`] matches
//! `modern_ui::fill_rounded_rect` exactly, [`CornerProfile::Squircle`] matches the
//! continuous-curvature `math_ui::fill_squircle_rect` used by this crate's widgets (cards,
//! panels, pills). Pick the one the window's background is painted with.

use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::theme::UiStyle;
use nfua_common_rs::window_geom;
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xproto::{AtomEnum, ClipOrdering, ConnectionExt, Rectangle, Window};

use crate::math_ui::{squircle_inset_x, superellipse_dx, SQUIRCLE_N, WINDOW_N};

/// Let the WM own the clip so tiling, fullscreen and theme changes can
/// remove it completely. Older WMs and bare X servers need a local mask.
pub fn wm_radius_atom(conn: &impl Connection, root: Window) -> Option<u32> {
    let radius = conn.intern_atom(true, b"_NFUA_CSD_RADIUS").ok()?.reply().ok()?.atom;
    let supported = conn.intern_atom(true, b"_NET_SUPPORTED").ok()?.reply().ok()?.atom;
    let reply = conn.get_property(false, root, supported, AtomEnum::ATOM, 0, 1024).ok()?.reply().ok()?;
    let found = reply.value32()?.any(|a| a == radius);
    found.then_some(radius)
}

/// Corner curve of a SHAPE mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CornerProfile {
    /// Quarter circles (matches `modern_ui::fill_rounded_rect`).
    Circular,
    /// Continuous-curvature superellipse corners (matches `math_ui::fill_squircle_rect`, `n = 4`).
    #[default]
    Squircle,
    /// Shared G2 floating window contour (`WINDOW_N = 3.10`).
    Window,
}

impl CornerProfile {
    /// Superellipse exponent of the profile.
    pub fn exponent(self) -> f32 {
        match self {
            CornerProfile::Circular => 2.0,
            CornerProfile::Squircle => SQUIRCLE_N,
            CornerProfile::Window => WINDOW_N,
        }
    }
}

/// Corner radius (logical px) for popups, context menus and flyout windows.
pub const POPUP_RADIUS: i32 = 14;
/// Corner radius (logical px) for tooltips and small dropdowns.
pub const TOOLTIP_RADIUS: i32 = 8;

/// Physical corner radius for a `w × h` popup in `style` (0 for Classic).
pub fn popup_radius_px(style: UiStyle, w: i32, h: i32, scale: f32) -> i32 {
    radius_px(style, POPUP_RADIUS, w, h, scale)
}

/// Physical radius for a logical radius `r_lpx` in `style` (0 for Classic).
pub fn radius_px(style: UiStyle, r_lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
    if style.is_modern() {
        ModernTokens::radius_px(r_lpx, w, h, scale)
    } else {
        0
    }
}

/// Scanline rectangles of the rounded mask (exactly matches `fill_rounded_rect`).
pub fn mask_rects(w: u32, h: u32, radius_px: i32) -> Vec<Rectangle> {
    window_geom::rounded_shape_rects(w, h, radius_px)
}

/// Scanline rectangles of a superellipse-cornered mask with exponent `n` (one per corner row
/// plus the straight middle band). `n = 2` gives exactly [`mask_rects`]; `radius_px <= 0`
/// gives the single full rectangle.
pub fn mask_rects_squircle(w: u32, h: u32, radius_px: i32, n: f32) -> Vec<Rectangle> {
    let (wi, hi) = (w as i32, h as i32);
    if wi <= 0 || hi <= 0 {
        return Vec::new();
    }
    let r = radius_px.clamp(0, (wi.min(hi) / 2).max(0));
    if r == 0 {
        return vec![Rectangle { x: 0, y: 0, width: w.min(u16::MAX as u32) as u16, height: h.min(u16::MAX as u32) as u16 }];
    }
    let rf = r as f32;
    let insets: Vec<i32> = (0..r).map(|row| squircle_inset_x(rf - (row as f32 + 0.5), rf, n)).collect();
    let line = |y: i32, inset: i32| Rectangle { x: inset as i16, y: y as i16, width: (wi - inset * 2).max(1) as u16, height: 1 };
    let mut rects = Vec::with_capacity(r as usize * 2 + 1);
    rects.extend(insets.iter().enumerate().map(|(row, &i)| line(row as i32, i)));
    if hi - r * 2 > 0 {
        rects.push(Rectangle { x: 0, y: r as i16, width: wi as u16, height: (hi - r * 2) as u16 });
    }
    rects.extend(insets.iter().enumerate().rev().map(|(row, &i)| line(hi - 1 - row as i32, i)));
    rects
}

/// Scanline rectangles of a superellipse-cornered mask with continuous radius `radius_px` and
/// exponent `n` (`radius_px <= 0.0` gives the single full rectangle).
pub fn mask_rects_squircle_f(w: u32, h: u32, radius_px: f32, n: f32) -> Vec<Rectangle> {
    let (wi, hi) = (w as i32, h as i32);
    if wi <= 0 || hi <= 0 {
        return Vec::new();
    }
    let rf = radius_px.clamp(0.0, (wi.min(hi) as f32 * 0.5).max(0.0));
    let r = rf.ceil() as i32;
    if r <= 0 || rf <= 0.0 {
        return vec![Rectangle { x: 0, y: 0, width: w.min(u16::MAX as u32) as u16, height: h.min(u16::MAX as u32) as u16 }];
    }
    let insets: Vec<i32> = (0..r)
        .map(|row| {
            let dy = rf - (row as f32 + 0.5);
            if dy.abs() >= rf {
                r
            } else {
                let dx = superellipse_dx(rf, dy, n);
                (rf - dx - 0.5).ceil().clamp(0.0, (wi / 2) as f32) as i32
            }
        })
        .collect();
    let line = |y: i32, inset: i32| Rectangle { x: inset as i16, y: y as i16, width: (wi - inset * 2).max(1) as u16, height: 1 };
    let mut rects = Vec::with_capacity(r as usize * 2 + 1);
    rects.extend(insets.iter().enumerate().map(|(row, &i)| line(row as i32, i)));
    if hi - r * 2 > 0 {
        rects.push(Rectangle { x: 0, y: r as i16, width: wi as u16, height: (hi - r * 2) as u16 });
    }
    rects.extend(insets.iter().enumerate().rev().map(|(row, &i)| line(hi - 1 - row as i32, i)));
    rects
}

/// Scanline rectangles of the shared G2 floating window contour (`WINDOW_N = 3.10`).
pub fn mask_rects_window(w: u32, h: u32, radius_px: f32) -> Vec<Rectangle> {
    mask_rects_squircle_f(w, h, radius_px, WINDOW_N)
}

/// Mask rectangles for `profile`.
pub fn mask_rects_for(profile: CornerProfile, w: u32, h: u32, radius_px: i32) -> Vec<Rectangle> {
    match profile {
        CornerProfile::Circular => mask_rects(w, h, radius_px),
        CornerProfile::Squircle => mask_rects_squircle(w, h, radius_px, SQUIRCLE_N),
        CornerProfile::Window => mask_rects_window(w, h, radius_px as f32),
    }
}

/// Apply (or reset, for `radius_px <= 0`) the bounding mask right now.
pub fn apply_mask<C: Connection>(conn: &C, win: Window, w: u32, h: u32, radius_px: i32) {
    window_geom::apply_rounded_window_shape(conn, win, w, h, radius_px);
}

/// Apply (or reset) a bounding mask with the given corner `profile` right now.
pub fn apply_mask_profile<C: Connection>(conn: &C, win: Window, w: u32, h: u32, radius_px: i32, profile: CornerProfile) {
    if profile == CornerProfile::Circular {
        apply_mask(conn, win, w, h, radius_px);
        return;
    }
    let rects = mask_rects_for(profile, w, h, radius_px);
    if rects.is_empty() {
        return;
    }
    let _ = shape::rectangles(conn, SO::SET, SK::BOUNDING, ClipOrdering::YX_BANDED, win, 0, 0, &rects);
}

/// Remembers the last mask sent for one window so repaints never resend it and Classic
/// windows that were never shaped are never touched.
///
/// [`new`](Self::new) / `Default` use the squircle profile of this crate's widgets;
/// [`circular`](Self::circular) matches windows painted with `modern_ui::fill_rounded_rect`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShapeCache {
    last: Option<(u32, u32, i32)>,
    profile: CornerProfile,
}

impl ShapeCache {
    pub const fn new() -> Self {
        Self { last: None, profile: CornerProfile::Squircle }
    }

    /// A cache whose masks follow quarter circles (`modern_ui::fill_rounded_rect`).
    pub const fn circular() -> Self {
        Self { last: None, profile: CornerProfile::Circular }
    }

    /// Corner profile of the masks this cache sends.
    pub fn profile(&self) -> CornerProfile {
        self.profile
    }

    /// Switch the corner profile; the next [`apply`](Self::apply) resends a rounded mask.
    pub fn set_profile(&mut self, profile: CornerProfile) {
        if self.profile != profile {
            self.profile = profile;
            if matches!(self.last, Some((_, _, r)) if r > 0) {
                self.last = Some((0, 0, -1));
            }
        }
    }

    /// What [`apply`](Self::apply) would send for this size / radius, without an X call.
    /// `None` = nothing to do.
    pub fn plan(&self, w: u32, h: u32, radius_px: i32) -> Option<i32> {
        let r = radius_px.max(0);
        match self.last {
            Some(prev) if prev == (w, h, r) => None,
            // Never shaped and still rectangular: leave Classic windows untouched.
            None if r == 0 => None,
            Some((_, _, 0)) if r == 0 => None,
            _ => Some(r),
        }
    }

    /// Mark the window as reshaped (or reset) to `radius_px` at `w × h`.
    pub fn record(&mut self, w: u32, h: u32, radius_px: i32) {
        self.last = Some((w, h, radius_px.max(0)));
    }

    /// Shape `win` for `style` at `w × h`; returns the radius in effect.
    pub fn apply<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        w: u32,
        h: u32,
        style: UiStyle,
        scale: f32,
    ) -> i32 {
        let r = popup_radius_px(style, w as i32, h as i32, scale);
        self.apply_radius(conn, win, w, h, r)
    }

    /// Shape `win` with an explicit physical radius; returns the radius in effect.
    pub fn apply_radius<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        w: u32,
        h: u32,
        radius_px: i32,
    ) -> i32 {
        if let Some(r) = self.plan(w, h, radius_px) {
            apply_mask_profile(conn, win, w, h, r, self.profile);
            self.record(w, h, r);
        }
        radius_px.max(0)
    }

    /// Forget the window (after it was destroyed and a new one will reuse this cache).
    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_has_no_radius() {
        assert_eq!(popup_radius_px(UiStyle::Classic, 300, 200, 2.0), 0);
        assert_eq!(popup_radius_px(UiStyle::Modern, 300, 200, 1.0), 14);
        assert_eq!(popup_radius_px(UiStyle::Modern, 300, 200, 2.0), 28);
        // Clamped to half the short side.
        assert_eq!(popup_radius_px(UiStyle::Modern, 300, 20, 2.0), 10);
    }

    #[test]
    fn mask_cuts_the_corners() {
        let rects = mask_rects(100, 60, 14);
        let covers = |x: i32, y: i32| {
            rects.iter().any(|r| {
                x >= r.x as i32
                    && x < r.x as i32 + r.width as i32
                    && y >= r.y as i32
                    && y < r.y as i32 + r.height as i32
            })
        };
        for (x, y) in [(0, 0), (99, 0), (0, 59), (99, 59), (2, 1)] {
            assert!(!covers(x, y), "corner pixel ({x},{y}) is visible");
        }
        for (x, y) in [(50, 0), (0, 30), (99, 30), (50, 59), (50, 30)] {
            assert!(covers(x, y), "edge/inner pixel ({x},{y}) is clipped");
        }
        assert_eq!(mask_rects(100, 60, 0).len(), 1);
    }

    fn covers(rects: &[Rectangle], x: i32, y: i32) -> bool {
        rects.iter().any(|r| {
            x >= r.x as i32 && x < r.x as i32 + r.width as i32 && y >= r.y as i32 && y < r.y as i32 + r.height as i32
        })
    }

    #[test]
    fn squircle_mask_with_n2_equals_the_circular_mask() {
        for (w, h, r) in [(100, 60, 14), (300, 200, 28), (40, 20, 10), (10, 10, 50)] {
            let a = mask_rects(w, h, r);
            let b = mask_rects_squircle(w, h, r, 2.0);
            assert_eq!(a.len(), b.len());
            for (p, q) in a.iter().zip(&b) {
                assert_eq!((p.x, p.y, p.width, p.height), (q.x, q.y, q.width, q.height));
            }
        }
    }

    #[test]
    fn squircle_mask_is_symmetric_cuts_corners_and_tiles_exactly() {
        let (w, h, r) = (120i32, 70i32, 20);
        let rects = mask_rects_for(CornerProfile::Squircle, w as u32, h as u32, r);
        let area: i32 = rects.iter().map(|q| q.width as i32 * q.height as i32).sum();
        let mut count = 0;
        for y in 0..h {
            for x in 0..w {
                let c = covers(&rects, x, y);
                count += i32::from(c);
                assert_eq!(c, covers(&rects, w - 1 - x, y), "x mirror {x},{y}");
                assert_eq!(c, covers(&rects, x, h - 1 - y), "y mirror {x},{y}");
            }
        }
        assert_eq!(area, count, "no overlapping strips");
        for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1), (2, 2)] {
            assert!(!covers(&rects, x, y), "corner {x},{y}");
        }
        for (x, y) in [(r, 0), (0, r), (w / 2, h / 2), (w - 1, h / 2)] {
            assert!(covers(&rects, x, y), "edge {x},{y}");
        }
        // The squircle keeps more of every corner than the circle, never less.
        let circ = mask_rects(w as u32, h as u32, r);
        for y in 0..h {
            for x in 0..w {
                if covers(&circ, x, y) {
                    assert!(covers(&rects, x, y), "{x},{y}");
                }
            }
        }
        // Agrees with the painted squircle: pixels the fill covers fully are never clipped.
        let (hx, hy) = (w as f32 / 2.0, h as f32 / 2.0);
        for y in 0..h {
            for x in 0..w {
                let d = crate::math_ui::sdf_squircle_box(x as f32 + 0.5, y as f32 + 0.5, hx, hy, hx, hy, r as f32, SQUIRCLE_N);
                if d < -0.75 {
                    assert!(covers(&rects, x, y), "painted pixel {x},{y} clipped");
                } else if d > 0.75 {
                    assert!(!covers(&rects, x, y), "unpainted pixel {x},{y} shown");
                }
            }
        }
        assert_eq!(mask_rects_squircle(50, 30, 0, SQUIRCLE_N).len(), 1, "Classic: full rectangle");
    }

    #[test]
    fn profile_switch_resends_rounded_masks_only() {
        let mut c = ShapeCache::default();
        assert_eq!(c.profile(), CornerProfile::Squircle);
        assert_eq!(ShapeCache::circular().profile(), CornerProfile::Circular);
        c.record(200, 100, 28);
        c.set_profile(CornerProfile::Circular);
        assert_eq!(c.plan(200, 100, 28), Some(28), "new curve: resend");
        let mut flat = ShapeCache::new();
        flat.set_profile(CornerProfile::Circular);
        assert_eq!(flat.plan(200, 100, 0), None, "never-shaped Classic window stays untouched");
    }

    #[test]
    fn cache_never_touches_classic_and_dedups() {
        let mut c = ShapeCache::new();
        assert_eq!(c.plan(200, 100, 0), None, "never-shaped Classic window untouched");
        assert_eq!(c.plan(200, 100, 28), Some(28));
        c.record(200, 100, 28);
        assert_eq!(c.plan(200, 100, 28), None, "same size: no resend");
        assert_eq!(c.plan(220, 100, 28), Some(28), "resize: resend");
        assert_eq!(c.plan(200, 100, 0), Some(0), "back to Classic: reset to rectangle");
        c.record(200, 100, 0);
        assert_eq!(c.plan(240, 120, 0), None, "already rectangular");
        c.reset();
        assert_eq!(c.plan(200, 100, 0), None);
    }

    #[test]
    fn window_profile_uses_g2_3_10_and_supports_fractional_radius() {
        let rects = mask_rects_window(400, 240, 47.2);
        assert!(!covers(&rects, 0, 0), "corner cut at R=47.2");
        assert!(covers(&rects, 200, 0), "top middle kept");
        assert!(covers(&rects, 0, 120), "left middle kept");
        assert_eq!(mask_rects_for(CornerProfile::Window, 400, 240, 0).len(), 1);
        assert_eq!(CornerProfile::Window.exponent(), WINDOW_N);
    }
}
