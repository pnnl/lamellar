#![deny(unsafe_op_in_unsafe_fn)]
use crate::AmHandle;
use crate::active_messaging::LamellarArcAm;
use crate::array::native_atomic::operations::{DirectOp, is_native_atomic_type};
use crate::array::operations::handle::*;
use crate::array::operations::*;
use crate::array::scalar_impls::{
    PackedIdxVal, PackedIndicies, ScalarMultiIdxMultiValAm, ScalarMultiIdxMultiValAmReturn,
    ScalarMultiIdxSingleValAm, ScalarMultiIdxSingleValAmReturn, ScalarSingleIdxMultiValAm,
    ScalarSingleIdxMultiValAmReturn, ScalarSingleOpAmReturn, ScalarValBuf,
};
use crate::array::r#unsafe::UnsafeArray;
use crate::array::{AmDist, Dist, LamellarArray, LamellarByteArray, ScalarType};
use crate::env_var::{IndexType, config};
use crate::lamellae::AtomicOp;
use crate::memregion::OneSidedMemoryRegion;
use core::panic;
use parking_lot::Mutex;
use std::any::TypeId;
use std::collections::{HashMap, VecDeque};
use std::mem::MaybeUninit;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

type MultiValMultiIdxFn = fn(LamellarByteArray, ArrayOpCmd<Vec<u8>>, Vec<u8>, u8) -> LamellarArcAm;
type SingleValMultiIdxFn =
    fn(LamellarByteArray, ArrayOpCmd<Vec<u8>>, Vec<u8>, Vec<u8>, u8) -> LamellarArcAm;
type MultiValSingleIdxFn =
    fn(LamellarByteArray, ArrayOpCmd<Vec<u8>>, Vec<u8>, usize) -> LamellarArcAm;

pub(crate) static MULTI_VAL_MULTI_IDX_OPS: LazyLock<
    HashMap<(TypeId, TypeId, BatchReturnType), MultiValMultiIdxFn>,
> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for op in crate::inventory::iter::<multi_val_multi_idx_ops> {
        // println!("{:?} {:?} {:?} -- {:?} ",op.id, op.batch_type, op.op,(op.id)(op.batch_type));
        // println!("{:?}",);
        map.insert((op.id)(op.batch_type), op.op);
    }
    map
});
pub(crate) static SINGLE_VAL_MULTI_IDX_OPS: LazyLock<
    HashMap<(TypeId, TypeId, BatchReturnType), SingleValMultiIdxFn>,
> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for op in crate::inventory::iter::<single_val_multi_idx_ops> {
        // println!("{:?}",op.id.clone());
        map.insert((op.id)(op.batch_type), op.op);
    }
    map
});
pub(crate) static MULTI_VAL_SINGLE_IDX_OPS: LazyLock<
    HashMap<(TypeId, TypeId, BatchReturnType), MultiValSingleIdxFn>,
> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for op in crate::inventory::iter::<multi_val_single_idx_ops> {
        map.insert((op.id)(op.batch_type), op.op);
    }
    map
});

// #[derive(Debug, Copy, Clone)]
// enum IndexSize {
//     U8,
//     U16,
//     U32,
//     U64,
//     Usize,
// }

// impl From<usize> for IndexSize {
//     fn from(size: usize) -> Self {
//         match config().array_index_size {
//             IndexType::Dynamic => {
//                 if size <= u8::MAX as usize {
//                     IndexSize::U8
//                 } else if size <= u16::MAX as usize {
//                     IndexSize::U16
//                 } else if size <= u32::MAX as usize {
//                     IndexSize::U32
//                 } else if size <= u64::MAX as usize {
//                     IndexSize::U64
//                 } else {
//                     IndexSize::Usize
//                 }
//             }
//             IndexType::Static => IndexSize::Usize,
//         }
//     }
// }

// impl IndexSize {
//     fn len(&self) -> usize {
//         match self {
//             IndexSize::U8 => 1,
//             IndexSize::U16 => 2,
//             IndexSize::U32 => 4,
//             IndexSize::U64 => 8,
//             IndexSize::Usize => 8,
//         }
//     }
//     #[allow(dead_code)]
//     fn as_bytes(&self, val: &usize) -> &[u8] {
//         match self {
//             IndexSize::U8 => unsafe {
//                 std::slice::from_raw_parts(val as *const usize as *const u8, 1)
//             },
//             IndexSize::U16 => unsafe {
//                 std::slice::from_raw_parts(val as *const usize as *const u8, 2)
//             },
//             IndexSize::U32 => unsafe {
//                 std::slice::from_raw_parts(val as *const usize as *const u8, 4)
//             },
//             IndexSize::U64 => unsafe {
//                 std::slice::from_raw_parts(val as *const usize as *const u8, 8)
//             },
//             IndexSize::Usize => unsafe {
//                 std::slice::from_raw_parts(val as *const usize as *const u8, 8)
//             },
//         }
//     }

//     fn create_buf(&self, num_elems: usize) -> IndexBuf {
//         let num_bytes = num_elems * self.len();
//         match self {
//             IndexSize::U8 => {
//                 let mut vec = Vec::with_capacity(num_bytes);
//                 unsafe {
//                     vec.set_len(num_bytes);
//                 }
//                 IndexBuf::U8(0, vec)
//             }
//             IndexSize::U16 => {
//                 let mut vec = Vec::with_capacity(num_bytes);
//                 unsafe {
//                     vec.set_len(num_bytes);
//                 }
//                 IndexBuf::U16(0, vec)
//             }
//             IndexSize::U32 => {
//                 let mut vec = Vec::with_capacity(num_bytes);
//                 unsafe {
//                     vec.set_len(num_bytes);
//                 }
//                 IndexBuf::U32(0, vec)
//             }
//             IndexSize::U64 => {
//                 let mut vec = Vec::with_capacity(num_bytes);
//                 unsafe {
//                     vec.set_len(num_bytes);
//                 }
//                 IndexBuf::U64(0, vec)
//             }
//             IndexSize::Usize => {
//                 let mut vec = Vec::with_capacity(num_bytes);
//                 unsafe {
//                     vec.set_len(num_bytes);
//                 }
//                 IndexBuf::Usize(0, vec)
//             }
//         }
//     }
// }

// #[derive(Debug, Clone)]
// enum IndexBuf {
//     U8(usize, Vec<u8>),
//     U16(usize, Vec<u8>),
//     U32(usize, Vec<u8>),
//     U64(usize, Vec<u8>),
//     Usize(usize, Vec<u8>),
// }

// impl IndexBuf {
//     fn push(&mut self, val: usize) {
//         match self {
//             IndexBuf::U8(i, vec) => {
//                 let vec_ptr = vec.as_mut_ptr() as *mut u8;
//                 unsafe {
//                     std::ptr::write(vec_ptr.offset(*i as isize), val as u8);
//                 }
//                 *i += 1;
//             }
//             IndexBuf::U16(i, vec) => {
//                 let vec_ptr = vec.as_mut_ptr() as *mut u8 as *mut u16;
//                 unsafe {
//                     std::ptr::write(vec_ptr.offset(*i as isize), val as u16);
//                 }
//                 *i += 1;
//             }
//             IndexBuf::U32(i, vec) => {
//                 let vec_ptr = vec.as_mut_ptr() as *mut u8 as *mut u32;
//                 unsafe {
//                     std::ptr::write(vec_ptr.offset(*i as isize), val as u32);
//                 }
//                 *i += 1;
//             }
//             IndexBuf::U64(i, vec) => {
//                 let vec_ptr = vec.as_mut_ptr() as *mut u8 as *mut u64;
//                 unsafe {
//                     std::ptr::write(vec_ptr.offset(*i as isize), val as u64);
//                 }
//                 *i += 1;
//             }
//             IndexBuf::Usize(i, vec) => {
//                 let vec_ptr = vec.as_mut_ptr() as *mut u8 as *mut usize;
//                 unsafe {
//                     std::ptr::write(vec_ptr.offset(*i as isize), val as usize);
//                 }
//                 *i += 1;
//             }
//         }
//     }
//     fn len(&self) -> usize {
//         match self {
//             IndexBuf::U8(i, _) => *i,
//             IndexBuf::U16(i, _) => *i,
//             IndexBuf::U32(i, _) => *i,
//             IndexBuf::U64(i, _) => *i,
//             IndexBuf::Usize(i, _) => *i,
//         }
//     }
//     fn to_vec(self) -> Vec<u8> {
//         match self {
//             IndexBuf::U8(i, mut vec) => {
//                 unsafe {
//                     vec.set_len(i);
//                 }
//                 vec
//             }
//             IndexBuf::U16(i, mut vec) => {
//                 unsafe {
//                     vec.set_len(i * std::mem::size_of::<u16>());
//                 }
//                 vec
//             }
//             IndexBuf::U32(i, mut vec) => {
//                 unsafe {
//                     vec.set_len(i * std::mem::size_of::<u32>());
//                 }
//                 vec
//             }
//             IndexBuf::U64(i, mut vec) => {
//                 unsafe {
//                     vec.set_len(i * std::mem::size_of::<u64>());
//                 }
//                 vec
//             }
//             IndexBuf::Usize(i, mut vec) => {
//                 unsafe {
//                     vec.set_len(i * std::mem::size_of::<usize>());
//                 }
//                 vec
//             }
//         }
//     }
// }

type IdGen = fn(BatchReturnType) -> (TypeId, TypeId, BatchReturnType);
#[doc(hidden)]
#[expect(non_camel_case_types)]
pub struct multi_val_multi_idx_ops {
    pub id: IdGen,
    pub batch_type: BatchReturnType,
    pub op: MultiValMultiIdxFn,
}

#[doc(hidden)]
#[expect(non_camel_case_types)]
pub struct single_val_multi_idx_ops {
    pub id: IdGen,
    pub batch_type: BatchReturnType,
    pub op: SingleValMultiIdxFn,
}

#[doc(hidden)]
#[expect(non_camel_case_types)]
pub struct multi_val_single_idx_ops {
    pub id: IdGen,
    pub batch_type: BatchReturnType,
    pub op: MultiValSingleIdxFn,
}

crate::inventory::collect!(multi_val_multi_idx_ops);
crate::inventory::collect!(single_val_multi_idx_ops);
crate::inventory::collect!(multi_val_single_idx_ops);

impl<T: AmDist + Dist + 'static> UnsafeArray<T> {
    /// If the element at global `index` lives on the calling PE, return its rdma offset (== index into the local
    /// region). `UnsafeArray` promises no atomicity, so operations on our own elements are plain local read-modify-writes
    /// instead of a NIC loopback.
    fn local_offset_for(&self, index: usize) -> Option<usize> {
        match self.pe_and_rdma_offset_for_global_index(index) {
            Some((pe, offset)) if pe == self.inner.data.my_pe => Some(offset),
            _ => None,
        }
    }

    /// Replace the element at region `offset` with `f(old)` and return `old`.
    ///
    /// # Safety
    /// `offset` must be an element of this PE's local segment, and no other access to that element may be in flight.
    /// `UnsafeArray` promises no atomicity, so the caller (an operation on this PE's own element) takes that on.
    unsafe fn local_rmw(&self, offset: usize, f: impl FnOnce(T) -> T) -> T {
        // SAFETY: the caller guarantees `offset` is in this PE's segment and not concurrently accessed.
        let slot = &mut unsafe { self.mem_region.as_mut_slice() }[offset];
        let old = *slot;
        *slot = f(old);
        old
    }

    /// An already-complete unit-op handle.
    fn ready_op(&self) -> ArrayOpHandle<T> {
        ArrayOpHandle {
            array: self.clone().into(),
            state: OpState::Spawned,
        }
    }

    /// An already-complete fetch handle holding `val`.
    fn ready_fetch(&self, val: T) -> ArrayFetchOpHandle<T> {
        ArrayFetchOpHandle {
            array: self.clone().into(),
            state: FetchOpState::AmLaunched(self.team_rt().spawn(async move { vec![val] })),
        }
    }

    /// An already-complete compare-exchange handle holding `val`.
    fn ready_result(&self, val: Result<T, T>) -> ArrayResultOpHandle<T>
    where
        T: PartialEq,
    {
        ArrayResultOpHandle {
            array: self.clone().into(),
            state: ResultOpState::Launched(self.team_rt().spawn(async move { vec![val] })),
        }
    }
}

