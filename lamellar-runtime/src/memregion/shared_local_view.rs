//! Raw local subregion views. Never borrow the complete allocation to select a smaller window.
#![deny(unsafe_op_in_unsafe_fn)]

/// A checked pointer/length pair; validity and aliasing are established only by the unsafe view constructors.
pub(super) struct LocalView<T> {
    ptr: *mut T,
    len: usize,
}

impl<T> LocalView<T> {
    /// Check numeric/layout invariants without accessing memory or creating any references to it.
    pub(super) fn new(base: *mut T, bytes: usize, offset: usize, requested: usize) -> Self {
        let size = std::mem::size_of::<T>();
        assert!(
            size != 0,
            "zero-sized memory region elements are unsupported"
        );
        assert!(
            bytes <= isize::MAX as usize,
            "memory region exceeds slice address range"
        );
        assert!(
            bytes.is_multiple_of(size),
            "memory region size does not match element layout"
        );
        let available = bytes / size;
        assert!(
            offset <= available,
            "subregion offset exceeds local allocation"
        );
        let len = requested.min(available - offset);
        let byte_offset = offset.checked_mul(size).expect("subregion offset overflow");
        let byte_len = len.checked_mul(size).expect("subregion length overflow");
        assert!(
            byte_offset
                .checked_add(byte_len)
                .is_some_and(|end| end <= bytes)
        );
        assert!(
            !base.is_null(),
            "local memory region pointer must be non-null"
        );
        assert!(
            base.is_aligned(),
            "local memory region pointer is misaligned"
        );
        // Raw arithmetic preserves provenance and creates no borrow, including for an empty one-past view.
        let ptr = base.wrapping_add(offset);
        Self { ptr, len }
    }

    /// # Safety
    /// The selected pointer range must belong to one live allocation and contain initialized valid T values.
    /// The caller must bind the returned lifetime to the allocation owner and prevent writes during that lifetime.
    pub(super) unsafe fn as_slice<'a>(&self) -> &'a [T] {
        // SAFETY: layout/bounds are checked by new; the caller supplies allocation validity, lifetime and no writes.
        unsafe { std::slice::from_raw_parts(self.ptr.cast_const(), self.len) }
    }

    /// # Safety
    /// The selected range must be live and contain initialized valid T values; the returned lifetime must not
    /// outlive its allocation. No overlapping references or other accesses may exist during that lifetime.
    pub(super) unsafe fn as_mut_slice<'a>(&self) -> &'a mut [T] {
        // SAFETY: layout/bounds are checked by new; the caller supplies lifetime, validity and exclusive access.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_shared_views_preserve_read_only_borrows() {
        let data = [11u64, 22, 33, 44];
        let ptr = data.as_ptr().cast_mut();
        let first = LocalView::new(ptr, std::mem::size_of_val(&data), 0, 4);
        let second = LocalView::new(ptr, std::mem::size_of_val(&data), 1, 2);
        // SAFETY: actual live initialized array, shared reads only; lifetime stays within data's scope.
        let a = unsafe { first.as_slice() };
        let b = unsafe { second.as_slice() };
        assert_eq!(a, &[11, 22, 33, 44]);
        assert_eq!(b, &[22, 33]);
        assert_eq!(a[1], b[0]);
    }

    #[test]
    fn disjoint_mutable_views_do_not_borrow_other_elements() {
        let mut data = [0u64; 8];
        let ptr = data.as_mut_ptr();
        let left = LocalView::new(ptr, std::mem::size_of_val(&data), 1, 2);
        let right = LocalView::new(ptr, std::mem::size_of_val(&data), 5, 2);
        // SAFETY: both requested ranges are initialized, live and disjoint; no whole-array access until they end.
        let a = unsafe { left.as_mut_slice() };
        let b = unsafe { right.as_mut_slice() };
        a.copy_from_slice(&[1, 2]);
        b.copy_from_slice(&[5, 6]);
        a[1] += b[0];
        assert_eq!(a, &[1, 7]);
        assert_eq!(b, &[5, 6]);
        assert_eq!(data, [0, 1, 7, 0, 0, 5, 6, 0]);
    }

    #[test]
    fn empty_end_offset_and_truncated_views_match_existing_bounds() {
        let mut data = [1u32, 2, 3, 4];
        let ptr = data.as_mut_ptr();
        let end = LocalView::new(ptr, 16, 4, 0);
        let short = LocalView::new(ptr, 16, 3, 9);
        // SAFETY: end is a non-null aligned one-past empty range; short is the final initialized element.
        assert!(unsafe { end.as_slice() }.is_empty());
        assert!(unsafe { end.as_mut_slice() }.is_empty());
        assert_eq!(unsafe { short.as_slice() }, &[4]);
        let empty = LocalView::new(std::ptr::NonNull::<u32>::dangling().as_ptr(), 0, 0, 0);
        // SAFETY: aligned non-null empty slice does not access any allocation.
        assert!(unsafe { empty.as_slice() }.is_empty());
    }

    #[test]
    #[should_panic(expected = "subregion offset exceeds")]
    fn rejects_offset_past_end() {
        let mut data = [0u32; 4];
        LocalView::new(data.as_mut_ptr(), 16, 5, 0);
    }

    #[test]
    #[should_panic(expected = "exceeds slice address range")]
    fn rejects_oversized_slice_extent() {
        LocalView::new(
            std::ptr::NonNull::<u8>::dangling().as_ptr(),
            usize::MAX,
            0,
            0,
        );
    }

    #[test]
    #[should_panic(expected = "must be non-null")]
    fn rejects_null_even_for_empty() {
        LocalView::<u64>::new(std::ptr::null_mut(), 0, 0, 0);
    }

    #[test]
    #[should_panic(expected = "is misaligned")]
    fn rejects_misaligned_even_for_empty() {
        let mut data = [0u64; 2];
        let ptr = data.as_mut_ptr().cast::<u8>().wrapping_add(1).cast::<u64>();
        LocalView::new(ptr, 0, 0, 0);
    }
}
