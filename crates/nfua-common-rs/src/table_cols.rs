//! Responsive clamped table column width allocator.
//!
//! Allocates pixel widths across one primary flexible column and zero or more
//! optional trailing columns `(min_w, pref_w)`, dropping trailing columns cleanly
//! to `0` in reverse priority order whenever space is tight so columns and pills
//! never bleed across scrollbars or splitters.

/// Returns `true` when an allocated column width is visible (`w > 0`).
#[inline]
pub fn col_visible(w: i32) -> bool {
    w > 0
}

/// Allocate pixel widths for `[primary, trailing...]` into `out`.
///
/// Guarantees:
/// - `out.len()` elements are initialized (`0` if `avail_w <= 0`).
/// - When `avail_w >= 0`, the sum of allocated widths is `<= avail_w`.
/// - Trailing columns drop cleanly to `0` in reverse priority order (`trailing.len()-1`
///   down to `0`) whenever `avail_w < primary_min_w + sum(kept min_w)`.
/// - On ultra-narrow panes (`avail_w < primary_min_w`), all trailing columns are `0`
///   and the primary column is clamped to `avail_w.max(0)`.
pub fn allocate_table_cols_into(
    avail_w: i32,
    primary_min_w: i32,
    trailing: &[(i32, i32)],
    out: &mut [i32],
) {
    out.fill(0);
    if out.is_empty() || avail_w <= 0 {
        return;
    }

    let avail = i64::from(avail_w);
    let p_min = i64::from(primary_min_w.max(0));
    let n_trail = trailing.len().min(out.len() - 1);

    if avail < p_min {
        out[0] = avail_w;
        return;
    }

    let budget = avail - p_min;
    let mut min_sum: i64 = trailing[..n_trail]
        .iter()
        .map(|&(min_w, _)| i64::from(min_w.max(0)))
        .sum();
    let mut kept = n_trail;
    while kept > 0 && min_sum > budget {
        kept -= 1;
        min_sum -= i64::from(trailing[kept].0.max(0));
    }

    let mut slack = budget - min_sum;
    for i in 0..kept {
        let t_min = i64::from(trailing[i].0.max(0));
        let t_pref = i64::from(trailing[i].1.max(0)).max(t_min);
        let grow = (t_pref - t_min).min(slack);
        out[1 + i] = (t_min + grow) as i32;
        slack -= grow;
    }

    out[0] = (p_min + slack) as i32;
}

/// Allocate pixel widths for `[primary, trailing...]` as a `Vec<i32>` of length `1 + trailing.len()`.
///
/// See [`allocate_table_cols_into`] for exact clamping and drop-order guarantees.
#[must_use]
pub fn allocate_table_cols(
    avail_w: i32,
    primary_min_w: i32,
    trailing: &[(i32, i32)],
) -> Vec<i32> {
    let mut out = vec![0; 1 + trailing.len()];
    allocate_table_cols_into(avail_w, primary_min_w, trailing, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_pane_gives_trailing_preferred_and_primary_absorbs_remainder() {
        let cols = allocate_table_cols(600, 150, &[(60, 100), (50, 90), (40, 80)]);
        assert_eq!(cols, vec![330, 100, 90, 80]);
        assert!(cols.iter().all(|&w| col_visible(w)));
        assert!(cols.iter().sum::<i32>() <= 600);
    }

    #[test]
    fn tight_pane_drops_trailing_columns_in_reverse_priority_order() {
        let trailing = [(60, 100), (50, 90), (40, 80)];
        // All three mins fit: 150 + 60 + 50 + 40 = 300; slack=20 goes to first trailing col.
        let fit_all = allocate_table_cols(320, 150, &trailing);
        assert_eq!(fit_all, vec![150, 80, 50, 40]);
        assert_eq!(fit_all.iter().sum::<i32>(), 320);

        // 299 < 300 -> last trailing col drops strictly to 0; slack=39 expands col 1 up to 99.
        let drop_one = allocate_table_cols(299, 150, &trailing);
        assert_eq!(drop_one, vec![150, 99, 50, 0]);
        assert!(!col_visible(drop_one[3]));
        assert!(col_visible(drop_one[2]));
        assert_eq!(drop_one.iter().sum::<i32>(), 299);

        // 250 < 150+60+50 -> second trailing col also drops to 0; col 1 caps at pref 100, primary gets 150.
        let drop_two = allocate_table_cols(250, 150, &trailing);
        assert_eq!(drop_two, vec![150, 100, 0, 0]);
        assert!(!col_visible(drop_two[2]));
        assert!(!col_visible(drop_two[3]));
        assert_eq!(drop_two.iter().sum::<i32>(), 250);

        // 200 < 150+60 -> all trailing cols drop to 0; primary gets all 200.
        let drop_all = allocate_table_cols(200, 150, &trailing);
        assert_eq!(drop_all, vec![200, 0, 0, 0]);
        assert_eq!(drop_all.iter().sum::<i32>(), 200);
    }

    #[test]
    fn ultra_narrow_and_zero_width_panes_never_exceed_avail() {
        let trailing = [(60, 100), (50, 90)];
        // avail_w < primary_min_w
        let narrow = allocate_table_cols(45, 150, &trailing);
        assert_eq!(narrow, vec![45, 0, 0]);
        assert!(narrow.iter().sum::<i32>() <= 45);

        // 0-width and negative-width panes
        let zero = allocate_table_cols(0, 150, &trailing);
        assert_eq!(zero, vec![0, 0, 0]);
        assert!(!col_visible(zero[0]));

        let neg = allocate_table_cols(-20, 150, &trailing);
        assert_eq!(neg, vec![0, 0, 0]);
    }
}
