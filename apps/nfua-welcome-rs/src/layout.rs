//! Pure layout maths of the Welcome window (no X server, no fonts): the initial window rect on
//! the active monitor, the header step pills and the footer buttons.
//!
//! Text widths are measured by the caller and passed in, so every case can be checked in unit
//! tests on small laptop panels (`1366×768`, `1280×800`, `1920×1080 @ 125%`) and on 4K.

use crate::draw::Rect;

/// Room kept free around a standalone window on its monitor: a little at the sides and room for
/// the taskbar plus the window's title bar at the bottom/top.
pub const MONITOR_MARGIN_W: i32 = 32;
pub const MONITOR_MARGIN_H: i32 = 96;

/// Window manager frame around a standalone window (borders, title bar).
const FRAME_W: i32 = nfua_common_rs::window_geom::WM_FRAME_MARGIN_W;
const FRAME_H: i32 = nfua_common_rs::window_geom::WM_FRAME_MARGIN_H;

/// Default standalone window size, logical px.
pub const DEFAULT_W: f32 = 900.0;
pub const DEFAULT_H: f32 = 640.0;
/// Smallest useful window, logical px (the layouts below still fit at this width).
pub const MIN_W: f32 = 560.0;
pub const MIN_H: f32 = 440.0;

fn px(v: f32, s: f32) -> i32 {
    (v * s).round() as i32
}

/// The part of `monitor` that windows may use: its intersection with `_NET_WORKAREA` (which can
/// span several monitors), or the whole monitor when they do not overlap.
pub fn usable_area(monitor: Rect, workarea: Rect) -> Rect {
    monitor.intersect(workarea).unwrap_or(monitor)
}

/// Where the window opens: `(x, y, w, h, min_w, min_h)`.
///
/// First sign-in centers the card in the usable area so the desktop remains visible.
/// A standalone window is at most `monitor - (32, 96)` and inside the
/// usable area; a saved size or position from a bigger screen is pulled back in. The minimum size
/// never exceeds what fits, so the window manager cannot push it past the screen edge either.
pub fn initial_window_rect(
    monitor: Rect,
    workarea: Rect,
    scale: f32,
    standalone: bool,
    saved: Option<(i32, i32, u32, u32)>,
) -> (i32, i32, u32, u32, u32, u32) {
    let s = scale.clamp(0.5, 4.0);
    let mon = Rect::new(monitor.x, monitor.y, monitor.w.max(1), monitor.h.max(1));
    let area = usable_area(mon, workarea);
    if !standalone {
        let card = crate::ui::wizard_card_rect(area.w, area.h, s);
        let (w, h) = (card.w as u32, card.h as u32);
        let min_w = (px(MIN_W, s) as u32).min(w);
        let min_h = (px(MIN_H, s) as u32).min(h);
        return (area.x + card.x, area.y + card.y, w, h, min_w, min_h);
    }
    let max_w = area.w.min(mon.w - MONITOR_MARGIN_W).max(1);
    let max_h = area.h.min(mon.h - MONITOR_MARGIN_H).max(1);
    let min_w = px(MIN_W, s).min(max_w).max(1);
    let min_h = px(MIN_H, s).min(max_h).max(1);
    let (want_w, want_h) = saved
        .map(|(_, _, w, h)| (w as i32, h as i32))
        .unwrap_or((px(DEFAULT_W, s), px(DEFAULT_H, s)));
    let w = want_w.clamp(min_w, max_w);
    let h = want_h.clamp(min_h, max_h);
    // Centred in the usable area, unless a saved position still fits there (with room for the
    // window manager's frame: borders and title bar).
    let cx = area.x + (area.w - w) / 2;
    let cy = area.y + (area.h - h) / 2;
    let (x, y) = match saved {
        Some((sx, sy, _, _)) => (
            sx.clamp(area.x, (area.right() - w - FRAME_W).max(area.x)),
            sy.clamp(area.y, (area.bottom() - h - FRAME_H).max(area.y)),
        ),
        None => (cx, cy),
    };
    (x, y, w as u32, h as u32, min_w as u32, min_h as u32)
}