// Splits the index chunks at chunk `c`, index `o` in it: `indices` keeps the part before (the leading local run of a
// batch), and the part from there on is returned.
fn split_tail<'a>(
    indices: &mut Vec<OpInputEnum<'a, usize>>,
    c: usize,
    o: usize,
) -> Vec<OpInputEnum<'a, usize>> {
    let mut tail = indices.split_off(c);
    if o > 0 {
        let (head, rest) = match std::mem::replace(&mut tail[0], OpInputEnum::Vec(Vec::new())) {
            OpInputEnum::Slice(s) => (OpInputEnum::Slice(&s[..o]), OpInputEnum::Slice(&s[o..])),
            OpInputEnum::Vec(mut v) => {
                let rest = v.split_off(o);
                (OpInputEnum::Vec(v), OpInputEnum::Vec(rest))
            }
            // a `Val` has one index, so `o == 0`; the local-data kinds were converted to a `Vec` by the scan
            _ => unreachable!("only Slice and Vec chunks hold more than one index after the scan"),
        };
        indices.push(head);
        tail[0] = rest;
    }
    tail
}

// The indices of a chunk that is a `Val`, `Slice` or `Vec` (the scan converts the other kinds first).
fn chunk_indices<'b>(chunk: &'b OpInputEnum<'_, usize>) -> &'b [usize] {
    match chunk {
        OpInputEnum::Val(v) => std::slice::from_ref(v),
        OpInputEnum::Slice(s) => s,
        OpInputEnum::Vec(v) => v,
        _ => unreachable!("converted to a Vec by the scan"),
    }
}

