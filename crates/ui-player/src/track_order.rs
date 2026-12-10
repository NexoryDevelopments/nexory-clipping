//! Muted-range interval helpers shared by the timeline editor.

/// Whether `range` lies entirely inside one muted range.
pub(crate) fn is_muted(mutes: &[[f64; 2]], [start, end]: [f64; 2]) -> bool {
    mutes.iter().any(|&[lo, hi]| lo <= start && hi >= end)
}

/// `mutes` with `range` muted (merging overlaps) or unmuted (splitting what covers it).
pub(crate) fn set_muted(mutes: &[[f64; 2]], [start, end]: [f64; 2], mute: bool) -> Vec<[f64; 2]> {
    if !mute {
        return mutes
            .iter()
            .flat_map(|&[lo, hi]| {
                if hi <= start || lo >= end {
                    return vec![[lo, hi]];
                }
                [
                    (lo < start).then_some([lo, start]),
                    (hi > end).then_some([end, hi]),
                ]
                .into_iter()
                .flatten()
                .collect()
            })
            .collect();
    }
    let mut sorted: Vec<[f64; 2]> = mutes.iter().copied().chain([[start, end]]).collect();
    sorted.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let mut combined: Vec<[f64; 2]> = Vec::new();
    for [lo, hi] in sorted {
        match combined.last_mut() {
            Some(last) if lo <= last[1] => last[1] = last[1].max(hi),
            _ => combined.push([lo, hi]),
        }
    }
    combined
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mute_and_unmute_a_middle_segment_independently_of_its_neighbors() {
        let muted = set_muted(&[], [1., 2.], true);
        assert!(is_muted(&muted, [1., 2.]));
        assert!(!is_muted(&muted, [0., 1.]));
        assert!(!is_muted(&muted, [2., 3.]));
        assert!(set_muted(&muted, [1., 2.], false).is_empty());
    }

    #[test]
    fn unmuting_part_of_a_previously_muted_range_leaves_both_sides_muted() {
        let muted = set_muted(&[[0., 1.], [2., 3.]], [1., 2.], true);
        assert_eq!(muted, [[0., 3.]]);
        assert_eq!(set_muted(&muted, [1., 2.], false), [[0., 1.], [2., 3.]]);
    }
}
