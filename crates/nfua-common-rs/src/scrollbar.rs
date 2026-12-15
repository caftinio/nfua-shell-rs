//! Reusable vertical and horizontal scrollbar geometry, hit-testing, and mouse-drag math.
//!
//! Ensures every NFUA OS Rust applet provides smooth left-mouse thumb dragging,
//! click-on-track jumping + immediate drag, and a generous clickable hit strip even
//! when the visual scrollbar track is sleek (e.g. 5–6 px).

/// Vertical scrollbar geometry & interaction helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VScrollbar {
    /// Visual track rectangle.
    pub track_x: i32,
    pub track_y: i32,
    pub track_w: i32,
    pub track_h: i32,
    /// Generous pointer hit strip (right-aligned to `track_x + track_w`).
    pub hit_x: i32,
    pub hit_w: i32,
    /// Visual thumb vertical span (`thumb_y..thumb_y + thumb_h`).
    pub thumb_y: i32,
    pub thumb_h: i32,
    /// Maximum scroll offset (`>= 1`).
    pub max_scroll: i32,
}

impl VScrollbar {
    /// Minimum vertical scrollbar thumb length in physical pixels (`24 px`).
    pub const MIN_THUMB_PX: i32 = 24;

    /// Compute the minimum vertical scrollbar thumb length for a bar width and track height,
    /// enforcing the `>= 24 px` floor when the track is tall enough (`min(track_h.max(0))`).
    #[inline]
    pub fn min_thumb_px(bar_w: i32, track_h: i32) -> i32 {
        bar_w
            .saturating_mul(2)
            .max(Self::MIN_THUMB_PX)
            .min(track_h.max(0))
    }

    /// Clamp a pixel scroll offset into `0..=(content_h - viewport_h).max(0)`.
    #[inline]
    pub fn clamp_scroll_px(scroll_px: i32, viewport_h: i32, content_h: i32) -> i32 {
        let max_scroll = content_h.saturating_sub(viewport_h).max(0);
        scroll_px.clamp(0, max_scroll)
    }

    /// Clamp a mutable pixel scroll offset against an optional active [`VScrollbar`].
    ///
    /// Resets `*scroll_px` to `0` when `sb` is `None` so resize-grow to no-overflow
    /// never strands a stale scroll offset.
    #[inline]
    pub fn clamp_to_optional(scroll_px: &mut i32, sb: Option<&VScrollbar>) {
        *scroll_px = sb.map_or(0, |s| (*scroll_px).clamp(0, s.max_scroll.max(0)));
    }

    /// Compute vertical scrollbar geometry for pixel-scrolled content.
    ///
    /// Returns `None` when content fits (`content_h <= viewport_h`) or track height is invalid.
    #[allow(clippy::too_many_arguments)]
    pub fn compute(
        track_x: i32,
        track_y: i32,
        track_w: i32,
        track_h: i32,
        viewport_h: i32,
        content_h: i32,
        scroll: i32,
        min_thumb_h: i32,
        min_hit_w: i32,
    ) -> Option<Self> {
        let max_scroll = content_h - viewport_h;
        if max_scroll <= 0 || track_h <= 0 || content_h <= 0 || viewport_h <= 0 {
            return None;
        }
        let thumb_h = (((track_h as f64) * (viewport_h as f64 / content_h as f64)).round() as i32)
            .clamp(min_thumb_h.min(track_h).max(1), track_h);
        let travel = (track_h - thumb_h).max(0);
        let frac = (scroll.clamp(0, max_scroll) as f64) / (max_scroll as f64);
        let thumb_y = track_y + ((travel as f64) * frac).round() as i32;
        let hit_w = track_w.max(min_hit_w).max(1);
        let hit_x = track_x + track_w - hit_w;
        Some(Self {
            track_x,
            track_y,
            track_w,
            track_h,
            hit_x,
            hit_w,
            thumb_y,
            thumb_h,
            max_scroll,
        })
    }

    /// Compute vertical scrollbar geometry from explicit `max_scroll` and `visible_span / total_span`.
    /// Useful for row-indexed lists (`scroll` in `0..=max_scroll`).
    #[allow(clippy::too_many_arguments)]
    pub fn from_counts(
        track_x: i32,
        track_y: i32,
        track_w: i32,
        track_h: i32,
        visible_rows: i32,
        total_rows: i32,
        scroll_row: i32,
        min_thumb_h: i32,
        min_hit_w: i32,
    ) -> Option<Self> {
        Self::compute(
            track_x,
            track_y,
            track_w,
            track_h,
            visible_rows,
            total_rows,
            scroll_row,
            min_thumb_h,
            min_hit_w,
        )
    }

