//! Guard for per-PE calls on sub-array handles.
//!
//! The per-PE entry points (`get_pe`, `put_pe`, their buffer forms and `put_all*`) take an offset into a PE's
//! local segment. For a handle that is a window over part of an array that offset has no single agreed
//! meaning, so those calls are rejected at the call site instead of addressing different elements on
//! different array types.
#![deny(unsafe_code)]

/// True if a handle whose window starts at `offset` and spans `size` elements does not cover the whole
/// array of `logical_len` elements (the length the array was created with).
pub(crate) fn is_partial_window(offset: usize, size: usize, logical_len: usize) -> bool {
    offset != 0 || size != logical_len
}

/// Panics, naming `call`, if the window is a partial sub-array. The panic location is the caller's.
#[track_caller]
pub(crate) fn reject_per_pe_call(call: &str, offset: usize, size: usize, logical_len: usize) {
    if is_partial_window(offset, size, logical_len) {
        panic!(
            "{call} is not supported on a sub-array: per-PE offsets are only defined for a whole array. \
             Call it on the parent array instead (this handle covers elements {offset}..{} of {logical_len}).",
            offset.saturating_add(size)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_arrays_and_full_range_windows_are_not_partial() {
        assert!(!is_partial_window(0, 32, 32));
        // a root array shorter than the PE count: window 0..3 over padded storage, created with length 3
        assert!(!is_partial_window(0, 3, 3));
        assert!(!is_partial_window(0, 0, 0));
        reject_per_pe_call("Array::get_pe", 0, 32, 32);
    }

    #[test]
    fn any_window_that_is_shorter_or_shifted_is_partial() {
        assert!(is_partial_window(5, 18, 32));
        assert!(is_partial_window(0, 31, 32));
        assert!(is_partial_window(1, 31, 32));
        assert!(is_partial_window(0, 2, 4));
        assert!(is_partial_window(31, 1, 32));
    }

    #[test]
    #[should_panic(expected = "AtomicArray::put_pe is not supported on a sub-array")]
    fn partial_window_is_rejected_with_the_call_name() {
        reject_per_pe_call("AtomicArray::put_pe", 5, 18, 32);
    }

    #[test]
    #[should_panic(expected = "covers elements 0..2 of 4")]
    fn prefix_window_is_rejected_and_reports_its_extent() {
        reject_per_pe_call("UnsafeArray::get_pe", 0, 2, 4);
    }
}