/// Header inputs: every width is already measured at the current scale.
#[derive(Debug, Clone)]
pub struct HeaderSpec {
    /// The header strip (inside the card border).
    pub header: Rect,
    /// Logo size.
    pub logo_w: i32,
    /// "Welcome to NFUA OS" title width.
    pub title_w: i32,
    /// "Skip setup" label width; `None` on the Working / Done pages (no link there).
    pub skip_text_w: Option<i32>,
    /// Per visible step: (full label width "1  Display & Power", number-only width "1").
    pub pills: Vec<(i32, i32)>,
    /// Index into `pills` of the current step, when on a step page.
    pub active: Option<usize>,
}

/// How each pill is labelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillLabel {
    /// "2  Look & Style".
    Full,
    /// "2".
    Number,
}

#[derive(Debug, Clone)]
pub struct HeaderLayout {
    pub logo: Rect,
    /// Title origin x; `None` when the title is hidden to make room.
    pub title_x: Option<i32>,
    pub skip: Option<Rect>,
    pub pills: Vec<Rect>,
    pub labels: Vec<PillLabel>,
    pub pad_x: i32,
}

/// Lay the header out from left to right: logo + title, step pills, "Skip setup". When the full
/// pills do not fit, it tightens their padding, then hides the title, then shortens the other
/// pills to their number (the current step keeps its name) and finally all of them, so the pills
/// never run into "Skip setup" or past the card edge.
pub fn header_layout(spec: &HeaderSpec, s: f32) -> HeaderLayout {
    let h = spec.header;
    let edge = px(24.0, s);
    let pill_h = px(26.0, s);
    let logo = Rect::new(h.x + edge, h.y + (h.h - spec.logo_w) / 2, spec.logo_w, spec.logo_w);
    let skip = spec.skip_text_w.map(|tw| {
        let sp_w = tw + px(18.0, s);
        let sp_h = px(26.0, s);
        Rect::new(h.right() - edge - sp_w, h.y + (h.h - sp_h) / 2, sp_w, sp_h)
    });
    let right_bound = match skip {
        Some(r) => r.x - px(12.0, s),
        None => h.right() - edge,
    };
    let title_x = logo.right() + px(10.0, s);
    let n = spec.pills.len();
    let labels_for = |mode: u8| -> Vec<PillLabel> {
        (0..n)
            .map(|i| match mode {
                0 => PillLabel::Full,
                1 if spec.active == Some(i) => PillLabel::Full,
                _ => PillLabel::Number,
            })
            .collect()
    };
    // (show title, padding, gap, label mode) from the roomiest to the tightest.
    let tries: [(bool, f32, f32, u8); 6] = [
        (true, 12.0, 8.0, 0),
        (true, 8.0, 5.0, 0),
        (false, 8.0, 5.0, 0),
        (false, 8.0, 5.0, 1),
        (false, 8.0, 5.0, 2),
        (false, 6.0, 4.0, 2),
    ];
    let mut chosen = None;
    for (i, &(show_title, pad, gap, mode)) in tries.iter().enumerate() {
        let pad_x = px(pad, s);
        let gap = px(gap, s);
        let labels = labels_for(mode);
        let widths: Vec<i32> = spec
            .pills
            .iter()
            .zip(&labels)
            .map(|(&(full, num), l)| if *l == PillLabel::Full { full } else { num } + pad_x * 2)
            .collect();
        let total = widths.iter().sum::<i32>() + gap * (n.saturating_sub(1) as i32);
        let left_bound = if show_title {
            title_x + spec.title_w + px(14.0, s)
        } else {
            logo.right() + px(14.0, s)
        };
        let avail = right_bound - left_bound;
        if total <= avail || i == tries.len() - 1 {
            chosen = Some((show_title, pad_x, gap, labels, widths, total, left_bound, avail));
            if total <= avail {
                break;
            }
        }
    }
    let (show_title, pad_x, gap, labels, widths, total, left_bound, avail) = chosen.expect("at least one try");
    // Centred on the header when that stays clear of the title and the link, else centred in
    // the free space between them.
    let ideal_x = h.x + (h.w - total) / 2;
    let mut x = if ideal_x >= left_bound && ideal_x + total <= right_bound {
        ideal_x
    } else {
        left_bound + ((avail - total) / 2).max(0)
    };
    let y = h.y + (h.h - pill_h) / 2;
    let mut pills = Vec::with_capacity(n);
    for w in widths {
        pills.push(Rect::new(x, y, w, pill_h));
        x += w + gap;
    }
    HeaderLayout {
        logo,
        title_x: show_title.then_some(title_x),
        skip,
        pills,
        labels,
        pad_x,
    }
}

