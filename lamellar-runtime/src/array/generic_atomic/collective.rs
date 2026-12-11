#![deny(unsafe_op_in_unsafe_fn)]

// The collective methods are shared with the other atomic array type; see collective/atomic_collectives.rs.
crate::array::collective::atomic_collectives::atomic_array_collectives!(GenericAtomicArray);
