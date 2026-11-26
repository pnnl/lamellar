//! Restore global order from completed cyclic get shards without exposing uninitialized elements.
#![deny(unsafe_code)]

/// Shards are in first-PE-appearance order for the requested range (already rotated by its starting PE).
/// Earlier shards have one more element when the range length is not a multiple of the participating PEs.
pub(crate) fn interleave<T: Copy>(shards: &[&[T]], len: usize) -> Vec<T> {
    let total = shards
        .iter()
        .try_fold(0usize, |sum, shard| sum.checked_add(shard.len()))
        .expect("cyclic get shard length overflow");
    assert_eq!(
        total, len,
        "cyclic get shards must cover the requested range"
    );
    let rounds = shards.iter().map(|shard| shard.len()).max().unwrap_or(0);
    let mut result = Vec::with_capacity(len);
    for round in 0..rounds {
        for shard in shards {
            if let Some(value) = shard.get(round) {
                result.push(*value);
            }
        }
    }
    debug_assert_eq!(result.len(), len);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    #[test]
    fn rotated_uneven_and_short_ranges_match_global_reference() {
        for pes in 1..=8 {
            for start in 0..2 * pes {
                for len in 0..=3 * pes + 1 {
                    let expected: Vec<_> = (start..start + len)
                        .map(|index| {
                            NonZeroU64::new(0x0102_0304_0506_0708u64 + index as u64).unwrap()
                        })
                        .collect();
                    let participants = len.min(pes);
                    let mut shards = vec![Vec::new(); participants];
                    for (offset, value) in expected.iter().copied().enumerate() {
                        shards[offset % pes].push(value);
                    }
                    let views: Vec<_> = shards.iter().map(Vec::as_slice).collect();
                    assert_eq!(interleave(&views, len), expected);
                }
            }
        }
    }

    #[test]
    fn full_rounds_and_empty_input_are_initialized_only() {
        assert_eq!(
            interleave(&[&[1u128, 4], &[2, 5], &[3, 6]], 6),
            vec![1, 2, 3, 4, 5, 6]
        );
        assert!(interleave::<u128>(&[], 0).is_empty());
        assert!(interleave(&[&[] as &[u128]], 0).is_empty());
    }

    #[test]
    #[should_panic(expected = "must cover the requested range")]
    fn missing_elements_are_rejected_before_returning_a_partial_result() {
        interleave(&[&[1u64, 2]], 3);
    }
}
