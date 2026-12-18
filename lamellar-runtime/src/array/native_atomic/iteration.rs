// The iterator types and element operations are shared with NetworkAtomicArray; see iterator/atomic_iteration.rs.
crate::array::iterator::atomic_iteration::atomic_array_iteration!(
    native_atomic,
    NativeAtomicArray,
    NativeAtomicType,
    NativeAtomicDistIter,
    NativeAtomicLocalIter,
    NativeAtomicDistIterElement
);
