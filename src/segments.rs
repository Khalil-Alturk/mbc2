//! Pure time-range maths: flagged seconds in, ranges to cut out.

/// `[start, end)` in seconds.
pub type Range = (f64, f64);

/// `HH:MM:SS.mmm`
pub fn hms(t: f64) -> String {
    let ms = (t.max(0.0) * 1000.0).round() as u64;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// Sort ranges and join the ones that overlap or sit within `gap` seconds.
pub fn merge_ranges(ranges: &[Range], gap: f64) -> Vec<Range> {
    let mut sorted = ranges.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut out: Vec<Range> = Vec::new();
    for (start, end) in sorted {
        match out.last_mut() {
            Some(last) if start <= last.1 + gap => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out
}

/// Turn a run of flagged seconds `[start, end)` into the time range to cut.
///
/// Frames are sampled every `step` seconds, so the content first appeared somewhere in
/// the `step` before `start` and was last seen at `end - step`. If a shot change lies
/// just outside those samples (within `window`), cut exactly there; otherwise fall back
/// to `padding` seconds on that side.
pub fn cut_bounds(start: f64, end: f64, step: f64, padding: f64, shots: &[f64], window: f64) -> Range {
    let last_seen = end - step;
    let before = shots
        .iter()
        .copied()
        .filter(|t| *t >= start - window && *t <= start)
        .fold(f64::NAN, f64::max);
    let after = shots
        .iter()
        .copied()
        .filter(|t| *t > last_seen && *t <= end + window)
        .fold(f64::NAN, f64::min);
    (
        if before.is_nan() { start - padding } else { before },
        if after.is_nan() { end + padding } else { after },
    )
}

/// Flagged whole seconds -> final time ranges to cut.
pub fn build_segments(
    flagged_seconds: &[u32],
    duration: f64,
    padding: f64,
    merge_gap: f64,
    shots: &[f64],
    snap_window: f64,
    step: f64,
) -> Vec<Range> {
    let raw: Vec<Range> = flagged_seconds.iter().map(|s| (*s as f64, *s as f64 + 1.0)).collect();
    let ranges: Vec<Range> = merge_ranges(&raw, merge_gap)
        .into_iter()
        .map(|(a, b)| cut_bounds(a, b, step, padding, shots, snap_window))
        .map(|(a, b)| (a.max(0.0), b.min(duration)))
        .collect();
    merge_ranges(&ranges, 0.0)
        .into_iter()
        .filter(|(a, b)| b > a)
        .map(|(a, b)| (round3(a), round3(b)))
        .collect()
}

/// Complement of the cut ranges inside `[0, duration]`.
pub fn keep_ranges(cut: &[Range], duration: f64) -> Vec<Range> {
    let mut keep = Vec::new();
    let mut pos = 0.0;
    for (start, end) in merge_ranges(cut, 0.0) {
        if start > pos {
            keep.push((pos, start));
        }
        pos = f64::max(pos, end);
    }
    if pos < duration {
        keep.push((pos, duration));
    }
    keep
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_time() {
        assert_eq!(hms(0.0), "00:00:00.000");
        assert_eq!(hms(3723.5), "01:02:03.500");
    }

    #[test]
    fn merge_joins_overlaps_and_small_gaps() {
        assert_eq!(merge_ranges(&[(5.0, 6.0), (1.0, 2.0), (2.0, 3.0)], 0.0), vec![(1.0, 3.0), (5.0, 6.0)]);
        assert_eq!(merge_ranges(&[(1.0, 2.0), (3.0, 4.0)], 1.0), vec![(1.0, 4.0)]);
        assert_eq!(merge_ranges(&[(1.0, 2.0), (3.5, 4.0)], 1.0), vec![(1.0, 2.0), (3.5, 4.0)]);
    }

    #[test]
    fn bounds_fall_back_to_padding_without_a_nearby_shot_change() {
        assert_eq!(cut_bounds(10.0, 12.0, 0.5, 0.5, &[], 1.5), (9.5, 12.5));
        assert_eq!(cut_bounds(10.0, 12.0, 0.5, 0.5, &[5.0, 20.0], 1.5), (9.5, 12.5));
    }

    #[test]
    fn bounds_use_the_shot_changes_around_the_flagged_samples() {
        // content seen at 10.0 .. 11.5; the shot starts at 9.2 and ends at 11.9
        assert_eq!(cut_bounds(10.0, 12.0, 0.5, 0.5, &[9.2, 11.9, 12.4], 1.5), (9.2, 11.9));
        // a shot change at or before the last sample (11.5) cannot be the end
        assert_eq!(cut_bounds(10.0, 12.0, 0.5, 0.5, &[11.5], 1.5), (9.5, 12.5));
    }

    #[test]
    fn build_pads_clamps_and_merges() {
        assert_eq!(
            build_segments(&[0, 1, 5, 99], 100.0, 0.5, 1.5, &[], 0.0, 0.5),
            vec![(0.0, 2.5), (4.5, 6.5), (98.5, 100.0)]
        );
        assert_eq!(build_segments(&[3, 5], 100.0, 0.5, 1.5, &[], 0.0, 0.5), vec![(2.5, 6.5)]);
        assert!(build_segments(&[], 100.0, 0.5, 1.5, &[], 0.0, 0.5).is_empty());
    }

    #[test]
    fn build_snaps_to_shots() {
        assert_eq!(build_segments(&[10, 11], 100.0, 0.5, 1.5, &[8.9, 12.9], 1.5, 0.5), vec![(8.9, 12.9)]);
    }

    #[test]
    fn keep_is_the_complement() {
        assert_eq!(keep_ranges(&[(2.0, 4.0), (8.0, 10.0)], 10.0), vec![(0.0, 2.0), (4.0, 8.0)]);
        assert_eq!(keep_ranges(&[], 10.0), vec![(0.0, 10.0)]);
        assert!(keep_ranges(&[(0.0, 10.0)], 10.0).is_empty());
    }
}