/// Footer inputs, measured at the current scale. Each `(full, compact)` pair is a label width.
#[derive(Debug, Clone)]
pub struct FooterSpec {
    pub footer: Rect,
    /// On a step page (plan link, Back and Skip are shown); else only the toggle and Next.
    pub on_step: bool,
    /// "What Finish will do..." / "Plan...".
    pub plan_w: (i32, i32),
    /// "Show on next sign-in" / "Next sign-in" (the switch itself is added here).
    pub toggle_w: (i32, i32),
    /// "Skip this step" / "Skip".
    pub skip_w: (i32, i32),
    /// The Next / Finish / Get started label (never shortened).
    pub next_w: i32,
    /// "Back".
    pub back_w: i32,
}

#[derive(Debug, Clone)]
pub struct FooterLayout {
    /// Shortened labels in use ("Plan...", "Next sign-in", "Skip").
    pub compact: bool,
    /// The toggle shows only its switch (its label did not fit).
    pub toggle_label: bool,
    pub plan: Option<Rect>,
    pub toggle: Rect,
    pub back: Option<Rect>,
    pub skip: Option<Rect>,
    pub next: Rect,
}

/// Lay the footer out: plan link and the "Show on next sign-in" toggle on the left, Back, Skip
/// this step and Next / Finish on the right. Labels shorten (and finally the toggle drops its
/// text) before anything is allowed to touch, so the buttons never clip or overlap.
pub fn footer_layout(spec: &FooterSpec, s: f32) -> FooterLayout {
    let f = spec.footer;
    let edge = px(24.0, s);
    let btn_h = px(34.0, s);
    let btn_y = f.y + (f.h - btn_h) / 2;
    let btn_gap = px(10.0, s);
    let tog_h = px(26.0, s);
    let tog_y = f.y + (f.h - tog_h) / 2;
    let switch_w = px(48.0, s);
    let breathing = px(16.0, s);

    let mut last = None;
    for (compact, toggle_label) in [(false, true), (true, true), (true, false)] {
        let pick = |p: (i32, i32)| if compact { p.1 } else { p.0 };
        let mut right_x = f.right() - edge;
        let next_w = (spec.next_w + px(42.0, s)).max(px(if compact { 96.0 } else { 108.0 }, s));
        let next = Rect::new(right_x - next_w, btn_y, next_w, btn_h);
        right_x = next.x - btn_gap;
        let (mut skip, mut back) = (None, None);
        if spec.on_step {
            let skip_w = (pick(spec.skip_w) + px(34.0, s)).max(px(if compact { 72.0 } else { 114.0 }, s));
            let r = Rect::new(right_x - skip_w, btn_y, skip_w, btn_h);
            right_x = r.x - btn_gap;
            skip = Some(r);
            let back_w = (spec.back_w + px(34.0, s)).max(px(if compact { 78.0 } else { 96.0 }, s));
            let r = Rect::new(right_x - back_w, btn_y, back_w, btn_h);
            right_x = r.x;
            back = Some(r);
        }
        let mut left_x = f.x + edge;
        let mut plan = None;
        if spec.on_step {
            let pw = pick(spec.plan_w);
            let r = Rect::new(left_x, tog_y, pw, tog_h);
            left_x = r.right() + px(18.0, s);
            plan = Some(r);
        }
        let tw = if toggle_label { switch_w + pick(spec.toggle_w) } else { switch_w };
        let toggle = Rect::new(left_x, tog_y, tw, tog_h);
        let out = FooterLayout {
            compact,
            toggle_label,
            plan,
            toggle,
            back,
            skip,
            next,
        };
        if toggle.right() + breathing <= right_x {
            return out;
        }
        last = Some(out);
    }
    last.expect("at least one try")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Screens the wizard must fit on: (width, height, scale).
    pub(crate) const SCREENS: [(i32, i32, f32); 4] =
        [(1366, 768, 1.0), (1920, 1080, 1.25), (1280, 800, 1.0), (3840, 2160, 2.0)];

    fn overlaps(a: Rect, b: Rect) -> bool {
        a.intersect(b).is_some()
    }

    fn inside(inner: Rect, outer: Rect) -> bool {
        inner.x >= outer.x && inner.y >= outer.y && inner.right() <= outer.right() && inner.bottom() <= outer.bottom()
    }

    /// A deliberately generous text width (wider than the UI font) so the checks hold for any font.
    fn est(text: &str, pt: f32, s: f32) -> i32 {
        (text.chars().count() as f32 * pt * 0.72 * s).ceil() as i32
    }

    #[test]
    fn window_fits_the_usable_area_of_every_laptop_and_4k_screen() {
        for (w, h, s) in SCREENS {
            let mon = Rect::new(0, 0, w, h);
            let wa = Rect::new(0, 0, w, h - px(48.0, s)); // taskbar at the bottom
            // Standalone: never wider than monitor - 32, never taller than monitor - 96.
            for saved in [None, Some((-500, -500, 4000u32, 3000u32)), Some((w - 10, h - 10, 900, 640))] {
                let (x, y, ww, wh, min_w, min_h) = initial_window_rect(mon, wa, s, true, saved);
                let r = Rect::new(x, y, ww as i32, wh as i32);
                assert!(ww as i32 <= w - MONITOR_MARGIN_W, "{w}x{h}@{s} {saved:?}: width {ww}");
                assert!(wh as i32 <= h - MONITOR_MARGIN_H, "{w}x{h}@{s} {saved:?}: height {wh}");
                assert!(inside(r, wa), "{w}x{h}@{s} {saved:?}: {r:?} outside the work area {wa:?}");
                assert!(min_w <= ww && min_h <= wh, "the minimum size fits too");
            }
            // First sign-in leaves the desktop visible on both sides.
            let (x, y, ww, wh, min_w, min_h) = initial_window_rect(mon, wa, s, false, None);
            assert!(inside(Rect::new(x, y, ww as i32, wh as i32), wa));
            assert!(x > 0 && x == (wa.w - ww as i32) / 2);
            assert_eq!(y, (wa.h - wh as i32) / 2);
            assert!(min_w <= ww && min_h <= wh);
        }
    }

    #[test]
    fn window_opens_on_the_laptop_panel_not_across_every_monitor() {
        // Laptop panel at the left, a 4K screen to its right: one X screen 5206 wide.
        let laptop = Rect::new(0, 0, 1366, 768);
        let workarea = Rect::new(0, 0, 5206, 2112);
        let (x, y, w, h, _, _) = initial_window_rect(laptop, workarea, 1.0, false, None);
        assert_eq!((x, y, w, h), (223, 16, 920, 736));
        let (x, y, w, h, _, _) = initial_window_rect(laptop, workarea, 1.0, true, None);
        assert!(x >= 0 && x + w as i32 <= 1366 && y >= 0 && y + h as i32 <= 768);
        // A work area that misses this monitor entirely falls back to the monitor.
        let u = usable_area(laptop, Rect::new(2000, 0, 100, 100));
        assert_eq!((u.x, u.y, u.w, u.h), (0, 0, 1366, 768));
        // A tiny monitor: the minimum size gives way rather than spilling off the screen.
        let tiny = Rect::new(0, 0, 640, 480);
        let (x, y, w, h, min_w, min_h) = initial_window_rect(tiny, tiny, 2.0, true, None);
        assert!(x >= 0 && y >= 0 && w as i32 <= 640 - 32 && h as i32 <= 480 - 96);
        assert!(min_w <= w && min_h <= h);
    }

    fn header_spec(card_w: i32, s: f32, active: Option<usize>, skip: bool) -> HeaderSpec {
        let steps = ["Display & Power", "Look & Style", "Apps & Updates"];
        HeaderSpec {
            header: Rect::new(100, 40, card_w, px(54.0, s)),
            logo_w: px(18.0, s),
            title_w: est("Welcome to NFUA OS", 13.0, s),
            skip_text_w: skip.then(|| est("Skip setup", 11.5, s)),
            pills: steps
                .iter()
                .enumerate()
                .map(|(i, t)| (est(&format!("{}  {t}", i + 1), 11.5, s), est("\u{2713}", 11.5, s)))
                .collect(),
            active,
        }
    }

    fn check_header(spec: &HeaderSpec, s: f32, what: &str) -> HeaderLayout {
        let l = header_layout(spec, s);
        let h = spec.header;
        assert_eq!(l.pills.len(), spec.pills.len());
        for (i, p) in l.pills.iter().enumerate() {
            assert!(inside(*p, h), "{what}: pill {i} {p:?} leaves the header {h:?}");
            if let Some(sk) = l.skip {
                assert!(p.right() + px(8.0, s) <= sk.x, "{what}: pill {i} runs into Skip setup");
            }
            if let Some(tx) = l.title_x {
                assert!(p.x >= tx + spec.title_w + px(8.0, s), "{what}: pill {i} covers the title");
            }
            assert!(p.x >= l.logo.right(), "{what}: pill {i} covers the logo");
            for q in &l.pills[i + 1..] {
                assert!(!overlaps(*p, *q) && p.right() < q.x, "{what}: pills overlap");
            }
        }
        if let Some(sk) = l.skip {
            assert!(inside(sk, h), "{what}: Skip setup clipped");
        }
        l
    }

    #[test]
    fn header_pills_never_clip_or_overlap() {
        for (sw, sh, s) in SCREENS {
            let card = crate::ui::wizard_card_rect(sw, sh, s);
            for active in [Some(0), Some(1), Some(2), None] {
                let what = format!("{sw}x{sh}@{s} step {active:?}");
                let l = check_header(&header_spec(card.w, s, active, active.is_some()), s, &what);
                assert!(l.title_x.is_some(), "{what}: the title stays on a laptop panel");
                assert!(l.labels.iter().all(|x| *x == PillLabel::Full), "{what}: every step keeps its name");
            }
        }
        // The smallest standalone window still keeps everything apart (names may shorten).
        for s in [1.0, 1.25, 2.0] {
            let card_w = px(MIN_W - 40.0, s);
            check_header(&header_spec(card_w, s, Some(1), true), s, &format!("narrow@{s}"));
        }
    }

    fn footer_spec(card_w: i32, s: f32, on_step: bool, next: &str) -> FooterSpec {
        FooterSpec {
            footer: Rect::new(100, 600, card_w, px(56.0, s)),
            on_step,
            plan_w: (est("What Finish will do...", 11.5, s), est("Plan...", 11.5, s)),
            toggle_w: (est("Show on next sign-in", 12.0, s), est("Next sign-in", 12.0, s)),
            skip_w: (est("Skip this step", 12.0, s), est("Skip", 12.0, s)),
            next_w: est(next, 12.0, s),
            back_w: est("Back", 12.0, s),
        }
    }

    fn check_footer(spec: &FooterSpec, s: f32, what: &str) -> FooterLayout {
        let l = footer_layout(spec, s);
        let f = spec.footer;
        let mut all: Vec<Rect> = vec![l.toggle, l.next];
        all.extend(l.plan);
        all.extend(l.back);
        all.extend(l.skip);
        for (i, a) in all.iter().enumerate() {
            assert!(inside(*a, f), "{what}: {a:?} leaves the footer {f:?}");
            for b in &all[i + 1..] {
                assert!(!overlaps(*a, *b), "{what}: {a:?} overlaps {b:?}");
            }
        }
        let first_btn = l.back.unwrap_or(l.next);
        assert!(l.toggle.right() + px(16.0, s) <= first_btn.x, "{what}: no breathing room");
        assert_eq!(l.skip.is_some(), spec.on_step);
        l
    }

    #[test]
    fn footer_buttons_never_clip_or_overlap() {
        for (sw, sh, s) in SCREENS {
            let card = crate::ui::wizard_card_rect(sw, sh, s);
            for (on_step, next) in [(true, "Next"), (true, "Finish"), (true, "Close preview"), (false, "Get started")] {
                let what = format!("{sw}x{sh}@{s} {next}");
                let l = check_footer(&footer_spec(card.w, s, on_step, next), s, &what);
                assert!(!l.compact && l.toggle_label, "{what}: full labels on a laptop panel");
            }
        }
        for s in [1.0, 1.25, 2.0] {
            let card_w = px(MIN_W - 40.0, s);
            check_footer(&footer_spec(card_w, s, true, "Close preview"), s, &format!("narrow@{s}"));
        }
    }
}
