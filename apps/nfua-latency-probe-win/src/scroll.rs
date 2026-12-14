//! The vertical scroll view: offset, thumb geometry, thumb drag, track paging and wheel.

/// `(x, y, w, h)` in physical pixels.
pub type Rect = (i32, i32, i32, i32);

/// Physical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Scroll {
    pub y: i32,
    /// Height of the content under the pinned strip.
    pub content_h: i32,
    pub view_w: i32,
    pub view_h: i32,
    /// Pinned strip on top.
    pub top: i32,
    /// Bar width.
    pub bar: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Miss,
    Paged,
    /// Thumb grabbed `grab` px below its top.
    Thumb(i32),
}

impl Scroll {
    /// Visible height of the content area.
    pub fn page_h(&self) -> i32 {
        (self.view_h - self.top).max(1)
    }

    pub fn max(&self) -> i32 {
        (self.content_h - self.page_h()).max(0)
    }

    pub fn has_bar(&self) -> bool {
        self.max() > 0
    }

    /// Width the content may use.
    pub fn avail_w(&self) -> i32 {
        if self.has_bar() {
            self.view_w - self.bar
        } else {
            self.view_w
        }
    }

    pub fn clamp(&mut self) -> bool {
        let y = self.y.clamp(0, self.max());
        let moved = y != self.y;
        self.y = y;
        moved
    }

    pub fn scroll_by(&mut self, dy: i32) -> bool {
        let before = self.y;
        self.y = self.y.saturating_add(dy);
        self.clamp();
        self.y != before
    }

    /// `(track, thumb)` as `(x, y, w, h)`.
    pub fn bar_rects(&self) -> Option<(Rect, Rect)> {
        if !self.has_bar() {
            return None;
        }
        let track = (self.view_w - self.bar, self.top, self.bar, self.page_h());
        let len = track.3;
        let min_thumb = (self.bar * 3).min(len);
        let th = ((i64::from(len) * i64::from(self.page_h()) / i64::from(self.content_h.max(1))) as i32).clamp(min_thumb, len);
        let room = len - th;
        let ty = if self.max() > 0 { (i64::from(room) * i64::from(self.y) / i64::from(self.max())) as i32 } else { 0 };
        Some((track, (track.0, track.1 + ty, track.2, th)))
    }

    pub fn press(&mut self, x: i32, y: i32) -> Press {
        let Some((track, thumb)) = self.bar_rects() else { return Press::Miss };
        if x < track.0 || x >= track.0 + track.2 || y < track.1 || y >= track.1 + track.3 {
            return Press::Miss;
        }
        if y >= thumb.1 && y < thumb.1 + thumb.3 {
            return Press::Thumb(y - thumb.1);
        }
        let page = self.page_h();
        self.scroll_by(if y < thumb.1 { -page } else { page });
        Press::Paged
    }

    /// The thumb follows the pointer at `y` (grabbed `grab` px below its top), clamped to the
    /// track; works with the pointer anywhere, on or off the track.
    pub fn drag(&mut self, y: i32, grab: i32) -> bool {
        let Some((track, thumb)) = self.bar_rects() else { return false };
        let room = track.3 - thumb.3;
        if room <= 0 {
            return false;
        }
        let pos = (y - grab - track.1).clamp(0, room);
        let before = self.y;
        self.y = (i64::from(pos) * i64::from(self.max()) / i64::from(room)) as i32;
        self.clamp();
        self.y != before
    }
}

/// Accumulates fractional `WM_MOUSEWHEEL` deltas (`120` = one notch) for high-resolution wheels
/// and Precision Touchpads, returning the whole physical pixels to scroll now.
pub fn wheel_step(rem: &mut i32, delta: i32, step: i32) -> i32 {
    if delta == 0 || step <= 0 {
        return 0;
    }
    let add = -delta.saturating_mul(step);
    if (*rem > 0 && add < 0) || (*rem < 0 && add > 0) {
        *rem = 0;
    }
    *rem = rem.saturating_add(add);
    let px = *rem / 120;
    *rem %= 120;
    px
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_page_and_wheel() {
        let mut s = Scroll { y: 0, content_h: 2000, view_w: 1000, view_h: 1072, top: 72, bar: 16 };
        assert!(s.has_bar());
        assert_eq!(s.max(), 1000);
        assert_eq!(s.avail_w(), 984);
        let (track, thumb) = s.bar_rects().unwrap();
        assert_eq!(track, (984, 72, 16, 1000));
        assert_eq!(thumb.3, 500);
        // Track click below the thumb pages down, above pages up.
        assert_eq!(s.press(990, 72 + 900), Press::Paged);
        assert_eq!(s.y, 1000);
        assert_eq!(s.press(990, 80), Press::Paged);
        assert_eq!(s.y, 0);
        // Grab the thumb, drag far below the track: clamps to the end.
        let Press::Thumb(grab) = s.press(990, 100) else { panic!() };
        assert!(s.drag(5000, grab));
        assert_eq!(s.y, 1000);
        assert!(s.drag(-5000, grab));
        assert_eq!(s.y, 0);
        // Half way.
        s.drag(72 + grab + 250, grab);
        assert_eq!(s.y, 500);
        assert!(s.scroll_by(10_000));
        assert_eq!(s.y, 1000);
        assert!(!s.scroll_by(1));
        assert_eq!(s.press(10, 10), Press::Miss);
        let mut fits = Scroll { y: 40, content_h: 100, view_w: 500, view_h: 500, top: 36, bar: 8 };
        assert!(fits.clamp());
        assert!(!fits.has_bar() && fits.bar_rects().is_none() && fits.y == 0);
    }

    #[test]
    fn high_res_wheel_sub_notch_deltas_accumulate() {
        let mut rem = 0;
        // Standard full notch: -120 * 48 / 120 = +48 px down, 0 remainder.
        assert_eq!(wheel_step(&mut rem, -120, 48), 48);
        assert_eq!(rem, 0);
        // Precision Touchpad micro-ticks (delta = -1 at step = 48): 48, 96 -> 0 px; 3rd -> 1 px (rem 24).
        assert_eq!(wheel_step(&mut rem, -1, 48), 0);
        assert_eq!(wheel_step(&mut rem, -1, 48), 0);
        assert_eq!(wheel_step(&mut rem, -1, 48), 1);
        assert_eq!(rem, 24);
        // 120 micro-ticks of -1 total exactly 48 px.
        let mut rem2 = 0;
        let total: i32 = (0..120).map(|_| wheel_step(&mut rem2, -1, 48)).sum();
        assert_eq!((total, rem2), (48, 0));
        // Reversing direction clears stale remainder cleanly.
        assert_eq!(wheel_step(&mut rem, 120, 48), -48);
        assert_eq!(rem, 0);
    }
}
