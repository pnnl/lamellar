//! Shared projections under a LocalLock read or write guard, without intermediate mutable references.
#![deny(unsafe_op_in_unsafe_fn)]

/// Project a shared local range from an existing raw backing pointer.
///
/// # Safety
/// `base` must be non-null, aligned, and valid for `local_len` initialized `T` elements in one live allocation
/// (or an aligned non-null empty range). The allocation must outlive `'a`, and writes to the projected range must
/// be excluded for `'a`. The caller binds this lifetime to its backing owner and held read or write lock.
/// This helper does not establish or repair the backing allocator's pointer-provenance contract.
pub(super) unsafe fn shared_slice<'a, T>(
    base: *const T,
    local_len: usize,
    start: usize,
    end: usize,
) -> &'a [T] {
    assert!(
        start <= end && end <= local_len,
        "local data range out of bounds"
    );
    // SAFETY: the caller supplies one initialized allocation spanning local_len elements; the checked range
    // permits a one-past pointer only for an empty projection. No reference to any other element is constructed.
    let ptr = unsafe { base.add(start) };
    // SAFETY: the caller supplies validity, alignment, lifetime and no writes; the range above bounds this slice.
    unsafe { std::slice::from_raw_parts(ptr, end - start) }
}

#[cfg(test)]
mod tests {
    use super::shared_slice;
    use std::num::NonZeroU64;

    #[test]
    fn overlapping_shared_views_and_iterators_remain_live() {
        let data = [11u64, 22, 33, 44, 55, 66];
        let base = data.as_ptr();
        // SAFETY: live initialized data, shared access only, and all borrows end before data is dropped.
        let a = unsafe { shared_slice(base, data.len(), 1, 5) };
        let mut iter = a.iter();
        assert_eq!(iter.next(), Some(&22));
        let b = unsafe { shared_slice(base, data.len(), 2, 6) };
        assert_eq!(b, &[33, 44, 55, 66]);
        assert_eq!(iter.copied().collect::<Vec<_>>(), vec![33, 44, 55]);
        assert_eq!(a[1], b[0]);
    }

    #[test]
    fn aligned_nonzero_values_need_no_mutable_or_zeroed_view() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        #[repr(align(32))]
        struct Aligned(NonZeroU64);
        let data = [
            Aligned(NonZeroU64::new(7).unwrap()),
            Aligned(NonZeroU64::new(19).unwrap()),
        ];
        // SAFETY: both views borrow initialized aligned elements; no writes occur.
        let a = unsafe { shared_slice(data.as_ptr(), 2, 0, 2) };
        let b = unsafe { shared_slice(data.as_ptr(), 2, 1, 2) };
        assert_eq!(a[1], b[0]);
    }

    #[test]
    fn empty_end_and_no_local_elements_are_shared_empty_slices() {
        let data = [1u128, 2, 3];
        // SAFETY: initialized backing with an empty one-past projection; dangling is aligned/non-null and empty.
        assert!(unsafe { shared_slice(data.as_ptr(), 3, 3, 3) }.is_empty());
        let empty = std::ptr::NonNull::<u128>::dangling().as_ptr().cast_const();
        assert!(unsafe { shared_slice(empty, 0, 0, 0) }.is_empty());
    }

    #[test]
    #[should_panic(expected = "local data range out of bounds")]
    fn rejects_range_past_local_end() {
        let data = [1u64, 2];
        // SAFETY: the backing contract holds; the helper must reject the requested invalid range before deriving it.
        let _ = unsafe { shared_slice(data.as_ptr(), 2, 1, 3) };
    }

    #[test]
    #[should_panic(expected = "local data range out of bounds")]
    fn rejects_reversed_range() {
        let data = [1u64, 2];
        // SAFETY: same backing contract; invalid range must be rejected before pointer arithmetic.
        let _ = unsafe { shared_slice(data.as_ptr(), 2, 2, 1) };
    }
}