    /// True if `(mx, my)` lies inside the clickable/draggable scrollbar hit strip.
    #[inline]
    pub fn hit_track(&self, mx: i32, my: i32) -> bool {
        mx >= self.hit_x
            && mx < self.hit_x + self.hit_w
            && my >= self.track_y
            && my < self.track_y + self.track_h
    }

    /// True if `(mx, my)` lies on the scrollbar thumb (within the generous hit strip).
    #[inline]
    pub fn hit_thumb(&self, mx: i32, my: i32) -> bool {
        self.hit_track(mx, my) && my >= self.thumb_y && my < self.thumb_y + self.thumb_h
    }

    /// Handle left-mouse `ButtonPress` at `(mx, my)`.
    ///
    /// Returns `Some((grab_offset, jumped_scroll))`:
    /// - Clicking on the **thumb** returns `(my - thumb_y, None)` so dragging starts cleanly
    ///   without jumping.
    /// - Clicking on the **track** above/below the thumb centers the thumb at `my`, returns
    ///   `(thumb_h / 2, Some(new_scroll))`, and allows seamless continued dragging.
    pub fn on_press(&self, mx: i32, my: i32) -> Option<(i32, Option<i32>)> {
        if !self.hit_track(mx, my) {
            return None;
        }
        if self.hit_thumb(mx, my) {
            Some(((my - self.thumb_y).clamp(0, self.thumb_h), None))
        } else {
            let grab = self.thumb_h / 2;
            let jumped = self.drag_scroll(my, grab);
            Some((grab, Some(jumped)))
        }
    }

    /// Map pointer Y and saved `grab_offset` during a drag to a clamped scroll offset `0..=max_scroll`.
    pub fn drag_scroll(&self, my: i32, grab_offset: i32) -> i32 {
        let travel = (self.track_h - self.thumb_h).max(1);
        let pos = (my - grab_offset - self.track_y).clamp(0, travel);
        let frac = (pos as f64) / (travel as f64);
        (frac * (self.max_scroll as f64)).round() as i32
    }
}

/// Horizontal scrollbar geometry & interaction helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HScrollbar {
    pub track_x: i32,
    pub track_y: i32,
    pub track_w: i32,
    pub track_h: i32,
    pub hit_y: i32,
    pub hit_h: i32,
    pub thumb_x: i32,
    pub thumb_w: i32,
    pub max_scroll: i32,
}

impl HScrollbar {
    #[allow(clippy::too_many_arguments)]
    pub fn compute(
        track_x: i32,
        track_y: i32,
        track_w: i32,
        track_h: i32,
        viewport_w: i32,
        content_w: i32,
        scroll: i32,
        min_thumb_w: i32,
        min_hit_h: i32,
    ) -> Option<Self> {
        let max_scroll = content_w - viewport_w;
        if max_scroll <= 0 || track_w <= 0 || content_w <= 0 || viewport_w <= 0 {
            return None;
        }
        let thumb_w = (((track_w as f64) * (viewport_w as f64 / content_w as f64)).round() as i32)
            .clamp(min_thumb_w.min(track_w).max(1), track_w);
        let travel = (track_w - thumb_w).max(0);
        let frac = (scroll.clamp(0, max_scroll) as f64) / (max_scroll as f64);
        let thumb_x = track_x + ((travel as f64) * frac).round() as i32;
        let hit_h = track_h.max(min_hit_h).max(1);
        let hit_y = track_y + track_h - hit_h;
        Some(Self {
            track_x,
            track_y,
            track_w,
            track_h,
            hit_y,
            hit_h,
            thumb_x,
            thumb_w,
            max_scroll,
        })
    }

    #[inline]
    pub fn hit_track(&self, mx: i32, my: i32) -> bool {
        mx >= self.track_x
            && mx < self.track_x + self.track_w
            && my >= self.hit_y
            && my < self.hit_y + self.hit_h
    }

    #[inline]
    pub fn hit_thumb(&self, mx: i32, my: i32) -> bool {
        self.hit_track(mx, my) && mx >= self.thumb_x && mx < self.thumb_x + self.thumb_w
    }

    pub fn on_press(&self, mx: i32, my: i32) -> Option<(i32, Option<i32>)> {
        if !self.hit_track(mx, my) {
            return None;
        }
        if self.hit_thumb(mx, my) {
            Some(((mx - self.thumb_x).clamp(0, self.thumb_w), None))
        } else {
            let grab = self.thumb_w / 2;
            let jumped = self.drag_scroll(mx, grab);
            Some((grab, Some(jumped)))
        }
    }

    pub fn drag_scroll(&self, mx: i32, grab_offset: i32) -> i32 {
        let travel = (self.track_w - self.thumb_w).max(1);
        let pos = (mx - grab_offset - self.track_x).clamp(0, travel);
        let frac = (pos as f64) / (travel as f64);
        (frac * (self.max_scroll as f64)).round() as i32
    }
}

