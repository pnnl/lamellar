//! Bounds check for requester-supplied per-PE element ranges, used by remote get handlers before any
//! pointer arithmetic on this PE's local array data.
#![deny(unsafe_code)]

/// Panics unless `offset..offset + num_elems` lies inside a local segment of `local_len` elements.
///
/// The sum is computed with checked addition so a huge `offset` cannot wrap past the check.
pub(crate) fn assert_local_range(offset: usize, num_elems: usize, local_len: usize) {
    let in_range = match offset.checked_add(num_elems) {
        Some(end) => end <= local_len,
        None => false,
    };
    assert!(
        in_range,
        "per-PE get out of bounds: offset {offset} + {num_elems} element(s) exceeds this PE's {local_len} local element(s)"
    );
}

#[cfg(test)]
mod tests {
    use super::assert_local_range;

    #[test]
    fn ranges_inside_the_local_segment_are_accepted() {
        assert_local_range(0, 0, 0);
        assert_local_range(0, 1, 1);
        assert_local_range(0, 8, 8);
        assert_local_range(7, 1, 8);
        assert_local_range(3, 5, 8);
        assert_local_range(8, 0, 8);
    }

    #[test]
    #[should_panic(expected = "offset 8 + 1 element(s) exceeds this PE's 8 local element(s)")]
    fn single_element_at_the_end_is_rejected() {
        assert_local_range(8, 1, 8);
    }

    #[test]
    #[should_panic(expected = "offset 3 + 6 element(s) exceeds this PE's 8 local element(s)")]
    fn range_running_past_the_end_is_rejected() {
        assert_local_range(3, 6, 8);
    }

    #[test]
    #[should_panic(expected = "per-PE get out of bounds")]
    fn wrapping_sum_is_rejected() {
        assert_local_range(usize::MAX, 2, 8);
    }

    #[test]
    #[should_panic(expected = "per-PE get out of bounds")]
    fn empty_local_segment_rejects_any_element() {
        assert_local_range(0, 1, 0);
    }
}
