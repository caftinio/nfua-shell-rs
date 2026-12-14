//! Platform-neutral layout of the window's pill row (tested on any host).

/// Width the Input tab's left column gives the pills and the headline.
pub const HEADLINE_W: f32 = 580.0;
/// The second pill row's height.
pub const PILL_ROW_H: f32 = 26.0;
/// The Input tab's right column.
pub const COL_W: f32 = 320.0;
/// Two buttons side by side in the right column, 10 px apart (verified at design width in tests).
#[cfg(test)]
pub const HALF_W: f32 = (COL_W - 10.0) / 2.0;
/// The 20 s benchmark's status strip under its buttons: a bold and a regular 11 px line.
pub const STRIP_BOX_H: f32 = 40.0;
/// What a button label may not use of the button: 6 px padding each side plus 1 px rounding.
pub const BUTTON_PAD: f32 = 13.0;
/// What a strip line may not use of the strip: 8 px padding each side.
pub const STRIP_PAD: f32 = 16.0;
// The strip's second line (regular 11 px at +21) clears the 3 px progress bar at its bottom.
const _: () = assert!(21.0 + 11.0 * 1.15 <= STRIP_BOX_H - 4.0);

/// Logical top-left of the Input tab's three pills of widths `ws` (0 = not drawn) and how far
/// the content under them moves down: all on one row at y 96 when they fit in `max_w`, else the
/// third one alone on a second row.
pub fn pill_row(ws: [f32; 3], max_w: f32) -> ([(f32, f32); 3], f32) {
    let gap = |w: f32| if w > 0.0 { w + 8.0 } else { 0.0 };
    let x1 = 20.0 + gap(ws[0]);
    let x2 = x1 + gap(ws[1]);
    if ws[2] <= 0.0 || x2 + ws[2] <= 20.0 + max_w {
        ([(20.0, 96.0), (x1, 96.0), (x2, 96.0)], 0.0)
    } else {
        ([(20.0, 96.0), (x1, 96.0), (20.0, 96.0 + PILL_ROW_H)], PILL_ROW_H)
    }
}

/// Room the content keeps from the client's left and right edges.
pub const SIDE_MARGIN: f32 = 20.0;

/// The client size the window opens with: the preferred logical size at scale `s`, cut so the
/// whole window (client + its `frame` at this DPI) fits the monitor's `work` area. At 1280 px and
/// 200 % that is less than the one-column layout's width: the content fits itself to it
/// ([`fit_w`]), never the other way round.
pub fn initial_client(pref: (f32, f32), s: f32, work: (i32, i32), frame: (i32, i32)) -> (i32, i32) {
    let fit = |want: f32, room: i32| ((want * s).round() as i32).min(room).max(1);
    (fit(pref.0, work.0 - frame.0), fit(pref.1, work.1 - frame.1))
}

/// The smallest window (`min_client` logical + `frame`) Windows may track, never larger than
/// the work area (or the window could not fit on its own monitor).
pub fn min_track(min_client: (f32, f32), s: f32, work: (i32, i32), frame: (i32, i32)) -> (i32, i32) {
    let w = (min_client.0 * s).round() as i32 + frame.0;
    let h = (min_client.1 * s).round() as i32 + frame.1;
    (w.min(work.0.max(1)), h.min(work.1.max(1)))
}

/// The logical width the content is laid out in: the view, less the scroll bar when one shows.
pub fn content_w(view_lw: f32, bar_lw: f32, has_bar: bool) -> f32 {
    (if has_bar { view_lw - bar_lw } else { view_lw }).max(1.0)
}

