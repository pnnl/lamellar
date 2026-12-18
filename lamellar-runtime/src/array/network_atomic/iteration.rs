// The iterator types and element operations are shared with NativeAtomicArray; see iterator/atomic_iteration.rs.
crate::array::iterator::atomic_iteration::atomic_array_iteration!(
    network_atomic,
    NetworkAtomicArray,
    NetworkAtomicType,
    NetworkAtomicDistIter,
    NetworkAtomicLocalIter,
    NetworkAtomicDistIterElement,
    indexed_local,
);