/// Panic-free `v.clamp(min, max)` for lengths on tiny windows: `max` is floored at 1 and
/// `min` is capped to it, so `min > max` (e.g. a 24 px minimum thumb in a 10 px track) can
/// never panic. Result is always in `1..=max.max(1)` when `min >= 1`.
#[inline]
pub fn clamp_len(v: i32, min: i32, max: i32) -> i32 {
    let hi = max.max(1);
    v.clamp(min.min(hi), hi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clamp_len_never_panics_on_tiny_tracks() {
        assert_eq!(clamp_len(50, 24, 200), 50);
        assert_eq!(clamp_len(5, 24, 200), 24);
        assert_eq!(clamp_len(500, 24, 200), 200);
        // min > max: capped instead of panicking
        assert_eq!(clamp_len(3, 48, 10), 10);
        assert_eq!(clamp_len(3, 48, 0), 1);
        assert_eq!(clamp_len(3, 48, -7), 1);
    }

    #[test]
    fn test_vscrollbar_thumb_and_track_drag() {
        let sb = VScrollbar::compute(290, 100, 6, 400, 400, 1200, 0, 24, 14).unwrap();
        assert_eq!(sb.max_scroll, 800);
        assert_eq!(sb.hit_w, 14);
        assert_eq!(sb.hit_x, 282);
        assert_eq!(sb.thumb_y, 100);
        // Click on thumb (inside wider hit strip to the left of visual track)
        let (grab, jump) = sb.on_press(284, 120).unwrap();
        assert_eq!(grab, 20);
        assert_eq!(jump, None);
        // Drag down to bottom
        assert_eq!(sb.drag_scroll(500, grab), 800);
        // Drag above top clamps to 0
        assert_eq!(sb.drag_scroll(50, grab), 0);
        // Click on track below thumb jumps immediately
        let (grab2, jump2) = sb.on_press(292, 400).unwrap();
        assert_eq!(grab2, sb.thumb_h / 2);
        assert!(jump2.unwrap() > 400);
    }

    #[test]
    fn test_vscrollbar_none_when_content_fits() {
        assert!(VScrollbar::compute(100, 0, 6, 400, 400, 400, 0, 24, 14).is_none());
        assert!(VScrollbar::compute(100, 0, 6, 400, 400, 200, 0, 24, 14).is_none());
    }

    #[test]
    fn test_hscrollbar_drag() {
        let sb = HScrollbar::compute(0, 500, 400, 6, 400, 1000, 0, 24, 14).unwrap();
        assert_eq!(sb.max_scroll, 600);
        assert_eq!(sb.hit_h, 14);
        let (grab, jump) = sb.on_press(300, 495).unwrap();
        assert!(jump.unwrap() > 300);
        assert_eq!(sb.drag_scroll(400, grab), 600);
    }

    #[test]
    fn test_vscrollbar_min_thumb_px_floors_and_caps_to_track() {
        assert_eq!(VScrollbar::MIN_THUMB_PX, 24);
        assert_eq!(VScrollbar::min_thumb_px(6, 400), 24);
        assert_eq!(VScrollbar::min_thumb_px(16, 400), 32);
        // Tiny track caps below 24 px cleanly without underflow.
        assert_eq!(VScrollbar::min_thumb_px(6, 10), 10);
        // Zero and negative tracks return 0.
        assert_eq!(VScrollbar::min_thumb_px(6, 0), 0);
        assert_eq!(VScrollbar::min_thumb_px(6, -12), 0);
    }

    #[test]
    fn test_vscrollbar_clamp_scroll_px_and_optional() {
        assert_eq!(VScrollbar::clamp_scroll_px(-40, 400, 1200), 0);
        assert_eq!(VScrollbar::clamp_scroll_px(350, 400, 1200), 350);
        assert_eq!(VScrollbar::clamp_scroll_px(9999, 400, 1200), 800);
        assert_eq!(VScrollbar::clamp_scroll_px(250, 400, 300), 0);

        let sb = VScrollbar::compute(290, 0, 6, 400, 400, 1200, 500, 24, 14).unwrap();
        let mut scroll = 950;
        VScrollbar::clamp_to_optional(&mut scroll, Some(&sb));
        assert_eq!(scroll, 800);

        scroll = -25;
        VScrollbar::clamp_to_optional(&mut scroll, Some(&sb));
        assert_eq!(scroll, 0);

        // Resize-grow so content fits -> scrollbar becomes None and stale scroll resets to 0.
        scroll = 450;
        let fitted = VScrollbar::compute(290, 0, 6, 1200, 1200, 1200, scroll, 24, 14);
        assert!(fitted.is_none());
        VScrollbar::clamp_to_optional(&mut scroll, fitted.as_ref());
        assert_eq!(scroll, 0);
    }
}