impl<T: AmDist + Dist + 'static> UnsafeArray<T> {
    // Byte width of the packed local indices in a batch op AM (same rule as the `initiate_batch_*` fns).
    fn batch_index_size(&self) -> usize {
        let max_local_size = self.inner.max_num_elems_pe_bound();
        match config().array_index_size {
            IndexType::Dynamic => {
                let bits_needed = usize::BITS as usize - max_local_size.leading_zeros() as usize;
                bits_needed.div_ceil(8).next_power_of_two().min(8)
            }
            IndexType::Static => std::mem::size_of::<usize>(),
        }
    }

    // The operand bytes a software `Load` sends. The load ignores the operand, but every receiving AM still decodes
    // one `T` from these bytes.
    // - Built-in scalar types (ints, floats, bool and their `Option`s): zeroed bytes, built without creating or
    //   reading any `T`; all-zero is a valid value of each of those types.
    // - User `ArrayOps` types: the generated AMs read the operand as a `T`, and nothing in `Dist` says all-zero is
    //   a valid `T`, so the bytes of local element 0 are sent instead. That needs no concurrent writer of element 0.
    //   Every PE's allocation has at least one slot (`max(len, num_pes) / num_pes`, rounded up, filled at
    //   creation), so a PE with no elements reads that unused slot rather than panicking. The value-free fix (no
    //   operand in the derive's expansion or the AM payload for `Load`) is planned for 0.10.
    fn load_operand_bytes(&self) -> Vec<u8> {
        if ScalarType::get_type::<T>().is_some() {
            return vec![0u8; std::mem::size_of::<T>()];
        }
        // SAFETY: user `ArrayOps` types only (see above). One element is copied out by value; nothing enforces
        // that no PE is writing local element 0 at this moment (open until 0.10). The local allocation always has
        // at least one slot (see above).
        let local = unsafe { self.mem_region.as_slice() };
        let val: T = local[0];
        // SAFETY: `val` is a live `T`, so its `size_of::<T>()` bytes are readable and initialized; `T: Dist` is plain data.
        unsafe {
            std::slice::from_raw_parts((&raw const val).cast::<u8>(), std::mem::size_of::<T>())
        }
        .to_vec()
    }

    // `Load` of each index in `index`: `initiate_batch_fetch_op_2` with one (placeholder) operand, without the
    // caller having to supply a `T`.
    pub(crate) fn initiate_batch_load<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        byte_array: LamellarByteArray,
    ) -> ArrayFetchBatchOpHandle<T> {
        let (indices, i_len) = index.as_op_input();
        self.initiate_batch_load_inner(indices, i_len, byte_array)
    }

    // `batch_load` (LI-07): as `initiate_batch_load`, but on an UnsafeArray or a ReadOnlyArray the values of indices
    // stored on this PE are copied straight out of the local data instead of being sent to this PE as op AMs and read
    // back through a result region. Those two array kinds read their local elements without atomics or locks in the op
    // AM too, so the copy reads the same elements the same way; it only reads them at the call rather than when the AM
    // runs, which the handle's contract (the load happens some time before the handle completes) allows.
    // LI-07-PERF1 / LI07-COMBINE1: this PE's local index set (`LocalIndexSet`: a range for Block, a residue for Cyclic)
    // finds the leading run of local indices, checked in vectorizable blocks; it ends at the first index that is not
    // local (remote or out of bounds). The rest of the batch takes the op-AM path exactly as before, with its result
    // positions shifted past the run. When the run is at least one check block long, the rest's index tasks are
    // submitted first and the run is copied while they pack. A batch whose first index is not local takes the
    // unchanged AM path; an all-local batch returns a ready handle.
    // The other kinds (atomic and lock arrays) keep the AM path, which takes their atomics or locks.
    // Not used for the single-element `load`: its handle conversion expects one request in the batch handle.
    pub(crate) fn initiate_batch_load_local_fast<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        byte_array: LamellarByteArray,
    ) -> ArrayFetchBatchOpHandle<T> {
        let (mut indices, i_len) = index.as_op_input();
        if i_len > 0
            && matches!(
                byte_array,
                LamellarByteArray::UnsafeArray(_) | LamellarByteArray::ReadOnlyArray(_)
            )
        {
            let set = LocalIndexSet::new(&self.inner);
            match self.local_run_end(&mut indices, &set) {
                None => {
                    let vals = self.copy_local_run(&indices, &set, i_len);
                    return ArrayFetchBatchOpHandle::new_prefilled(
                        byte_array,
                        VecDeque::new(),
                        vals,
                        i_len,
                    );
                }
                Some((k, c, o)) if k > 0 => {
                    let tail = split_tail(&mut indices, c, o);
                    let operand = self.load_operand_bytes();
                    let (vals, mut reqs) = if k < LOCAL_CHECK_BLOCK {
                        // a short run: copying it costs less than the split's bookkeeping
                        let vals = self.copy_local_run(&indices, &set, i_len);
                        let reqs = self.one_val_bytes_multi_indices::<OneSidedMemoryRegion<u8>>(
                            byte_array.clone(),
                            &operand,
                            tail,
                            ArrayOpCmd::Load,
                            BatchReturnType::Vals,
                            self.batch_index_size(),
                        );
                        (vals, reqs)
                    } else {
                        let wait = self
                            .one_val_bytes_multi_indices_start::<OneSidedMemoryRegion<u8>>(
                                byte_array.clone(),
                                &operand,
                                tail,
                                ArrayOpCmd::Load,
                                BatchReturnType::Vals,
                                self.batch_index_size(),
                            );
                        let vals = self.copy_local_run(&indices, &set, i_len);
                        (vals, wait())
                    };
                    // the tail's result positions count from its first index, which is position `k` of the batch
                    for (_, pos) in reqs.iter_mut() {
                        for p in pos.iter_mut() {
                            *p += k;
                        }
                    }
                    return ArrayFetchBatchOpHandle::new_prefilled(byte_array, reqs, vals, i_len);
                }
                // the first index is not local: the whole batch takes the AM path, as before LI-07
                Some(_) => {}
            }
        }
        self.initiate_batch_load_inner(indices, i_len, byte_array)
    }

    // Where the leading run of local indices ends: `None` if every index is local, else (run length, chunk, index in
    // chunk) of the first index that is not. Index chunks given as an array's local data are copied into a `Vec`
    // first (the AM path copies them the same way, with `to_vec`, before it reads them), so the AM path sees the same
    // indices. Debug builds check the set against `pe_and_offset_for_global_index` on every index of the batch.
    fn local_run_end(
        &self,
        indices: &mut [OpInputEnum<'_, usize>],
        set: &LocalIndexSet,
    ) -> Option<(usize, usize, usize)> {
        let mut k = 0;
        for (c, chunk) in indices.iter_mut().enumerate() {
            if !matches!(
                chunk,
                OpInputEnum::Val(_) | OpInputEnum::Slice(_) | OpInputEnum::Vec(_)
            ) {
                let owned = std::mem::replace(chunk, OpInputEnum::Vec(Vec::new()));
                *chunk = OpInputEnum::Vec(owned.to_vec());
            }
            let idxs = chunk_indices(chunk);
            #[cfg(debug_assertions)]
            for &i in idxs {
                let want = match self.pe_and_offset_for_global_index(i) {
                    Some((pe, o)) if pe == self.inner.data.my_pe => Some(o),
                    _ => None,
                };
                debug_assert_eq!(set.local_offset(i), want, "LocalIndexSet {set:?} index {i}");
            }
            if let Some(o) = set.first_non_local(idxs) {
                return Some((k + o, c, o));
            }
            k += idxs.len();
        }
        None
    }

    // The values at `indices`, every one of which `local_run_end` found local, in a result vector of capacity
    // `i_len` (the whole batch).
    fn copy_local_run(
        &self,
        indices: &[OpInputEnum<'_, usize>],
        set: &LocalIndexSet,
        i_len: usize,
    ) -> Vec<MaybeUninit<T>> {
        // SAFETY: the same unsynchronized read of this PE's local elements that the op AM for an UnsafeArray or a
        // ReadOnlyArray does (`local_data().local_load`): for an UnsafeArray the caller of the unsafe `batch_load`
        // guarantees no conflicting writes, and a ReadOnlyArray is never written. The slice is dropped before return.
        let local = unsafe { self.local_data() };
        let mut vals: Vec<MaybeUninit<T>> = Vec::with_capacity(i_len);
        for chunk in indices {
            set.copy_local(chunk_indices(chunk), local, &mut vals);
        }
        vals
    }

    fn initiate_batch_load_inner(
        &self,
        indices: Vec<OpInputEnum<'_, usize>>,
        i_len: usize,
        byte_array: LamellarByteArray,
    ) -> ArrayFetchBatchOpHandle<T> {
        let op = ArrayOpCmd::Load;
        if let LamellarByteArray::NetworkAtomicArray(_) = &byte_array {
            crate::array::network_atomic::operations::check_network_atomic_cmd(self, &op);
        }
        if i_len == 1
            && let Some(elem) = self.direct_elem(&byte_array, indices[0].first())
        {
            // SAFETY: `direct_elem` only returns an element when `T` is a native-atomic integer type, for which all-zero
            // bytes are a valid value (a load does not read its operand).
            let operand: T = unsafe { std::mem::zeroed() };
            // SAFETY: `direct_elem` returns a live, aligned element of this native-atomic array, which the handle's
            // `byte_array` keeps alive.
            let op = unsafe { DirectOp::new(elem, op, operand) };
            return ArrayFetchBatchOpHandle::new_direct(byte_array, op);
        }
        if i_len == 1 && ScalarType::get_type::<T>().is_some() {
            let operand = self.load_operand_bytes();
            let req = self.single_op_inline(byte_array.clone(), &operand, indices[0].first(), op);
            return ArrayFetchBatchOpHandle::new_inline(byte_array, req);
        }
        let res: VecDeque<(AmHandle<OneSidedMemoryRegion<u8>>, Vec<usize>)> = if i_len == 0 {
            VecDeque::new()
        } else {
            let operand = self.load_operand_bytes();
            if i_len == 1 {
                self.single_val_bytes_single_index::<OneSidedMemoryRegion<u8>>(
                    byte_array.clone(),
                    &operand,
                    indices[0].first(),
                    op,
                    BatchReturnType::Vals,
                )
            } else {
                self.one_val_bytes_multi_indices::<OneSidedMemoryRegion<u8>>(
                    byte_array.clone(),
                    &operand,
                    indices,
                    op,
                    BatchReturnType::Vals,
                    self.batch_index_size(),
                )
            }
        };
        let len = if res.is_empty() { 0 } else { i_len };
        ArrayFetchBatchOpHandle::new_one_sided_memory_region(byte_array, res, len)
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn initiate_op(
        &self,
        val: T,
        index: usize,
        op: ArrayOpCmd<T>,
        byte_array: LamellarByteArray,
    ) -> ArrayOpHandle<T> {
        if let Some(elem) = self.direct_elem(&byte_array, index) {
            // SAFETY: `direct_elem` returns a live, aligned element of this native-atomic array, which the handle's
            // `array` keeps alive.
            let op = unsafe { DirectOp::new(elem, op, val) };
            return ArrayOpHandle {
                array: byte_array,
                state: OpState::Direct(Some(op)),
            };
        }
        let (am, _) = self
            .initiate_batch_op_inner(val, index, op, byte_array.clone())
            .pop_front()
            .unwrap();
        ArrayOpHandle {
            array: byte_array,
            state: OpState::Am(am),
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn initiate_batch_op<'a>(
        &self,
        val: impl OpInput<'a, T>,
        index: impl OpInput<'a, usize>,
        op: ArrayOpCmd<T>,
        byte_array: LamellarByteArray,
    ) -> ArrayBatchOpHandle {
        let res = self.initiate_batch_op_inner(val, index, op, byte_array.clone());
        ArrayBatchOpHandle {
            array: byte_array,
            state: BatchOpState::Reqs(res),
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn initiate_batch_op_inner<'a>(
        &self,
        val: impl OpInput<'a, T>,
        index: impl OpInput<'a, usize>,
        op: ArrayOpCmd<T>,
        byte_array: LamellarByteArray,
    ) -> VecDeque<(AmHandle<()>, Vec<usize>)> {
        if let LamellarByteArray::NetworkAtomicArray(_) = &byte_array {
            crate::array::network_atomic::operations::check_network_atomic_cmd(self, &op);
        }
        let (indices, i_len) = index.as_op_input();
        let (vals, v_len) = val.as_op_input();

        let max_local_size = self.inner.max_num_elems_pe_bound();
        // let index_size = IndexSize::from(max_local_size);
        let index_size = match config().array_index_size {
            IndexType::Dynamic => {
                let bits_needed = usize::BITS as usize - max_local_size.leading_zeros() as usize;
                bits_needed.div_ceil(8).next_power_of_two().min(8)
            }
            IndexType::Static => std::mem::size_of::<usize>(),
        };

        // if self.inner.data.team.my_pe() == 0 {
        //     println!("max_local_size: {:?} index_size: {:?}", max_local_size, index_size);
        // }

        if v_len == 1 && i_len == 1 {
            //one to one
            self.single_val_single_index::<()>(
                byte_array.clone(),
                vals[0].first(),
                indices[0].first(),
                op,
                BatchReturnType::None,
            )
        } else if v_len > 1 && i_len == 1 {
            //many vals one index
            self.multi_val_one_index::<()>(
                byte_array.clone(),
                vals,
                indices[0].first(),
                op,
                BatchReturnType::None,
                index_size,
            )
        } else if v_len == 1 && i_len > 1 {
            //one val many indices
            self.one_val_multi_indices::<()>(
                byte_array.clone(),
                vals[0].first(),
                indices,
                op,
                BatchReturnType::None,
                index_size,
            )
        } else if v_len > 1 && i_len > 1 {
            //many vals many indices
            self.multi_val_multi_index::<()>(
                byte_array.clone(),
                vals,
                indices,
                op,
                BatchReturnType::None,
                index_size,
            )
        } else {
            //no vals no indices
            VecDeque::new()
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn initiate_batch_fetch_op_2<'a>(
        &self,
        val: impl OpInput<'a, T>,
        index: impl OpInput<'a, usize>,
        op: ArrayOpCmd<T>,
        byte_array: LamellarByteArray,
    ) -> ArrayFetchBatchOpHandle<T> {
        if let LamellarByteArray::NetworkAtomicArray(_) = &byte_array {
            crate::array::network_atomic::operations::check_network_atomic_cmd(self, &op);
        }
        let (indices, i_len) = index.as_op_input();
        let (vals, v_len) = val.as_op_input();
        let max_local_size = self.inner.max_num_elems_pe_bound();
        // let index_size = IndexSize::from(max_local_size);
        let index_size = match config().array_index_size {
            IndexType::Dynamic => {
                let bits_needed = usize::BITS as usize - max_local_size.leading_zeros() as usize;
                bits_needed.div_ceil(8).next_power_of_two().min(8)
            }
            IndexType::Static => std::mem::size_of::<usize>(),
        };
        if v_len == 1
            && i_len == 1
            && let Some(elem) = self.direct_elem(&byte_array, indices[0].first())
        {
            // SAFETY: `direct_elem` returns a live, aligned element of this native-atomic array, which the handle's
            // `byte_array` keeps alive.
            let op = unsafe { DirectOp::new(elem, op, vals[0].first()) };
            return ArrayFetchBatchOpHandle::new_direct(byte_array, op);
        }
        if v_len == 1 && i_len == 1 && ScalarType::get_type::<T>().is_some() {
            let val = vals[0].first();
            // SAFETY: `val` is a live `T`, so its `size_of::<T>()` bytes are readable and initialized; `T: Dist` is plain data.
            let val_bytes = unsafe {
                std::slice::from_raw_parts((&raw const val).cast::<u8>(), std::mem::size_of::<T>())
            };
            let req = self.single_op_inline(byte_array.clone(), val_bytes, indices[0].first(), op);
            return ArrayFetchBatchOpHandle::new_inline(byte_array, req);
        }
        let res: VecDeque<(AmHandle<OneSidedMemoryRegion<u8>>, Vec<usize>)> =
            if v_len == 1 && i_len == 1 {
                //one to one
                self.single_val_single_index::<OneSidedMemoryRegion<u8>>(
                    byte_array.clone(),
                    vals[0].first(),
                    indices[0].first(),
                    op,
                    BatchReturnType::Vals,
                )
            } else if v_len > 1 && i_len == 1 {
                //many vals one index
                self.multi_val_one_index::<OneSidedMemoryRegion<u8>>(
                    byte_array.clone(),
                    vals,
                    indices[0].first(),
                    op,
                    BatchReturnType::Vals,
                    index_size,
                )
            } else if v_len == 1 && i_len > 1 {
                //one val many indices
                self.one_val_multi_indices::<OneSidedMemoryRegion<u8>>(
                    byte_array.clone(),
                    vals[0].first(),
                    indices,
                    op,
                    BatchReturnType::Vals,
                    index_size,
                )
            } else if v_len > 1 && i_len > 1 {
                //many vals many indices
                self.multi_val_multi_index::<OneSidedMemoryRegion<u8>>(
                    byte_array.clone(),
                    vals,
                    indices,
                    op,
                    BatchReturnType::Vals,
                    index_size,
                )
            } else {
                VecDeque::new()
            };
        if res.is_empty() {
            return ArrayFetchBatchOpHandle::new_one_sided_memory_region(byte_array, res, 0);
        }
        ArrayFetchBatchOpHandle::new_one_sided_memory_region(
            byte_array,
            res,
            std::cmp::max(i_len, v_len),
        )
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn initiate_batch_result_op_2<'a>(
        &self,
        val: impl OpInput<'a, T>,
        index: impl OpInput<'a, usize>,
        op: ArrayOpCmd<T>,
        byte_array: LamellarByteArray,
    ) -> ArrayResultBatchOpHandle<T> {
        if let LamellarByteArray::NetworkAtomicArray(_) = &byte_array {
            crate::array::network_atomic::operations::check_network_atomic_cmd(self, &op);
        }
        let (indices, i_len) = index.as_op_input();
        let (vals, v_len) = val.as_op_input();
        let max_local_size = self.inner.max_num_elems_pe_bound();
        // let index_size = IndexSize::from(max_local_size);
        let index_size = match config().array_index_size {
            IndexType::Dynamic => {
                let bits_needed = usize::BITS as usize - max_local_size.leading_zeros() as usize;
                bits_needed.div_ceil(8).next_power_of_two().min(8)
            }
            IndexType::Static => std::mem::size_of::<usize>(),
        };

        if v_len == 1
            && i_len == 1
            && let Some(elem) = self.direct_elem(&byte_array, indices[0].first())
        {
            // SAFETY: `direct_elem` returns a live, aligned element of this native-atomic array, which the handle's
            // `byte_array` keeps alive.
            let op = unsafe { DirectOp::new(elem, op, vals[0].first()) };
            return ArrayResultBatchOpHandle::new_direct(byte_array, op);
        }
        if v_len == 1 && i_len == 1 && ScalarType::get_type::<T>().is_some() {
            let val = vals[0].first();
            // SAFETY: `val` is a live `T`, so its `size_of::<T>()` bytes are readable and initialized; `T: Dist` is plain data.
            let val_bytes = unsafe {
                std::slice::from_raw_parts((&raw const val).cast::<u8>(), std::mem::size_of::<T>())
            };
            let req = self.single_op_inline(byte_array.clone(), val_bytes, indices[0].first(), op);
            return ArrayResultBatchOpHandle::new_inline(byte_array, req);
        }
        let res: VecDeque<(AmHandle<OneSidedMemoryRegion<u8>>, Vec<usize>)> =
            if v_len == 1 && i_len == 1 {
                //one to one
                self.single_val_single_index::<OneSidedMemoryRegion<u8>>(
                    byte_array.clone(),
                    vals[0].first(),
                    indices[0].first(),
                    op,
                    BatchReturnType::Result,
                )
            } else if v_len > 1 && i_len == 1 {
                //many vals one index
                self.multi_val_one_index::<OneSidedMemoryRegion<u8>>(
                    byte_array.clone(),
                    vals,
                    indices[0].first(),
                    op,
                    BatchReturnType::Result,
                    index_size,
                )
            } else if v_len == 1 && i_len > 1 {
                //one val many indices
                self.one_val_multi_indices::<OneSidedMemoryRegion<u8>>(
                    byte_array.clone(),
                    vals[0].first(),
                    indices,
                    op,
                    BatchReturnType::Result,
                    index_size,
                )
            } else if v_len > 1 && i_len > 1 {
                //many vals many indices
                self.multi_val_multi_index::<OneSidedMemoryRegion<u8>>(
                    byte_array.clone(),
                    vals,
                    indices,
                    op,
                    BatchReturnType::Result,
                    index_size,
                )
            } else {
                //no vals no indices
                VecDeque::new()
            };
        ArrayResultBatchOpHandle::new_one_sided_memory_region(
            byte_array,
            res,
            std::cmp::max(i_len, v_len),
        )
    }

    fn one_val_multi_indices<R: AmDist>(
        &self,
        byte_array: LamellarByteArray,
        val: T,
        indices: Vec<OpInputEnum<usize>>,
        op: ArrayOpCmd<T>,
        ret: BatchReturnType,
        index_size: usize,
    ) -> VecDeque<(AmHandle<R>, Vec<usize>)> {
        // SAFETY: `val` is a live `T`, so its `size_of::<T>()` bytes are readable and initialized; `T: Dist` is plain data.
        let val_bytes = unsafe {
            std::slice::from_raw_parts((&raw const val).cast::<u8>(), std::mem::size_of::<T>())
        };
        self.one_val_bytes_multi_indices(byte_array, val_bytes, indices, op, ret, index_size)
    }

    // As `one_val_multi_indices`, with the operand already in wire form (`size_of::<T>()` bytes).
    fn one_val_bytes_multi_indices<R: AmDist>(
        &self,
        byte_array: LamellarByteArray,
        val_bytes: &[u8],
        indices: Vec<OpInputEnum<usize>>,
        op: ArrayOpCmd<T>,
        ret: BatchReturnType,
        index_size: usize,
    ) -> VecDeque<(AmHandle<R>, Vec<usize>)> {
        self.one_val_bytes_multi_indices_start(byte_array, val_bytes, indices, op, ret, index_size)(
        )
    }

    // `one_val_bytes_multi_indices` in two steps: this submits the index-batch tasks and returns the wait for them
    // (LI-07-PERF1: `batch_load` copies its local run on the calling thread in between).
    fn one_val_bytes_multi_indices_start<R: AmDist>(
        &self,
        byte_array: LamellarByteArray,
        val_bytes: &[u8],
        mut indices: Vec<OpInputEnum<usize>>,
        op: ArrayOpCmd<T>,
        ret: BatchReturnType,
        index_size: usize,
    ) -> impl FnOnce() -> VecDeque<(AmHandle<R>, Vec<usize>)> + use<R, T> {
        debug_assert_eq!(val_bytes.len(), std::mem::size_of::<T>());
        let val_bytes: Arc<[u8]> = Arc::from(val_bytes);
        let num_per_batch = (config().am_size_threshold as f32 / index_size as f32).ceil() as usize;

        let num_pes = self.inner.data.num_pes;
        // let my_pe = self.inner.data.team.my_pe();
        let num_tasks = indices.len();
        let tasks_done = Arc::new(AtomicUsize::new(0));
        let results = Arc::new(Mutex::new(VecDeque::new()));
        let mut start_i = 0;

        // println!("single_val_multi_index");

        for index in indices.drain(..) {
            let tasks_done2 = tasks_done.clone();
            let results2 = results.clone();
            let byte_array2 = byte_array.clone();
            let val_bytes_slice = val_bytes.clone();
            let len = index.len();
            self.inner.data.array_counters.inc_outstanding(1);
            self.inner.data.team.inc_outstanding(1);
            let index_vec = index.to_vec();
            let the_array: UnsafeArray<T> = self.clone();
            self.inner
                .data
                .team
                .scheduler
                .submit_immediate_task(async move {
                    // let mut buffs = vec![index_size.create_buf(num_per_batch); num_pes];
                    // Start the per-destination buffers small: with many destinations and a big batch, allocating
                    // `num_per_batch` slots for each of them up front costs more than the whole operation.  They grow as
                    // indices arrive.
                    let init_elems = std::cmp::min(
                        num_per_batch,
                        std::cmp::max(num_per_batch / num_pes.max(1), 256 / index_size.max(1)),
                    );
                    let (mut buffs, mut res_buffs): (Vec<PackedIndicies>, Vec<Vec<usize>>) = (
                        (0..num_pes)
                            .map(|_| PackedIndicies::new_with_capacity(index_size, init_elems))
                            .collect(),
                        (0..num_pes)
                            .map(|_| Vec::with_capacity(init_elems))
                            .collect(),
                    );
                    let mut reqs: Vec<(AmHandle<R>, Vec<usize>)> = Vec::new();

                    for (ii, idx) in index_vec.iter().enumerate() {
                        let j = ii + start_i;
                        let (pe, local_index) = match the_array.pe_and_offset_for_global_index(*idx)
                        {
                            Some((pe, local_index)) => (pe, local_index),
                            None => panic!(
                                "Index: {idx} out of bounds for array of len: {:?}",
                                the_array.inner.size
                            ),
                        };
                        buffs[pe].push(local_index);
                        res_buffs[pe].push(j);
                        // `len()` counts bytes of packed indices, so the flush point is `num_per_batch` indices
                        if buffs[pe].len() >= num_per_batch * index_size {
                            // let mut new_buffer = PackedIndicies::new_with_capacity(index_size, num_per_batch);
                            // std::mem::swap(&mut buffs[pe], &mut new_buffer);
                            let mut new_res_buffer = Vec::with_capacity(num_per_batch);
                            std::mem::swap(&mut res_buffs[pe], &mut new_res_buffer);

                            let am = SingleValMultiIndex::new(
                                byte_array2.clone(),
                                op,
                                &mut buffs[pe],
                                val_bytes_slice.to_vec(),
                                index_size,
                            )
                            .await
                            .into_am::<T>(ret);
                            let req = the_array.inner.data.team.exec_arc_am_pe::<R>(
                                pe,
                                am,
                                Some(the_array.inner.data.array_counters.clone()),
                            );

                            reqs.push((req, new_res_buffer));
                        }
                    }
                    for (pe, (mut buff, res_buff)) in buffs.into_iter().zip(res_buffs).enumerate() {
                        if buff.len() > 0 {
                            let am = SingleValMultiIndex::new(
                                byte_array2.clone(),
                                op,
                                &mut buff,
                                val_bytes_slice.to_vec(),
                                index_size,
                            )
                            .await
                            .into_am::<T>(ret);
                            let req = the_array.inner.data.team.exec_arc_am_pe::<R>(
                                pe,
                                am,
                                Some(the_array.inner.data.array_counters.clone()),
                            );

                            reqs.push((req, res_buff));
                        }
                    }
                    results2.lock().extend(reqs);
                    tasks_done2.fetch_add(1, Ordering::SeqCst);
                    the_array.inner.data.array_counters.dec_outstanding(1);
                    the_array.inner.data.team.dec_outstanding(1);
                });
            start_i += len;
        }
        // Dispatch each index-batch as its own scheduler task instead of
        // driving them all through a single block_on(join_all(...)) -- lets
        // them run in parallel across the scheduler's worker pool rather
        // than being serialized onto this one thread. Wrapped in
        // block_in_place so that on the tokio executor this
        // thread doesn't wedge the whole worker pool while it waits --
        // exec_task() is a no-op there, but the submitted tasks make
        // progress on their own via the executor's own spawn. (smol's
        // exec_task() runs a queued task on the calling thread.)
        let scheduler = self.inner.data.team.scheduler.clone();
        move || {
            scheduler.block_in_place(|| {
                while tasks_done.load(Ordering::SeqCst) < num_tasks {
                    scheduler.exec_task();
                }
            });

            std::mem::take(&mut *results.lock())
        }
    }

    // in general this type of operation will likely incur terrible cache performance, the obvious optimization is to apply the updates locally then send it over,
    // this clearly works for ops like add and mul, does it hold for sub (i think so? given that it is always array[i] - val), need to think about other ops as well...
    fn multi_val_one_index<R: AmDist>(
        &self,
        byte_array: LamellarByteArray,
        mut vals: Vec<OpInputEnum<T>>,
        index: usize,
        op: ArrayOpCmd<T>,
        ret: BatchReturnType,
        _index_size: usize,
    ) -> VecDeque<(AmHandle<R>, Vec<usize>)> {
        let num_per_batch =
            (config().am_size_threshold as f32 / std::mem::size_of::<T>() as f32).ceil() as usize;

        // println!("multi_val_one_index");
        let (pe, local_index) = match self.pe_and_offset_for_global_index(index) {
            Some((pe, local_index)) => (pe, local_index),
            None => panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            ),
        };
        let mut start_i = 0;
        let num_tasks = vals.len();
        let tasks_done = Arc::new(AtomicUsize::new(0));
        let results = Arc::new(Mutex::new(VecDeque::new()));
        for val in vals.drain(..) {
            let tasks_done2 = tasks_done.clone();
            let results2 = results.clone();
            let byte_array2 = byte_array.clone();
            let len = val.len();
            self.inner.data.array_counters.inc_outstanding(1);
            self.inner.data.team.inc_outstanding(1);
            let the_array: UnsafeArray<T> = self.clone();
            let val_chunks = val.into_vec_chunks(num_per_batch);
            self.inner
                .data
                .team
                .scheduler
                .submit_immediate_task(async move {
                    let mut inner_start_i = start_i;
                    let mut reqs: Vec<(AmHandle<R>, Vec<usize>)> = Vec::new();
                    for val_chunk in val_chunks.into_iter() {
                        let val_len = val_chunk.len();
                        let am = MultiValSingleIndex::new(
                            byte_array2.clone(),
                            op,
                            local_index,
                            val_chunk,
                        )
                        .await
                        .into_am::<T>(ret);
                        let req = the_array.inner.data.team.exec_arc_am_pe::<R>(
                            pe,
                            am,
                            Some(the_array.inner.data.array_counters.clone()),
                        );
                        let res_buffer =
                            (inner_start_i..inner_start_i + val_len).collect::<Vec<usize>>();
                        reqs.push((req, res_buffer));
                        inner_start_i += val_len;
                    }
                    results2.lock().extend(reqs);
                    tasks_done2.fetch_add(1, Ordering::SeqCst);
                    the_array.inner.data.array_counters.dec_outstanding(1);
                    the_array.inner.data.team.dec_outstanding(1);
                });
            start_i += len;
        }

        // Dispatch each value-chunk as its own scheduler task rather than
        // driving them all through block_on(join_all(...)) on this one
        // thread -- see one_val_multi_indices for why.
        let scheduler = self.inner.data.team.scheduler.clone();
        scheduler.block_in_place(|| {
            while tasks_done.load(Ordering::SeqCst) < num_tasks {
                scheduler.exec_task();
            }
        });

        std::mem::take(&mut *results.lock())
    }

    fn multi_val_multi_index<R: AmDist>(
        &self,
        byte_array: LamellarByteArray,
        mut vals: Vec<OpInputEnum<T>>,
        mut indices: Vec<OpInputEnum<usize>>,
        op: ArrayOpCmd<T>,
        ret: BatchReturnType,
        index_size: usize,
    ) -> VecDeque<(AmHandle<R>, Vec<usize>)> {
        let idx_val_bytes = index_size + std::mem::size_of::<T>();
        let num_per_batch =
            (config().am_size_threshold as f32 / idx_val_bytes as f32).ceil() as usize;
        let bytes_per_batch = num_per_batch * idx_val_bytes;

        let num_pes = self.inner.data.num_pes;

        // println!("num_reqs {:?}", vals.len());
        let mut start_i = 0;

        let num_tasks = vals.len();
        let tasks_done = Arc::new(AtomicUsize::new(0));
        let results = Arc::new(Mutex::new(VecDeque::new()));
        for (index, val) in indices.drain(..).zip(vals.drain(..)) {
            let tasks_done2 = tasks_done.clone();
            let results2 = results.clone();
            let byte_array2 = byte_array.clone();
            let len = index.len();
            self.inner.data.array_counters.inc_outstanding(1);
            self.inner.data.team.inc_outstanding(1);
            let index_vec = index.to_vec();
            let vals_vec = val.to_vec();
            let the_array: UnsafeArray<T> = self.clone();
            self.inner
                .data
                .team
                .scheduler
                .submit_immediate_task(async move {
                    let init_elems = std::cmp::min(
                        num_per_batch,
                        std::cmp::max(num_per_batch / num_pes.max(1), 256 / idx_val_bytes.max(1)),
                    );
                    let mut buffs: Vec<PackedIdxVal> = (0..num_pes)
                        .map(|_| PackedIdxVal::new_with_capacity::<T>(index_size, init_elems))
                        .collect();
                    let mut res_buffs: Vec<Vec<usize>> = (0..num_pes)
                        .map(|_| Vec::with_capacity(init_elems))
                        .collect();
                    let mut reqs: Vec<(AmHandle<R>, Vec<usize>)> = Vec::new();
                    for (ii, (idx, val)) in index_vec.into_iter().zip(vals_vec).enumerate() {
                        let j = ii + start_i;
                        let (pe, local_index) = match the_array.pe_and_offset_for_global_index(idx)
                        {
                            Some((pe, local_index)) => (pe, local_index),
                            None => panic!(
                                "Index: {idx} out of bounds for array of len: {:?}",
                                the_array.inner.size
                            ),
                        };
                        buffs[pe].push(local_index, val);
                        res_buffs[pe].push(j);
                        if buffs[pe].len() >= bytes_per_batch {
                            // let mut new_buffer = PackedIdxVal::<T>::new_with_capacity(index_size, num_per_batch);
                            // std::mem::swap(&mut buffs[pe], &mut new_buffer);
                            let mut new_res_buffer = Vec::with_capacity(num_per_batch);
                            std::mem::swap(&mut res_buffs[pe], &mut new_res_buffer);
                            let am = MultiValMultiIndex::new(
                                byte_array2.clone(),
                                op,
                                &mut buffs[pe],
                                index_size,
                            )
                            .await
                            .into_am::<T>(ret);
                            let req = the_array.inner.data.team.exec_arc_am_pe::<R>(
                                pe,
                                am,
                                Some(the_array.inner.data.array_counters.clone()),
                            );
                            reqs.push((req, new_res_buffer));
                        }
                    }
                    for (pe, (mut buff, res_buff)) in buffs.into_iter().zip(res_buffs).enumerate() {
                        if buff.len() > 0 {
                            let am = MultiValMultiIndex::new(
                                byte_array2.clone(),
                                op,
                                &mut buff,
                                index_size,
                            )
                            .await
                            .into_am::<T>(ret);
                            let req = the_array.inner.data.team.exec_arc_am_pe::<R>(
                                pe,
                                am,
                                Some(the_array.inner.data.array_counters.clone()),
                            );
                            reqs.push((req, res_buff));
                        }
                    }
                    results2.lock().extend(reqs);
                    tasks_done2.fetch_add(1, Ordering::SeqCst);
                    the_array.inner.data.array_counters.dec_outstanding(1);
                    the_array.inner.data.team.dec_outstanding(1);
                });
            start_i += len;
        }
        // Dispatch each index/value-batch as its own scheduler task rather
        // than driving them all through block_on(join_all(...)) on this one
        // thread -- see one_val_multi_indices for why.
        let scheduler = self.inner.data.team.scheduler.clone();
        scheduler.block_in_place(|| {
            while tasks_done.load(Ordering::SeqCst) < num_tasks {
                scheduler.exec_task();
            }
        });

        std::mem::take(&mut *results.lock())
    }

    fn single_val_single_index<R: AmDist>(
        &self,
        byte_array: LamellarByteArray,
        val: T,
        index: usize,
        op: ArrayOpCmd<T>,
        ret: BatchReturnType,
    ) -> VecDeque<(AmHandle<R>, Vec<usize>)> {
        // SAFETY: `val` is a live `T`, so its `size_of::<T>()` bytes are readable and initialized; `T: Dist` is plain data.
        let val_bytes = unsafe {
            std::slice::from_raw_parts((&raw const val).cast::<u8>(), std::mem::size_of::<T>())
        };
        self.single_val_bytes_single_index(byte_array, val_bytes, index, op, ret)
    }

    // As `single_val_single_index`, with the operand already in wire form (`size_of::<T>()` bytes).
    fn single_val_bytes_single_index<R: AmDist>(
        &self,
        byte_array: LamellarByteArray,
        val_bytes: &[u8],
        index: usize,
        op: ArrayOpCmd<T>,
        ret: BatchReturnType,
    ) -> VecDeque<(AmHandle<R>, Vec<usize>)> {
        let (pe, local_index) = match self.pe_and_offset_for_global_index(index) {
            Some((pe, local_index)) => (pe, local_index),
            None => panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            ),
        };
        let index_size = std::mem::size_of::<usize>();
        let mut idx_val = PackedIdxVal::new_with_capacity::<T>(index_size, 1);
        idx_val.push_bytes(local_index, val_bytes);
        let res_buff = vec![0];

        self.inner.data.array_counters.inc_outstanding(1);
        self.inner.data.team.inc_outstanding(1);
        let the_array: UnsafeArray<T> = self.clone();
        // Run this inline instead of spawning it onto the scheduler and
        // busy-waiting on exec_task() for it to finish: exec_task() is a
        // no-op on the tokio executor, so spinning on it here
        // (inside a task already running on that same fixed-size worker
        // pool, e.g. via for_each_async) can wedge every worker thread at
        // once with nothing left to run the task they're all waiting on.
        // Wrapped in block_in_place so that on the tokio executor, a worker thread
        // blocking here doesn't exhaust the whole worker pool -- see
        // lamellar_team.rs wait_all for the same idiom.
        let scheduler = self.inner.data.team.scheduler.clone();
        let (req, res_buff) = scheduler.block_in_place(|| {
            futures_executor::block_on(async move {
                let am = MultiValMultiIndex::new(byte_array.clone(), op, &mut idx_val, index_size)
                    .await
                    .into_am::<T>(ret);
                let req = the_array.inner.data.team.exec_arc_am_pe::<R>(
                    pe,
                    am,
                    Some(the_array.inner.data.array_counters.clone()),
                );
                the_array.inner.data.array_counters.dec_outstanding(1);
                the_array.inner.data.team.dec_outstanding(1);
                (req, res_buff)
            })
        });
        let mut res = VecDeque::new();
        res.push_back((req, res_buff));
        res
    }
}

impl<T: Dist> UnsafeArray<T> {
    /// PERF-ATOM2: the address, in this process, of the element at global `index` of a native-atomic array when an
    /// operation on it can be applied here directly: the element is this PE's, or a same-node PE's whose memory the
    /// backend maps into this process (on-node shared memory). The operation then uses the same CPU atomic as the owner's
    /// operation AM and its local accessors, so it stays coherent with both (a NIC atomic would not be). `None` for every
    /// other array type, element, backend or configuration, and with `LAMELLAR_ATOMIC_ARRAY_DIRECT=off`: those use the AM.
    fn direct_elem(&self, byte_array: &LamellarByteArray, index: usize) -> Option<*mut T> {
        if !matches!(byte_array, LamellarByteArray::NativeAtomicArray(_))
            || !is_native_atomic_type::<T>()
            || !crate::env_var::atomic_array_direct()
        {
            return None;
        }
        let (pe, local_index) = self.pe_and_offset_for_global_index(index)?;
        if pe == self.inner.data.my_pe {
            let local = self.local_raw_slice();
            // the owner's AM indexes the same local slice with the same local index
            return (local_index < local.len())
                .then(|| local.cast::<T>().wrapping_add(local_index));
        }
        let (_, offset) = self.pe_and_rdma_offset_for_global_index(index)?;
        self.mem_region
            .same_node_elem_ptr(self.world_pe(pe), offset)
    }

    /// One value-returning operation on one element of a scalar element type (PERF-ATOM2): the (index, value) pair goes
    /// in the AM and the result comes back in its reply (`ScalarSingleOpAmReturn`). Before, a single op went through the
    /// batch path, whose reply is a result region on the owner that the requester reads with an RDMA get and then
    /// releases with one more message.
    fn single_op_inline(
        &self,
        byte_array: LamellarByteArray,
        val_bytes: &[u8],
        index: usize,
        op: ArrayOpCmd<T>,
    ) -> AmHandle<Vec<u8>> {
        let (pe, local_index) = match self.pe_and_offset_for_global_index(index) {
            Some((pe, local_index)) => (pe, local_index),
            None => panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            ),
        };
        let (scalar_type, opt) = ScalarType::get_type::<T>()
            .expect("single_op_inline is only used for scalar element types");
        let index_size = std::mem::size_of::<usize>();
        let mut idx_val = PackedIdxVal::new_with_capacity::<T>(index_size, 1);
        idx_val.push_bytes(local_index, val_bytes);
        let am: LamellarArcAm = Arc::new(ScalarSingleOpAmReturn {
            array: byte_array,
            idx_val: idx_val.into_bytes(),
            idx_size: index_size,
            scalar_type,
            opt,
            op: op.into(),
        });
        self.inner.data.team.exec_arc_am_pe::<Vec<u8>>(
            pe,
            am,
            Some(self.inner.data.array_counters.clone()),
        )
    }
}

#[doc(hidden)]
#[derive(Copy, Clone, Debug, Hash, std::cmp::Eq, std::cmp::PartialEq)]
pub enum BatchReturnType {
    None,
    Vals,
    Result,
}

struct SingleValMultiIndex {
    array: LamellarByteArray,
    indices: Option<ScalarValBuf>,
    indices_u8: Option<Vec<u8>>,
    val: Vec<u8>,
    op: ArrayOpCmd<Vec<u8>>,
    index_size: usize,
    scalar_type: Option<(ScalarType, bool)>, // type and whether it is wrapped in an option
}

impl SingleValMultiIndex {
    async fn new<T: Dist>(
        array: LamellarByteArray,
        op: ArrayOpCmd<T>,
        indices: &mut PackedIndicies,
        val: Vec<u8>,
        index_size: usize,
    ) -> Self {
        let scalar_type = ScalarType::get_type::<T>();
        let (indices_mr, indices_u8) = if scalar_type.is_some() {
            if indices.len() < config().scalar_inline_threshold {
                let inline =
                    // SAFETY: `indices` is a live Vec, so `as_ptr()`/`len()` describe `len` initialized elements; `to_vec` copies them.
                    unsafe { std::slice::from_raw_parts(indices.as_ptr(), indices.len()).to_vec() };
                (Some(ScalarValBuf::Inline(inline)), None)
            } else {
                // SAFETY: the uninitialized region is fully written (copy_nonoverlapping below) before it is read or sent.
                let mut mem_region = unsafe {
                    array
                        .team()
                        .try_alloc_one_sided_mem_region_uninit(indices.len())
                };
                while mem_region.is_none() {
                    // println!("Failed to allocate mem region, retrying...");
                    // async_io::Timer::after(std::time::Duration::from_millis(10)).await;
                    crate::utils::yield_now().await;
                    // SAFETY: the uninitialized region is fully written (copy_nonoverlapping below) before it is read or sent.
                    mem_region = unsafe {
                        array
                            .team()
                            .try_alloc_one_sided_mem_region_uninit(indices.len())
                    };
                }
                let mem_region = mem_region.unwrap();
                // SAFETY: source holds `indices.len()` elements and the destination region was allocated for that many; they are distinct allocations.
                let dst = unsafe { mem_region.as_mut_ptr() }
                    .expect("a freshly allocated one-sided region is local to this PE");
                // SAFETY: as above; `dst` is the start of that fresh region.
                unsafe {
                    std::ptr::copy_nonoverlapping(indices.as_ptr(), dst, indices.len());
                }
                (Some(ScalarValBuf::Rdma(mem_region)), None)
            }
        } else {
            let indices_u8 =
                // SAFETY: `indices` is a live Vec, so `as_ptr()`/`len()` describe `len` initialized elements; `to_vec` copies them.
                unsafe { std::slice::from_raw_parts(indices.as_ptr(), indices.len()).to_vec() };
            (None, Some(indices_u8))
        };
        indices.clear();
        Self {
            array,
            indices: indices_mr,
            indices_u8,
            val,
            op: op.into(),
            index_size,
            scalar_type: ScalarType::get_type::<T>(),
        }
    }

    fn into_am<T: Dist>(self, ret: BatchReturnType) -> LamellarArcAm {
        if let Some((scalar_type, opt)) = self.scalar_type {
            //built in Scalar support
            match ret {
                BatchReturnType::None => Arc::new(ScalarMultiIdxSingleValAm {
                    array: self.array,
                    val: self.val,
                    indices: self.indices.unwrap(),
                    idx_size: self.index_size,
                    scalar_type,
                    opt,
                    op: self.op,
                }),
                BatchReturnType::Vals | BatchReturnType::Result => {
                    Arc::new(ScalarMultiIdxSingleValAmReturn {
                        array: self.array,
                        val: self.val,
                        indices: self.indices.unwrap(),
                        idx_size: self.index_size,
                        scalar_type,
                        opt,
                        op: self.op,
                    })
                }
            }
        } else {
            // user defined type support
            // panic!("User defined types not currently supported for single val multi index ops");
            SINGLE_VAL_MULTI_IDX_OPS
                .get(&(self.array.type_id(), TypeId::of::<T>(), ret))
                .unwrap()(
                self.array,
                self.op,
                self.val,
                self.indices_u8.unwrap(),
                self.index_size as u8,
            )
        }
    }
}

struct MultiValSingleIndex {
    array: LamellarByteArray,
    idx: usize,
    vals: Option<ScalarValBuf>,
    val_u8: Option<Vec<u8>>,
    op: ArrayOpCmd<Vec<u8>>,
    scalar_type: Option<(ScalarType, bool)>, // type and whether it is wrapped in an option
}

impl MultiValSingleIndex {
    async fn new<T: Dist>(
        array: LamellarByteArray,
        op: ArrayOpCmd<T>,
        index: usize,
        val: Vec<T>,
    ) -> Self {
        let scalar_type = ScalarType::get_type::<T>();
        let payload_bytes = val.len() * std::mem::size_of::<T>();
        let (vals, val_u8) = if scalar_type.is_some() {
            if payload_bytes < config().scalar_inline_threshold {
                // SAFETY: `val` holds `val.len()` elements, so `payload_bytes` (len * size_of::<T>()) bytes are readable and initialized.
                let inline = unsafe {
                    std::slice::from_raw_parts(val.as_ptr().cast::<u8>(), payload_bytes).to_vec()
                };
                (Some(ScalarValBuf::Inline(inline)), None)
            } else {
                // SAFETY: the uninitialized region is fully written (copy_from_slice below) before it is read or sent.
                let mut mem_region = unsafe {
                    array
                        .team()
                        .try_alloc_one_sided_mem_region_uninit::<T>(val.len())
                };
                while mem_region.is_none() {
                    // println!("Failed to allocate mem region, retrying...");
                    // async_io::Timer::after(std::time::Duration::from_millis(10)).await;
                    crate::utils::yield_now().await;
                    // SAFETY: the uninitialized region is fully written (copy_from_slice below) before it is read or sent.
                    mem_region = unsafe {
                        array
                            .team()
                            .try_alloc_one_sided_mem_region_uninit::<T>(val.len())
                    };
                }
                let mem_region = mem_region.unwrap();
                // SAFETY: obtaining the raw pointer creates no reference; the region is local (just allocated).
                let dst = unsafe { mem_region.as_mut_ptr() }
                    .expect("a freshly allocated one-sided region is local to this PE");
                // SAFETY: the region has `val.len()` uninitialized elements and is private to this function; copying
                // through the pointer initializes all of them without forming a `&mut [T]` over uninitialized memory.
                unsafe { std::ptr::copy_nonoverlapping(val.as_ptr(), dst, val.len()) };
                // SAFETY: the region is now fully written, and the byte view covers the same allocation.
                let mem_region = unsafe { mem_region.to_base::<u8>() };
                (Some(ScalarValBuf::Rdma(mem_region)), None)
            }
        } else {
            // SAFETY: `val` holds `val.len()` elements, so `payload_bytes` (len * size_of::<T>()) bytes are readable and initialized.
            let val_u8 = unsafe {
                std::slice::from_raw_parts(val.as_ptr().cast::<u8>(), payload_bytes).to_vec()
            };
            (None, Some(val_u8))
        };

        Self {
            array,
            idx: index,
            vals,
            val_u8,
            op: op.into(),
            scalar_type,
        }
    }

    fn into_am<T: Dist>(self, ret: BatchReturnType) -> LamellarArcAm {
        if let Some((scalar_type, opt)) = self.scalar_type {
            //built in Scalar support
            match ret {
                BatchReturnType::None => Arc::new(ScalarSingleIdxMultiValAm {
                    array: self.array,
                    index: self.idx,
                    vals: self.vals.unwrap(),
                    scalar_type,
                    opt,
                    op: self.op,
                }),
                BatchReturnType::Vals | BatchReturnType::Result => {
                    Arc::new(ScalarSingleIdxMultiValAmReturn {
                        array: self.array,
                        index: self.idx,
                        vals: self.vals.unwrap(),
                        scalar_type,
                        opt,
                        op: self.op,
                    })
                }
            }
        } else {
            // user defined type support
            // panic!("User defined types not currently supported for single val multi index ops");
            MULTI_VAL_SINGLE_IDX_OPS
                .get(&(self.array.type_id(), TypeId::of::<T>(), ret))
                .unwrap()(self.array, self.op, self.val_u8.unwrap(), self.idx)
        }
    }
}

struct MultiValMultiIndex {
    array: LamellarByteArray,
    idxs_vals: Option<ScalarValBuf>,
    idx_vals_u8: Option<Vec<u8>>,
    op: ArrayOpCmd<Vec<u8>>,
    index_size: usize,
    scalar_type: Option<(ScalarType, bool)>, // type and whether it is wrapped in an option
}

impl MultiValMultiIndex {
    async fn new<T: Dist>(
        array: LamellarByteArray,
        op: ArrayOpCmd<T>,
        idxs_vals: &mut PackedIdxVal,
        index_size: usize,
    ) -> Self {
        let scalar_type = ScalarType::get_type::<T>();
        let (idx_vals_mr, idx_vals_u8) = if scalar_type.is_some() {
            if idxs_vals.len() < config().scalar_inline_threshold {
                // SAFETY: `idxs_vals` is a live Vec, so `as_ptr()`/`len()` describe `len` initialized elements; `to_vec` copies them.
                let inline = unsafe {
                    std::slice::from_raw_parts(idxs_vals.as_ptr(), idxs_vals.len()).to_vec()
                };
                (Some(ScalarValBuf::Inline(inline)), None)
            } else {
                // SAFETY: the uninitialized region is fully written (copy_nonoverlapping below) before it is read or sent.
                let mut mem_region = unsafe {
                    array
                        .team()
                        .try_alloc_one_sided_mem_region_uninit(idxs_vals.len())
                };
                while mem_region.is_none() {
                    // println!("Failed to allocate mem region, retrying...");
                    // async_io::Timer::after(std::time::Duration::from_millis(10)).await;
                    crate::utils::yield_now().await;
                    // SAFETY: the uninitialized region is fully written (copy_nonoverlapping below) before it is read or sent.
                    mem_region = unsafe {
                        array
                            .team()
                            .try_alloc_one_sided_mem_region_uninit(idxs_vals.len())
                    };
                }
                let mem_region = mem_region.unwrap();
                // SAFETY: source holds `idxs_vals.len()` elements and the destination region was allocated for that many; they are distinct allocations.
                let dst = unsafe { mem_region.as_mut_ptr() }
                    .expect("a freshly allocated one-sided region is local to this PE");
                // SAFETY: as above; `dst` is the start of that fresh region.
                unsafe {
                    std::ptr::copy_nonoverlapping(idxs_vals.as_ptr(), dst, idxs_vals.len());
                }
                (Some(ScalarValBuf::Rdma(mem_region)), None)
            }
        } else {
            let idx_vals_u8 =
                // SAFETY: `idxs_vals` is a live Vec, so `as_ptr()`/`len()` describe `len` initialized elements; `to_vec` copies them.
                unsafe { std::slice::from_raw_parts(idxs_vals.as_ptr(), idxs_vals.len()).to_vec() };
            (None, Some(idx_vals_u8))
        };
        idxs_vals.clear(); // ensure the buffer is empty and can be reused by the caller if they want
        Self {
            array,
            idxs_vals: idx_vals_mr,
            idx_vals_u8,
            op: op.into(),
            index_size,
            scalar_type,
        } //, type_id: TypeId::of::<T>() }
    }

    fn into_am<T: Dist>(self, ret: BatchReturnType) -> LamellarArcAm {
        if let Some((scalar_type, opt)) = self.scalar_type {
            //built in Scalar support
            match ret {
                BatchReturnType::None => Arc::new(ScalarMultiIdxMultiValAm {
                    array: self.array,
                    idx_val: self.idxs_vals.unwrap(),
                    idx_size: self.index_size,
                    scalar_type,
                    opt,
                    op: self.op,
                }),
                BatchReturnType::Vals | BatchReturnType::Result => {
                    Arc::new(ScalarMultiIdxMultiValAmReturn {
                        array: self.array,
                        idx_val: self.idxs_vals.unwrap(),
                        idx_size: self.index_size,
                        scalar_type,
                        opt,
                        op: self.op,
                    })
                }
            }
        } else {
            // panic!("MultiValMultiIndex AM does not support user defined types yet");
            MULTI_VAL_MULTI_IDX_OPS
                .get(&(self.array.type_id(), TypeId::of::<T>(), ret))
                .unwrap()(
                self.array,
                self.op,
                self.idx_vals_u8.unwrap(),
                self.index_size as u8,
            )
        }
    }
}

impl<T: ElementOps + 'static> UnsafeReadOnlyOps<T> for UnsafeArray<T> {
    unsafe fn load<'a>(&self, index: usize) -> ArrayFetchOpHandle<T> {
        // println!("in Network atomic store");
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            // SAFETY: `(pe, offset)` comes from the array's own index translation so it is in bounds; the caller upholds this fn's contract about concurrent access.
            unsafe {
                let handle = self.mem_region.get(self.world_pe(pe), offset);
                ArrayFetchOpHandle {
                    array: self.clone().into(),
                    state: FetchOpState::Rdma(handle, None),
                }
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }
}

impl<T: ElementOps + 'static> UnsafeAccessOps<T> for UnsafeArray<T> {
    unsafe fn store<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        // println!("in Network atomic store");
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            // let mut buf: OneSidedMemoryRegion<T> =
            //     self.array.team_rt().alloc_one_sided_mem_region(1);
            // SAFETY: `(pe, offset)` comes from the array's own index translation so it is in bounds; the caller upholds this fn's contract about concurrent access.
            unsafe {
                // buf.as_mut_slice()[0] = val;
                let handle = self.mem_region.put(self.world_pe(pe), offset, val);
                ArrayOpHandle {
                    array: self.clone().into(),
                    state: OpState::Rdma(handle),
                }
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_store(&self, index: usize, val: T) {
        // println!("in Network atomic blocking store");
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            // SAFETY: `(pe, offset)` comes from the array's own index translation so it is in bounds; the caller upholds this fn's contract about concurrent access.
            unsafe {
                self.mem_region.put_blocking(self.world_pe(pe), offset, val);
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn store_unmanaged(&self, index: usize, val: T) {
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            // SAFETY: `(pe, offset)` comes from the array's own index translation so it is in bounds; the caller upholds this fn's contract about concurrent access.
            unsafe {
                self.mem_region
                    .put_unmanaged(self.world_pe(pe), offset, val);
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn swap<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return self.ready_fetch(unsafe { self.local_rmw(offset, |_| val) });
        }
        // println!("in Network atomic swap");
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            if self.atomic_support.swap {
                let handle = self.mem_region.atomic_fetch_op(
                    self.world_pe(pe),
                    offset,
                    AtomicOp::Write(Box::pin(val)),
                );
                ArrayFetchOpHandle {
                    array: self.clone().into(),
                    state: FetchOpState::Network(handle),
                }
            } else {
                self.initiate_batch_fetch_op_2(val, index, ArrayOpCmd::Swap, self.clone().into())
                    .into()
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }
    unsafe fn blocking_swap(&self, index: usize, val: T) -> T {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return unsafe { self.local_rmw(offset, |_| val) };
        }
        // println!("in Network atomic blocking swap");
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            if self.atomic_support.swap {
                self.mem_region.atomic_fetch_op_blocking(
                    self.world_pe(pe),
                    offset,
                    AtomicOp::Write(Box::pin(val)),
                )
            } else {
                self.initiate_batch_fetch_op_2(val, index, ArrayOpCmd::Swap, self.clone().into())
                    .block()[0]
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }
}

impl<T: ElementArithmeticOps + 'static> UnsafeArithmeticOps<T> for UnsafeArray<T> {
    unsafe fn add<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x += val;
                    x
                })
            };
            return self.ready_op();
        }
        if !self.atomic_support.add {
            return self.initiate_op(val, index, ArrayOpCmd::Add, self.clone().into());
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle =
                self.mem_region
                    .atomic_op(self.world_pe(pe), offset, AtomicOp::Sum(Box::pin(val)));
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_add(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x += val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.add {
            self.initiate_op(val, index, ArrayOpCmd::Add, self.clone().into())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::Sum(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn add_unmanaged(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x += val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.add {
            drop(
                self.initiate_op(val, index, ArrayOpCmd::Add, self.clone().into())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_unmanaged(
                self.world_pe(pe),
                offset,
                AtomicOp::Sum(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn sub<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x -= val;
                    x
                })
            };
            return self.ready_op();
        }
        if !self.atomic_support.add {
            return self.initiate_op(val, index, ArrayOpCmd::Sub, self.clone().into());
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle =
                self.mem_region
                    .atomic_op(self.world_pe(pe), offset, AtomicOp::Sub(Box::pin(val)));
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn sub_unmanaged(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x -= val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.add {
            drop(
                self.initiate_op(val, index, ArrayOpCmd::Sub, self.clone().into())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_unmanaged(
                self.world_pe(pe),
                offset,
                AtomicOp::Sub(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_sub(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x -= val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.add {
            self.initiate_op(val, index, ArrayOpCmd::Sub, self.clone().into())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::Sub(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn fetch_add<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return self.ready_fetch(unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x += val;
                    x
                })
            });
        }
        if !self.atomic_support.fetch_add {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchAdd, self.clone().into())
                .into();
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.mem_region.atomic_fetch_op(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchSum(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_fetch_add(&self, index: usize, val: T) -> T {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x += val;
                    x
                })
            };
        }
        if !self.atomic_support.fetch_add {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchAdd, self.clone().into())
                .block()[0];
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_fetch_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchSum(Box::pin(val)),
            )
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn fetch_sub<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return self.ready_fetch(unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x -= val;
                    x
                })
            });
        }
        if !self.atomic_support.fetch_add {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchSub, self.clone().into())
                .into();
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.mem_region.atomic_fetch_op(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchSub(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_fetch_sub(&self, index: usize, val: T) -> T {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x -= val;
                    x
                })
            };
        }
        if !self.atomic_support.fetch_add {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchSub, self.clone().into())
                .block()[0];
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_fetch_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchSub(Box::pin(val)),
            )
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn mul<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x *= val;
                    x
                })
            };
            return self.ready_op();
        }
        if !self.atomic_support.prod {
            return self.initiate_op(val, index, ArrayOpCmd::Mul, self.clone().into());
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle =
                self.mem_region
                    .atomic_op(self.world_pe(pe), offset, AtomicOp::Prod(Box::pin(val)));
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_mul(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x *= val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.prod {
            self.initiate_op(val, index, ArrayOpCmd::Mul, self.clone().into())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::Prod(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn mul_unmanaged(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x *= val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.prod {
            drop(
                self.initiate_op(val, index, ArrayOpCmd::Mul, self.clone().into())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_unmanaged(
                self.world_pe(pe),
                offset,
                AtomicOp::Prod(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn fetch_mul<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return self.ready_fetch(unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x *= val;
                    x
                })
            });
        }
        if !self.atomic_support.fetch_prod {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchMul, self.clone().into())
                .into();
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.mem_region.atomic_fetch_op(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchProd(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_fetch_mul(&self, index: usize, val: T) -> T {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x *= val;
                    x
                })
            };
        }
        if !self.atomic_support.fetch_prod {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchMul, self.clone().into())
                .block()[0];
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_fetch_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchProd(Box::pin(val)),
            )
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }
}

impl<T: ElementBitWiseOps + 'static> UnsafeBitWiseOps<T> for UnsafeArray<T> {
    unsafe fn bit_and<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x &= val;
                    x
                })
            };
            return self.ready_op();
        }
        if !self.atomic_support.bit_and {
            return self.initiate_op(val, index, ArrayOpCmd::And, self.clone().into());
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.mem_region.atomic_op(
                self.world_pe(pe),
                offset,
                AtomicOp::BitAnd(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_bit_and(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x &= val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.bit_and {
            self.initiate_op(val, index, ArrayOpCmd::And, self.clone().into())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::BitAnd(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn bit_and_unmanaged(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x &= val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.bit_and {
            drop(
                self.initiate_op(val, index, ArrayOpCmd::And, self.clone().into())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_unmanaged(
                self.world_pe(pe),
                offset,
                AtomicOp::BitAnd(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_fetch_bit_and(&self, index: usize, val: T) -> T {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x &= val;
                    x
                })
            };
        }
        if !self.atomic_support.fetch_bit_and {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchAnd, self.clone().into())
                .block()[0];
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_fetch_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchBitAnd(Box::pin(val)),
            )
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn fetch_bit_and<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return self.ready_fetch(unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x &= val;
                    x
                })
            });
        }
        if !self.atomic_support.fetch_bit_and {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchAnd, self.clone().into())
                .into();
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.mem_region.atomic_fetch_op(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchBitAnd(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn bit_or<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x |= val;
                    x
                })
            };
            return self.ready_op();
        }
        if !self.atomic_support.bit_or {
            return self.initiate_op(val, index, ArrayOpCmd::Or, self.clone().into());
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.mem_region.atomic_op(
                self.world_pe(pe),
                offset,
                AtomicOp::BitOr(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_bit_or(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x |= val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.bit_or {
            self.initiate_op(val, index, ArrayOpCmd::Or, self.clone().into())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::BitOr(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn bit_or_unmanaged(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x |= val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.bit_or {
            drop(
                self.initiate_op(val, index, ArrayOpCmd::Or, self.clone().into())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_unmanaged(
                self.world_pe(pe),
                offset,
                AtomicOp::BitOr(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_fetch_bit_or(&self, index: usize, val: T) -> T {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x |= val;
                    x
                })
            };
        }
        if !self.atomic_support.fetch_bit_or {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchOr, self.clone().into())
                .block()[0];
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_fetch_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchBitOr(Box::pin(val)),
            )
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn fetch_bit_or<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return self.ready_fetch(unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x |= val;
                    x
                })
            });
        }
        if !self.atomic_support.fetch_bit_or {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchOr, self.clone().into())
                .into();
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.mem_region.atomic_fetch_op(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchBitOr(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn bit_xor<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x ^= val;
                    x
                })
            };
            return self.ready_op();
        }
        if !self.atomic_support.bit_xor {
            return self.initiate_op(val, index, ArrayOpCmd::Xor, self.clone().into());
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.mem_region.atomic_op(
                self.world_pe(pe),
                offset,
                AtomicOp::BitXor(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_bit_xor(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x ^= val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.bit_xor {
            self.initiate_op(val, index, ArrayOpCmd::Xor, self.clone().into())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::BitXor(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn bit_xor_unmanaged(&self, index: usize, val: T) {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x ^= val;
                    x
                })
            };
            return;
        }
        if !self.atomic_support.bit_xor {
            drop(
                self.initiate_op(val, index, ArrayOpCmd::Xor, self.clone().into())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_unmanaged(
                self.world_pe(pe),
                offset,
                AtomicOp::BitXor(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn fetch_bit_xor<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return self.ready_fetch(unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x ^= val;
                    x
                })
            });
        }
        if !self.atomic_support.fetch_bit_xor {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchXor, self.clone().into())
                .into();
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.mem_region.atomic_fetch_op(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchBitXor(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_fetch_bit_xor(&self, index: usize, val: T) -> T {
        if let Some(offset) = self.local_offset_for(index) {
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            return unsafe {
                self.local_rmw(offset, |old| {
                    let mut x = old;
                    x ^= val;
                    x
                })
            };
        }
        if !self.atomic_support.fetch_bit_xor {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchXor, self.clone().into())
                .block()[0];
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_fetch_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchBitXor(Box::pin(val)),
            )
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }
}

impl<T: ElementMinMaxOps + 'static> UnsafeMinMaxOps<T> for UnsafeArray<T> {
    unsafe fn min<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if !self.atomic_support.min {
            return self.initiate_op(val, index, ArrayOpCmd::Min, self.clone().into());
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle =
                self.mem_region
                    .atomic_op(self.world_pe(pe), offset, AtomicOp::Min(Box::pin(val)));
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_min(&self, index: usize, val: T) {
        if !self.atomic_support.min {
            self.initiate_op(val, index, ArrayOpCmd::Min, self.clone().into())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::Min(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn min_unmanaged(&self, index: usize, val: T) {
        if !self.atomic_support.min {
            drop(
                self.initiate_op(val, index, ArrayOpCmd::Min, self.clone().into())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_unmanaged(
                self.world_pe(pe),
                offset,
                AtomicOp::Min(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn fetch_min<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if !self.atomic_support.fetch_min {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchMin, self.clone().into())
                .into();
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.mem_region.atomic_fetch_op(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchMin(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_fetch_min(&self, index: usize, val: T) -> T {
        if !self.atomic_support.fetch_min {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchMin, self.clone().into())
                .block()[0];
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_fetch_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchMin(Box::pin(val)),
            )
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn max<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if !self.atomic_support.max {
            return self.initiate_op(val, index, ArrayOpCmd::Max, self.clone().into());
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle =
                self.mem_region
                    .atomic_op(self.world_pe(pe), offset, AtomicOp::Max(Box::pin(val)));
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_max(&self, index: usize, val: T) {
        if !self.atomic_support.max {
            self.initiate_op(val, index, ArrayOpCmd::Max, self.clone().into())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::Max(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn max_unmanaged(&self, index: usize, val: T) {
        if !self.atomic_support.max {
            drop(
                self.initiate_op(val, index, ArrayOpCmd::Max, self.clone().into())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_op_unmanaged(
                self.world_pe(pe),
                offset,
                AtomicOp::Max(Box::pin(val)),
            );
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn fetch_max<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if !self.atomic_support.fetch_max {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchMax, self.clone().into())
                .into();
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.mem_region.atomic_fetch_op(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchMax(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_fetch_max(&self, index: usize, val: T) -> T {
        if !self.atomic_support.fetch_max {
            return self
                .initiate_batch_fetch_op_2(val, index, ArrayOpCmd::FetchMax, self.clone().into())
                .block()[0];
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_fetch_op_blocking(
                self.world_pe(pe),
                offset,
                AtomicOp::FetchMax(Box::pin(val)),
            )
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }
}

impl<T: ElementShiftOps + 'static> UnsafeShiftOps<T> for UnsafeArray<T> {}

impl<T: ElementCompareEqOps + 'static> UnsafeCompareExchangeOps<T> for UnsafeArray<T> {
    unsafe fn compare_exchange<'a>(
        &self,
        index: usize,
        current: T,
        new: T,
    ) -> ArrayResultOpHandle<T> {
        if let Some(offset) = self.local_offset_for(index) {
            let mut res = Ok(current);
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    if old == current {
                        new
                    } else {
                        res = Err(old);
                        old
                    }
                })
            };
            return self.ready_result(res);
        }
        if !self.atomic_support.cas {
            return self
                .initiate_batch_result_op_2(
                    new,
                    index,
                    ArrayOpCmd::CompareExchange(current),
                    self.clone().into(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            let handle =
                self.mem_region
                    .atomic_compare_exchange(self.world_pe(pe), offset, current, new);
            ArrayResultOpHandle {
                array: self.clone().into(),
                state: ResultOpState::Network(handle),
            }
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }

    unsafe fn blocking_compare_exchange(&self, index: usize, current: T, new: T) -> Result<T, T> {
        if let Some(offset) = self.local_offset_for(index) {
            let mut res = Ok(current);
            // SAFETY: `offset` came from `local_offset_for`, so it lies in this PE's segment; `UnsafeArray` promises no atomicity.
            unsafe {
                self.local_rmw(offset, |old| {
                    if old == current {
                        new
                    } else {
                        res = Err(old);
                        old
                    }
                })
            };
            return res;
        }
        if !self.atomic_support.cas {
            return self
                .initiate_batch_result_op_2(
                    new,
                    index,
                    ArrayOpCmd::CompareExchange(current),
                    self.clone().into(),
                )
                .block()[0];
        }
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            self.mem_region.atomic_compare_exchange_blocking(
                self.world_pe(pe),
                offset,
                current,
                new,
            )
        } else {
            panic!(
                "Index: {index} out of bounds for array of len: {:?}",
                self.inner.size
            );
        }
    }
}

impl<T: ElementComparePartialEqOps + 'static> UnsafeCompareExchangeEpsilonOps<T>
    for UnsafeArray<T>
{
}

/// The (sub-)array indices stored on this PE, in a form that is cheap to test (LI-07-PERF1), and the offset of each
/// in this PE's local data. It gives the same answer as `pe_and_offset_for_global_index` (the PE is this PE, and the
/// same offset) for every index:
/// - Block: the indices on a PE are the contiguous range `[lo, lo + n)` with `lo = start_index_for_pe(pe)` and
///   `n = num_elems_pe(pe)`, and the offset of `i` is `i - lo` (on the PE where a sub-array starts, `lo` is 0 and the
///   offset is the index itself, as in `pe_sub_offset_for_dist_index`).
/// - Cyclic: `i < size` is on PE `(i + offset) % num_pes`, so on this PE when `i % num_pes == residue` with
///   `residue = (my_pe - offset) mod num_pes`, and its offset is `i / num_pes` (the formula of
///   `pe_sub_offset_for_dist_index` and, with `offset == 0`, of `full_pe_and_offset_for_global_index`).
#[derive(Clone, Copy, Debug)]
enum LocalIndexSet {
    Block {
        lo: usize,
        n: usize,
    },
    Cyclic {
        size: usize,
        residue: usize,
        div: CyclicDiv,
    },
}

/// Division by the PE count for the Cyclic check and offset, without a hardware divide per index where possible.
#[derive(Clone, Copy, Debug)]
enum CyclicDiv {
    /// `num_pes` is a power of two (including 1): a shift and a mask.
    Pow2 { shift: u32, mask: usize },
    /// `num_pes >= 3` and every valid index fits in a `u32`: Lemire's direct remainder and quotient.
    U32(FastDivU32),
    /// Anything else: the plain operators.
    Plain(usize),
}

impl CyclicDiv {
    fn new(num_pes: usize, size: usize) -> Self {
        if num_pes.is_power_of_two() {
            CyclicDiv::Pow2 {
                shift: num_pes.trailing_zeros(),
                mask: num_pes - 1,
            }
        } else if let (Ok(d), true) = (u32::try_from(num_pes), size <= 1usize << 32) {
            CyclicDiv::U32(FastDivU32::new(d))
        } else {
            CyclicDiv::Plain(num_pes)
        }
    }
}

/// `a / d` and `a % d` for `u32` operands and a fixed divisor `d >= 2`, by multiplication (D. Lemire, O. Kaser and
/// N. Kurz, "Faster remainder by direct computation", 2019): with `m = floor((2^64 - 1) / d) + 1`, `a / d` is the high
/// 64 bits of `m * a` and `a % d` is the high 64 bits of `(m * a mod 2^64) * d`, exactly, for every `u32` `a`.
#[derive(Clone, Copy, Debug)]
struct FastDivU32 {
    m: u64,
    d: u64,
}

impl FastDivU32 {
    fn new(d: u32) -> Self {
        debug_assert!(d >= 2);
        FastDivU32 {
            m: (u64::MAX / u64::from(d)) + 1,
            d: u64::from(d),
        }
    }
    #[inline(always)]
    fn rem(self, a: u32) -> u32 {
        let low = self.m.wrapping_mul(u64::from(a));
        high_u32((u128::from(low) * u128::from(self.d)) >> 64)
    }
    #[inline(always)]
    fn div(self, a: u32) -> u32 {
        high_u32((u128::from(self.m) * u128::from(a)) >> 64)
    }
}

// The value of `x`, which the caller knows is below 2^32 (a remainder below `d` or a quotient at most `a`).
#[inline(always)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "callers pass a value below 2^32, so the cast is exact"
)]
fn high_u32(x: u128) -> u32 {
    x as u32
}

// `i` as a `u32`, for an index the caller has bounds-checked against a length of at most 2^32 (the `CyclicDiv::U32`
// case); for an out-of-bounds `i` the result is unused.
#[inline(always)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "used only for indices below a length of at most 2^32, where the cast is exact"
)]
fn low_u32(i: usize) -> u32 {
    i as u32
}

// Indices are checked in blocks of this many with no early exit inside a block (so the compiler can vectorize the
// Block and power-of-two Cyclic checks), and an early exit between blocks (so an early remote index ends the local
// run at once). Also the shortest local run that is copied while the rest of the batch packs (LI07-COMBINE1).
const LOCAL_CHECK_BLOCK: usize = 1024;

impl LocalIndexSet {
    fn new(inner: &crate::array::r#unsafe::private::UnsafeArrayInner) -> Self {
        let my_pe = inner.data.my_pe;
        match inner.distribution {
            crate::array::Distribution::Block => match inner.start_index_for_pe(my_pe) {
                Some(lo) => LocalIndexSet::Block {
                    lo,
                    n: inner.num_elems_pe(my_pe),
                },
                None => LocalIndexSet::Block { lo: 0, n: 0 },
            },
            crate::array::Distribution::Cyclic => {
                let num_pes = inner.data.num_pes;
                LocalIndexSet::Cyclic {
                    size: inner.size,
                    residue: (my_pe + num_pes - inner.offset % num_pes) % num_pes,
                    div: CyclicDiv::new(num_pes, inner.size),
                }
            }
        }
    }

    // Whether every index in `idxs` is stored on this PE (and is in bounds).
    #[cfg(any(test, debug_assertions))]
    fn all_local(&self, idxs: &[usize]) -> bool {
        self.first_non_local(idxs).is_none()
    }

    // The position in `idxs` of the first index that is not stored on this PE (remote or out of bounds), if any.
    fn first_non_local(&self, idxs: &[usize]) -> Option<usize> {
        // The Block and power-of-two Cyclic checks OR together a word per index that is non-zero exactly when the
        // index is not local, using only 64-bit subtract, and, or and not (which baseline x86-64 SSE2 vectorizes; a
        // 64-bit compare does not). For `x, y < 2^63`, the top bit of `x - y` (wrapping) is set exactly when `x < y`,
        // and an index with its top bit set is never local here (these forms are used only when every local index is
        // below `2^63`), so: `i` is in `[lo, hi)` iff `TOP & (i | (i - lo) | !(i - hi))` is zero.
        const TOP: usize = 1 << (usize::BITS - 1);
        match *self {
            LocalIndexSet::Block { lo, n } => {
                let hi = lo + n;
                if hi <= TOP {
                    first_failing(idxs, |i| {
                        TOP & (i | i.wrapping_sub(lo) | !i.wrapping_sub(hi))
                    })
                } else {
                    first_failing(idxs, |i| usize::from(i.wrapping_sub(lo) >= n))
                }
            }
            LocalIndexSet::Cyclic { size, residue, div } => match div {
                // the bound in the top bit, the residue mismatch (below `mask + 1 <= size`) in the low bits
                CyclicDiv::Pow2 { mask, .. } if size <= TOP => first_failing(idxs, |i| {
                    (TOP & (i | !i.wrapping_sub(size))) | ((i & mask) ^ residue)
                }),
                CyclicDiv::Pow2 { mask, .. } => {
                    first_failing(idxs, |i| usize::from(!((i < size) & (i & mask == residue))))
                }
                CyclicDiv::U32(f) => {
                    // `residue < num_pes <= u32::MAX`; `i < size <= 2^32` wherever the remainder decides
                    let r = low_u32(residue);
                    first_failing(idxs, |i| {
                        usize::from(!((i < size) & (f.rem(low_u32(i)) == r)))
                    })
                }
                CyclicDiv::Plain(num_pes) => first_failing(idxs, |i| {
                    usize::from(!((i < size) & (i % num_pes == residue)))
                }),
            },
        }
    }

    // The offset of index `i` in this PE's local data if it is stored here (debug cross-check only).
    #[cfg(debug_assertions)]
    fn local_offset(&self, i: usize) -> Option<usize> {
        if !self.all_local(std::slice::from_ref(&i)) {
            return None;
        }
        Some(match *self {
            LocalIndexSet::Block { lo, .. } => i - lo,
            LocalIndexSet::Cyclic { div, .. } => match div {
                CyclicDiv::Pow2 { shift, .. } => i >> shift,
                CyclicDiv::U32(f) => f.div(low_u32(i)) as usize,
                CyclicDiv::Plain(num_pes) => i / num_pes,
            },
        })
    }

    // Appends the local values at `idxs`, which `first_non_local` found local, to `out`.
    fn copy_local<T: Copy>(&self, idxs: &[usize], local: &[T], out: &mut Vec<MaybeUninit<T>>) {
        match *self {
            LocalIndexSet::Block { lo, .. } => {
                out.extend(idxs.iter().map(|&i| MaybeUninit::new(local[i - lo])))
            }
            LocalIndexSet::Cyclic { div, .. } => match div {
                CyclicDiv::Pow2 { shift, .. } => {
                    out.extend(idxs.iter().map(|&i| MaybeUninit::new(local[i >> shift])))
                }
                CyclicDiv::U32(f) => out.extend(
                    idxs.iter()
                        .map(|&i| MaybeUninit::new(local[f.div(low_u32(i)) as usize])),
                ),
                CyclicDiv::Plain(num_pes) => {
                    out.extend(idxs.iter().map(|&i| MaybeUninit::new(local[i / num_pes])))
                }
            },
        }
    }
}

// The position of the first index whose `not_local(i)` is non-zero: OR-reduced per block (vectorizable), with an
// early exit between blocks and a scalar scan only inside the first block that fails.
#[inline(always)]
fn first_failing(idxs: &[usize], not_local: impl Fn(usize) -> usize) -> Option<usize> {
    for (b, blk) in idxs.chunks(LOCAL_CHECK_BLOCK).enumerate() {
        if blk.iter().fold(0, |acc, &i| acc | not_local(i)) != 0 {
            // the block holds a failing index, so `position` finds it (0 would only send more of the batch to the AM path)
            return Some(
                b * LOCAL_CHECK_BLOCK + blk.iter().position(|&i| not_local(i) != 0).unwrap_or(0),
            );
        }
    }
    None
}

#[cfg(test)]
mod local_index_set_tests {
    use super::{CyclicDiv, FastDivU32, LocalIndexSet};

    // The OR-of-sign-bits forms of `all_local` agree with the plain predicates, including indices with the top bit
    // set, `usize::MAX`, empty ranges, and ranges ending at or past `2^63`.
    #[test]
    fn all_local_bit_forms_match_predicates() {
        const TOP: usize = 1 << (usize::BITS - 1);
        let mut probes: Vec<usize> = (0..200).collect();
        for c in [
            TOP - 3,
            TOP - 2,
            TOP - 1,
            TOP,
            TOP + 1,
            usize::MAX - 1,
            usize::MAX,
        ] {
            probes.push(c);
        }
        for lo in [0, 1, 7, 64, 100, TOP - 5, TOP - 1, TOP, usize::MAX - 2] {
            for n in [0, 1, 2, 5, 50, 3] {
                let Some(hi) = lo.checked_add(n) else {
                    continue;
                };
                let set = LocalIndexSet::Block { lo, n };
                let mut ps = probes.clone();
                ps.extend([
                    lo.wrapping_sub(1),
                    lo,
                    lo + n / 2,
                    hi.wrapping_sub(1),
                    hi,
                    hi.wrapping_add(1),
                ]);
                for &i in &ps {
                    let want = lo <= i && i < hi;
                    assert_eq!(set.all_local(&[i]), want, "Block lo={lo} n={n} i={i}");
                }
                assert_eq!(set.all_local(&ps), ps.iter().all(|&i| lo <= i && i < hi));
            }
        }
        for np in [1usize, 2, 4, 32, 64] {
            for size in [
                0,
                1,
                3,
                31,
                32,
                33,
                100,
                1000,
                TOP - 1,
                TOP,
                TOP + 1,
                usize::MAX,
            ] {
                for residue in [0, np / 2, np - 1] {
                    let set = LocalIndexSet::Cyclic {
                        size,
                        residue,
                        div: CyclicDiv::new(np, size),
                    };
                    let mut ps = probes.clone();
                    ps.extend([size.wrapping_sub(1), size, size.wrapping_add(1)]);
                    for &i in &ps {
                        let want = i < size && i % np == residue;
                        assert_eq!(
                            set.all_local(&[i]),
                            want,
                            "Cyclic np={np} size={size} r={residue} i={i}"
                        );
                    }
                }
            }
        }
        // a long batch: one remote index at the start, the middle or the end of 5000 local ones
        let set = LocalIndexSet::Block { lo: 1000, n: 6000 };
        let local: Vec<usize> = (1000..6000).collect();
        assert!(set.all_local(&local));
        for pos in [0, 2500, 4999] {
            let mut v = local.clone();
            v[pos] = 999;
            assert!(!set.all_local(&v), "remote at {pos}");
            v[pos] = 7000;
            assert!(!set.all_local(&v), "remote at {pos}");
        }
    }

    #[test]
    fn fast_div_u32_matches_operators() {
        let mut divisors: Vec<u32> = (2..300).collect();
        divisors.extend([
            641,
            1000,
            6700417,
            (1 << 16) - 1,
            (1 << 16) + 1,
            (1 << 31) - 1,
            1 << 31,
            (1 << 31) + 1,
            u32::MAX - 1,
            u32::MAX,
        ]);
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for &d in &divisors {
            let f = FastDivU32::new(d);
            let check = |a: u32| {
                assert_eq!(f.rem(a), a % d, "{a} % {d}");
                assert_eq!(f.div(a), a / d, "{a} / {d}");
            };
            for a in (0..2000).chain([d - 1, d, d.wrapping_add(1), u32::MAX - 1, u32::MAX]) {
                check(a);
            }
            for k in [1u64, 2, 3, 1000, 65537] {
                let base = u64::from(d) * k;
                for a in [base.wrapping_sub(1), base, base + 1] {
                    if let Ok(a) = u32::try_from(a) {
                        check(a);
                    }
                }
            }
            for _ in 0..2000 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                check(u32::try_from(x >> 32).unwrap());
            }
        }
    }
}