/// A chart or column of design width `want` starting at `x`, cut to end `SIDE_MARGIN` before the
/// content's right edge.
pub fn fit_w(want: f32, x: f32, content_w: f32) -> f32 {
    want.min(content_w - SIDE_MARGIN - x).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_narrow_high_dpi_display_gets_a_window_that_fits_and_content_that_fits_the_window() {
        // 1280 px at 200 %: the old 92 % cap gave 588 logical px for a 620 px layout. Now the
        // window fills the work area (624 px) and still fits.
        let (cw, _) = initial_client((960.0, 680.0), 2.0, (1280, 680), (32, 78));
        assert_eq!(cw, 1248);
        // 1280 × 720 at 200 % with a 100 px taskbar on the side, a 2 × 16 + 2 × 39 px frame.
        let (work, frame) = ((1180, 680), (32, 78));
        let (cw, ch) = initial_client((960.0, 680.0), 2.0, work, frame);
        assert!(cw + frame.0 <= work.0 && ch + frame.1 <= work.1, "{cw}×{ch}");
        let view_lw = cw as f32 / 2.0;
        assert!(view_lw < 620.0, "narrower than the one-column design: {view_lw}");
        let lay = content_w(view_lw, 8.0, true);
        for (want, x) in [(HEADLINE_W, 20.0), (COL_W, 20.0)] {
            let w = fit_w(want, x, lay);
            assert!(x + w <= lay - SIDE_MARGIN + 0.01, "{want} at {x} in {lay}");
            assert!(w > 0.0);
        }
        // Wide enough: the design widths stay.
        assert_eq!(fit_w(HEADLINE_W, 20.0, 954.0), HEADLINE_W);
        assert_eq!(initial_client((960.0, 680.0), 1.0, (2560, 1400), (16, 39)), (960, 680));
        // The minimum window never asks for more than the work area.
        let (mw, _) = min_track((628.0, 360.0), 2.0, (1180, 680), frame);
        assert_eq!(mw, 1180);
        assert_eq!(min_track((628.0, 360.0), 1.0, (1920, 1040), (16, 39)), (644, 399));
    }

    #[test]
    fn the_accel_pill_goes_under_the_others_only_when_it_does_not_fit() {
        // Arial-like widths of the widest Windows texts (bold 11 pt, + 16 px padding): one row in
        // English, and never past the column or over another pill in either language.
        let w = |t: &str| t.chars().count() as f32 * 7.0 + 16.0;
        for lang in ["en", "uk"] {
            let tr = |en: &'static str| crate::strings::tr(lang, en);
            for stack in ["Windows · Composited", "Windows · Flip Direct"] {
                for a in [
                    nfua_probe_core::accel::MouseAccelState::from_windows(false, 10),
                    nfua_probe_core::accel::MouseAccelState::from_windows(true, 10),
                    nfua_probe_core::accel::MouseAccelState::from_windows(false, 7),
                    nfua_probe_core::accel::MouseAccelState::unknown(),
                ] {
                    let pill = format!("{} · {}", tr("Accel"), a.text(lang));
                    let ws = [w(tr("Raw Input · QPC µs")), w(tr(stack)), w(&pill)];
                    let (at, dy) = pill_row(ws, HEADLINE_W);
                    for (i, ((x, y), wi)) in at.iter().zip(ws).enumerate() {
                        assert!(*x >= 20.0 && x + wi <= 20.0 + HEADLINE_W, "{lang} {pill}: pill {i}");
                        for ((x2, y2), w2) in at.iter().zip(ws).skip(i + 1) {
                            assert!(y != y2 || x + wi + 8.0 <= *x2 || x2 + w2 + 8.0 <= *x, "{lang} {pill}: overlap");
                        }
                    }
                    assert_eq!(dy > 0.0, at[2].1 > 96.0);
                    if lang == "en" {
                        assert_eq!(dy, 0.0, "{pill} fits on one row in English");
                    }
                }
            }
        }
        assert_eq!(pill_row([80.0, 280.0, 260.0], HEADLINE_W), ([(20.0, 96.0), (108.0, 96.0), (20.0, 122.0)], PILL_ROW_H));
        // Narrow HiDPI window wraps pill 2 even when it would fit in HEADLINE_W.
        assert_eq!(pill_row([150.0, 180.0, 190.0], 500.0), ([(20.0, 96.0), (178.0, 96.0), (20.0, 122.0)], PILL_ROW_H));
        assert_eq!(pill_row([150.0, 180.0, 190.0], HEADLINE_W), ([(20.0, 96.0), (178.0, 96.0), (366.0, 96.0)], 0.0));
    }

    /// Advance widths of a TrueType font (`cmap` format 4 + `hmtx`), enough to measure what GDI
    /// draws with the same font: each glyph's advance at `px` em is rounded to whole pixels.
    struct Ttf {
        upem: f32,
        map: std::collections::HashMap<char, u16>,
        adv: Vec<u16>,
    }

    impl Ttf {
        fn load(path: &str) -> Option<Self> {
            let d = std::fs::read(path).ok()?;
            let u16_at = |o: usize| u16::from_be_bytes([d[o], d[o + 1]]);
            let u32_at = |o: usize| u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]) as usize;
            let table = |tag: &[u8; 4]| (0..u16_at(4) as usize).map(|i| 12 + 16 * i).find(|&r| &d[r..r + 4] == tag).map(|r| u32_at(r + 8));
            let (head, hhea, hmtx, cmap) = (table(b"head")?, table(b"hhea")?, table(b"hmtx")?, table(b"cmap")?);
            let upem = f32::from(u16_at(head + 18));
            let n_metrics = u16_at(hhea + 34) as usize;
            let adv: Vec<u16> = (0..n_metrics).map(|i| u16_at(hmtx + 4 * i)).collect();
            let sub = (0..u16_at(cmap + 2) as usize)
                .map(|i| cmap + 4 + 8 * i)
                .find(|&r| u16_at(r) == 3 && u16_at(r + 2) == 1)
                .map(|r| cmap + u32_at(r + 4))?;
            let segs = u16_at(sub + 6) as usize / 2;
            let (ends, starts) = (sub + 14, sub + 16 + 2 * segs);
            let (deltas, ranges) = (starts + 2 * segs, starts + 4 * segs);
            let mut map = std::collections::HashMap::new();
            for i in 0..segs {
                let (start, end) = (u16_at(starts + 2 * i), u16_at(ends + 2 * i));
                let (delta, ro) = (u16_at(deltas + 2 * i), u16_at(ranges + 2 * i) as usize);
                for c in start..=end.min(0xfffe) {
                    let g = if ro == 0 {
                        c.wrapping_add(delta)
                    } else {
                        let at = ranges + 2 * i + ro + 2 * usize::from(c - start);
                        match u16_at(at) {
                            0 => 0,
                            g => g.wrapping_add(delta),
                        }
                    };
                    if let Some(ch) = char::from_u32(u32::from(c)) {
                        map.insert(ch, g);
                    }
                }
            }
            Some(Self { upem, map, adv })
        }

        /// Logical width of `t` at `size` logical px and scale `s`.
        fn width(&self, t: &str, size: f32, s: f32) -> f32 {
            let px = (size * s).round().max(1.0);
            let phys: f32 = t
                .chars()
                .map(|c| {
                    let g = usize::from(*self.map.get(&c).unwrap_or(&0));
                    let a = self.adv[g.min(self.adv.len() - 1)];
                    (f32::from(a) * px / self.upem).round()
                })
                .sum();
            phys / s
        }
    }

    const FONTS: &str = "/usr/share/fonts/truetype/msttcorefonts";

    #[test]
    fn the_20s_benchmark_buttons_and_strip_fit_in_both_languages_at_every_scale() {
        let (Some(reg), Some(bold)) = (Ttf::load(&format!("{FONTS}/Arial.ttf")), Ttf::load(&format!("{FONTS}/arialbd.ttf"))) else {
            panic!("Arial is needed for the fit test ({FONTS})");
        };
        // The parser reads real advances: Arial's `0` is 0.556 em, its Cyrillic `Ж` is wider than `Н`.
        assert_eq!(reg.width("0000", 18.0, 1.0), 40.0);
        assert!(bold.width("Ж", 100.0, 1.0) > bold.width("Н", 100.0, 1.0) && bold.width("Н", 100.0, 1.0) > 60.0);
        let mut worst: (f32, String) = (f32::MAX, String::new());
        for lang in ["en", "uk"] {
            let texts = nfua_probe_core::bench::fit_texts(lang);
            let labels = nfua_probe_core::bench::button_labels(lang);
            for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                // One extra physical pixel of headroom for hinting.
                let slack = 1.0 / s;
                for (t, is_bold) in &texts {
                    let w = if *is_bold { &bold } else { &reg }.width(t, 11.0, s) + slack;
                    let room = COL_W - STRIP_PAD;
                    assert!(w <= room, "{lang} @{s}: strip line {t:?} is {w:.1} > {room}");
                    if room - w < worst.0 {
                        worst = (room - w, format!("{lang} @{s} {t:?}"));
                    }
                }
                // Halved: the primary label next to `Live` (20s Benchmark / Run again) and `Live`.
                for t in [labels[0], labels[2], labels[3]] {
                    let w = reg.width(t, 12.0, s) + slack;
                    assert!(w <= HALF_W - BUTTON_PAD, "{lang} @{s}: button {t:?} is {w:.1}");
                }
                let w = reg.width(labels[1], 12.0, s) + slack;
                assert!(w <= COL_W - BUTTON_PAD, "{lang} @{s}: button {:?} is {w:.1}", labels[1]);
            }
        }
        eprintln!("tightest strip line: {:.1} px to spare ({})", worst.0, worst.1);
    }
}
