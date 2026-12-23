//! This module provides an unsafe abstraction of a distributed array in Lamellar.
#![deny(unsafe_op_in_unsafe_fn)]

mod collective;
pub(crate) mod handle;
mod iteration;
pub(crate) mod local_chunks;
pub(crate) mod operations;
mod rdma;

pub use handle::UnsafeArrayHandle;

use crate::LamellarTaskGroup;
use crate::Remote;
use crate::active_messaging::ActiveMessaging;
use crate::array::private::{ArrayExecAm, LamellarArrayPrivate};
use crate::array::*;
use crate::array::{LamellarRead, LamellarWrite};
use crate::barrier::BarrierHandle;
use crate::darc::{Darc, DarcMode};
use crate::env_var::config;
use crate::lamellae::collective::ReduceOp;
use crate::lamellae::{AllocationType, AtomicOpType, CollectiveOpKind, CommInfo, CommProgress};
use crate::lamellar_team::{IntoLamellarTeam, LamellarTeamRT};
use crate::memregion::{Dist, MemoryRegion};
use crate::scheduler::LamellarTask;
use crate::warnings::RuntimeWarning;

use core::marker::PhantomData;
use futures_util::{StreamExt, future};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use tracing::trace;

pub(crate) struct UnsafeArrayData {
    pub(crate) mem_region: MemoryRegion<u8>,
    pub(crate) array_counters: Arc<AMCounters>,
    pub(crate) team: Darc<LamellarTeamRT>,
    pub(crate) task_group: Arc<LamellarTaskGroup>,
    pub(crate) my_pe: usize,
    pub(crate) num_pes: usize,
    /// The length the array was created with (not the padded storage length, and not a sub-array's length).
    pub(crate) logical_len: usize,
    req_cnt: Arc<AtomicUsize>,
}

impl std::fmt::Debug for UnsafeArrayData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "UnsafeArrayData{{ mem_region: {:?}, array_counters: {:?}, team: {:?}, task_group: {:?}, my_pe: {:?}, num_pes: {:?} req_cnt: {:?} }}",
            self.mem_region,
            self.array_counters,
            self.team,
            self.task_group,
            self.my_pe,
            self.num_pes,
            self.req_cnt
        )
    }
}

/// An unsafe abstraction of a distributed array.
///
/// This array type provides no gaurantees on how it's data is being accessed, either locally or from remote PEs.
///
/// UnsafeArrays are really intended for use in the runtime as the foundation for our safe array types.
///
/// # Warning
/// Unless you are very confident in low level distributed memory access it is highly recommended you utilize the
/// the other LamellarArray types ([AtomicArray], [LocalLockArray], [GlobalLockArray], [ReadOnlyArray]) to construct and interact with distributed memory.
// #[lamellar_impl::AmDataRT(Clone, Debug)]
#[derive(Debug)]
pub struct UnsafeArray<T: Remote> {
    pub(crate) inner: UnsafeArrayInner,
    pub(crate) mem_region: MemoryRegion<T>,
    pub(crate) atomic_support: UnsafeAtomicOpSupport,
    pub(crate) collective_support: UnsafeCollectiveSupport,
    phantom: PhantomData<T>,
}

#[derive(crate::Deserialize, crate::Serialize, Clone, Copy, Debug, Default)]
pub(crate) struct UnsafeAtomicOpSupport {
    pub(crate) load: bool,  //read
    pub(crate) store: bool, //write
    pub(crate) swap: bool,  //cas
    pub(crate) cas: bool,
    pub(crate) add: bool, // this is for add and sub
    pub(crate) fetch_add: bool,
    pub(crate) prod: bool,
    pub(crate) fetch_prod: bool,
    pub(crate) bit_or: bool,
    pub(crate) fetch_bit_or: bool,
    pub(crate) bit_xor: bool,
    pub(crate) fetch_bit_xor: bool,
    pub(crate) bit_and: bool,
    pub(crate) fetch_bit_and: bool,
    pub(crate) min: bool,
    pub(crate) fetch_min: bool,
    pub(crate) max: bool,
    pub(crate) fetch_max: bool,
}

/// Hardware (NIC / shared memory atomic) min/max is only used for integer element types:
/// floats have NaN semantics (`val < stored`) that provider min/max ops do not guarantee,
/// so floats always take the active message (CPU compare-and-replace) path.
pub(crate) fn minmax_hw_type_ok<T: 'static>() -> bool {
    let id = std::any::TypeId::of::<T>();
    id != std::any::TypeId::of::<f32>() && id != std::any::TypeId::of::<f64>()
}

#[derive(crate::Deserialize, crate::Serialize, Clone, Copy, Debug, Default)]
pub(crate) struct UnsafeCollectiveSupport {
    pub(crate) barrier: bool,
    pub(crate) broadcast: bool,
    pub(crate) alltoall: bool,
    pub(crate) all_sum: bool,
    pub(crate) all_prod: bool,
    pub(crate) all_min: bool,
    pub(crate) all_max: bool,
    pub(crate) all_bit_or: bool,
    pub(crate) all_bit_xor: bool,
    pub(crate) all_bit_and: bool,
    pub(crate) allgather: bool,
    pub(crate) sum_scatter: bool,
    pub(crate) prod_scatter: bool,
    pub(crate) min_scatter: bool,
    pub(crate) max_scatter: bool,
    pub(crate) bit_or_scatter: bool,
    pub(crate) bit_xor_scatter: bool,
    pub(crate) bit_and_scatter: bool,
    pub(crate) sum: bool,
    pub(crate) prod: bool,
    pub(crate) min: bool,
    pub(crate) max: bool,
    pub(crate) bit_or: bool,
    pub(crate) bit_xor: bool,
    pub(crate) bit_and: bool,
    pub(crate) scatter: bool,
    pub(crate) gather: bool,
}

impl<T: Remote> Clone for UnsafeArray<T> {
    fn clone(&self) -> Self {
        UnsafeArray {
            inner: self.inner.clone(),
            // SAFETY: `as_base` only reinterprets the same allocation as `T`, and `T: Remote` makes any byte pattern a valid element.
            mem_region: unsafe { self.mem_region.as_base::<T>() },
            atomic_support: self.atomic_support,
            collective_support: self.collective_support,

            phantom: PhantomData,
        }
    }
}

#[lamellar_impl::AmDataRT(Clone, Debug)]
pub struct __UnsafeArraySerde<T> {
    pub(crate) array: UnsafeArrayInner,
    phantom: PhantomData<T>,
}

impl<T: Remote> From<UnsafeArray<T>> for __UnsafeArraySerde<T> {
    fn from(array: UnsafeArray<T>) -> Self {
        Self {
            array: array.inner.clone(),
            phantom: PhantomData,
        }
    }
}

impl<T: Remote> Drop for UnsafeArray<T> {
    fn drop(&mut self) {
        trace!(target: "drop", "drop UnsafeArray");
    }
}

impl<T: Dist> serde::Serialize for UnsafeArray<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        __UnsafeArraySerde::from(self.clone()).serialize(serializer)
    }
}

impl<'de, T: Dist + 'static> serde::Deserialize<'de> for UnsafeArray<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let array: __UnsafeArraySerde<T> = __UnsafeArraySerde::deserialize(deserializer)?;
        let inner = array.array;
        // SAFETY: `as_base` only reinterprets the same allocation as `T`, and `T: Remote` makes any byte pattern a valid element.
        let mem_region = unsafe { inner.data.mem_region.as_base::<T>() };
        let atomic_support =
            UnsafeArray::<T>::detect_atomic_support(inner.data.team.lamellae.comm());
        let collective_support =
            UnsafeArray::<T>::detect_collective_support(inner.data.team.lamellae.comm());

        Ok(UnsafeArray {
            inner,
            mem_region,
            atomic_support,
            collective_support,
            phantom: PhantomData,
        })
    }
}

impl<T: Remote> crate::active_messaging::DarcSerde for UnsafeArray<T> {
    fn ser(&self, num_pes: usize, darcs: &mut Vec<RemotePtr>) {
        self.inner.ser(num_pes, darcs);
    }
}

/// Internal runtime data struct used by the Lamellar runtime for active message serialization.
///
/// The struct is exposed so that active messages and serializers can describe a concrete
/// `UnsafeArray` payload at runtime without requiring the receiver to know the generic
/// parameters ahead of time. It is not intended for direct use in user code.
#[lamellar_impl::AmDataRT(Clone, Debug)]
pub struct __UnsafeByteArray {
    pub(crate) inner: UnsafeArrayInner,
}

impl __UnsafeByteArray {
    /// This PE's local data, reinterpreted as `T`s (the type-erased form of [`UnsafeArray::mut_local_data`]).
    ///
    /// # Safety
    /// Same contract as [`UnsafeArray::mut_local_data`]: no other reference to this PE's local data, from this PE
    /// or written by a remote PE, may be live while the returned slice is. In addition, `T` must be the element
    /// type the array was created with, or `u8` for a byte view: the bytes are reinterpreted, not converted.
    #[doc(hidden)]
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub unsafe fn mut_local_data<T: Dist>(&self) -> &mut [T] {
        // SAFETY: the caller guarantees exclusive access to this PE's local data (this fn's contract).
        let u8_slice = unsafe { self.inner.local_as_mut_slice() };
        // SAFETY: the caller guarantees that `T` is the array's element type, so the
        // buffer holds whole, properly aligned `T`s (checked below in debug builds).
        unsafe {
            debug_assert!(
                u8_slice.as_ptr().cast::<T>().is_aligned(),
                "local data is not aligned for the requested element type"
            );
            debug_assert_eq!(
                u8_slice.len() % std::mem::size_of::<T>(),
                0,
                "local data length is not a whole number of the requested element type"
            );
            std::slice::from_raw_parts_mut(
                u8_slice.as_mut_ptr().cast::<T>(),
                u8_slice.len() / std::mem::size_of::<T>(),
            )
        }
    }
    /// This PE's local data, reinterpreted as `T`s (the type-erased form of [`UnsafeArray::local_data`]).
    ///
    /// # Safety
    /// Same contract as [`UnsafeArray::local_data`], and `T` must be the array's element type or `u8`.
    #[doc(hidden)]
    pub unsafe fn local_data<T: Dist>(&self) -> &[T] {
        // SAFETY: forwarded unchanged to the caller (see # Safety).
        unsafe { self.mut_local_data() }
    }
}

pub(crate) mod private {
    use super::UnsafeArrayData;
    use crate::array::Distribution;
    use crate::darc::Darc;
    #[lamellar_impl::AmDataRT(Clone, Debug)]
    pub struct UnsafeArrayInner {
        pub(crate) data: Darc<UnsafeArrayData>,
        pub(crate) distribution: Distribution,
        pub(crate) orig_elem_per_pe: usize,
        pub(crate) orig_remaining_elems: usize,
        pub(crate) elem_size: usize, //for bytes array will be size of T, for T array will be 1
        pub(crate) offset: usize,    //relative to size of T
        pub(crate) size: usize,      //relative to size of T
        pub(crate) sub: bool,
    }
}
use private::UnsafeArrayInner;

// #[lamellar_impl::AmLocalDataRT(Clone, Debug)]
// pub(crate) struct UnsafeArrayInnerWeak {
//     pub(crate) data: WeakDarc<UnsafeArrayData>,
//     pub(crate) distribution: Distribution,
//     orig_elem_per_pe: usize,
//     orig_remaining_elems: usize, // the number of elements that can't be evenly divided amongst all PES
//     elem_size: usize,            //for bytes array will be size of T, for T array will be 1
//     offset: usize,               //relative to size of T
//     size: usize,                 //relative to size of T
//     sub: bool,
// }

impl<T: Dist + ArrayOps + Default + 'static> UnsafeArray<T> {
    #[doc(alias = "Collective")]
    /// Construct a new UnsafeArray with a length of `array_size` whose data will be layed out with the provided `distribution` on the PE's specified by the `team`.
    /// `team` is commonly a [LamellarWorld][crate::LamellarWorld] or [LamellarTeam] (instance or reference).
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `team` to enter the constructor call otherwise deadlock will occur (i.e. team barriers are being called internally)
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    pub fn new<U: Into<IntoLamellarTeam>>(
        team: U,
        array_size: usize,
        distribution: Distribution,
    ) -> UnsafeArrayHandle<T> {
        // let temp_team = team.into();
        let team = team.into().team.clone();
        UnsafeArrayHandle {
            team: team.clone(),
            launched: false,
            creation_future: Box::pin(UnsafeArray::async_new(
                team,
                array_size,
                distribution,
                DarcMode::UnsafeArray,
            )),
        }
    }

    pub(crate) async fn async_new<U: Into<IntoLamellarTeam>>(
        team: U,
        array_size: usize,
        distribution: Distribution,
        darc_mode: DarcMode,
    ) -> UnsafeArray<T> {
        trace!(target: "new", "beginning async new UnsafeArray");
        let team = team.into().team.clone();
        team.async_barrier().await;
        let task_group = LamellarTaskGroup::new(team.clone());
        let my_pe = team.team_pe_id().expect(
            "an array was created on a PE that is not a member of its team (create_team_from_arch returns Some on every PE of the parent team, members or not: check team_pe_id() before creating an array on it)",
        );
        // the field, not `team.num_pes()`: on a `Darc<LamellarTeamRT>` that method call resolves to `Darc`'s own
        // `LamellarEnv::num_pes`, the PE count of the team the Darc was created over (the parent of a sub-team)
        let num_pes = team.num_pes;
        let full_array_size = std::cmp::max(array_size, num_pes);

        let elem_per_pe = full_array_size / num_pes;
        let remaining_elems = full_array_size % num_pes;
        let mut per_pe_size = elem_per_pe;
        if remaining_elems > 0 {
            per_pe_size += 1
        }
        let array_counters = Arc::new(AMCounters::new());
        let team_counters: Option<Arc<[Arc<AMCounters>]>> = {
            let base = team.counters();
            let inner = base.as_deref().unwrap_or(&[]);
            let mut v = inner.to_vec();
            v.push(array_counters.clone());
            Some(Arc::from(v))
        };
        let rmr_t: MemoryRegion<T> = if team.num_world_pes == team.num_pes {
            MemoryRegion::new(
                per_pe_size,
                &team.scheduler,
                team_counters,
                &team.lamellae,
                AllocationType::Global,
            )
        } else {
            MemoryRegion::new(
                per_pe_size,
                &team.scheduler,
                team_counters,
                &team.lamellae,
                AllocationType::Sub(team.get_pes()),
            )
        };

        // SAFETY: default-filling the freshly allocated, exclusively owned local region (through its raw address, as its
        // bytes are not yet valid `T`s); no other PE accesses it before the barrier.
        unsafe {
            if std::mem::needs_drop::<T>() {
                // If `T` needs to be dropped then we have to do this one item at a time, in
                // case one of the intermediate drops does a panic.
                // slice.iter_mut().for_each(write_zeroes);
                panic!("Lamellar Arrays do not yet support elements that impl Drop");
            } else {
                // Otherwise we can be really fast and just fill everthing with zeros.
                // let len = std::mem::size_of_val::<[T]>(
                //     rmr_t.as_mut_slice(), //.expect("data should exist on pe"),
                // );
                // std::ptr::write_bytes(
                //     rmr_t.as_mut_ptr().expect("data should exist on pe") as *mut u8,
                //     0u8,
                //     len,
                // )
                rmr_t.fill_local(T::default());
            }
        }
        // SAFETY: `to_base::<u8>` reinterprets the same allocation as bytes, which is always valid.
        let rmr = unsafe { rmr_t.to_base::<u8>() };

        let data = Darc::async_try_new_with_drop(
            team.clone(),
            UnsafeArrayData {
                mem_region: rmr,
                array_counters,
                team: team.clone(),
                task_group: Arc::new(task_group),
                my_pe,
                num_pes,
                logical_len: array_size,
                req_cnt: Arc::new(AtomicUsize::new(0)),
            },
            darc_mode,
            None,
        )
        .await
        .expect("trying to create array on non team member");
        // SAFETY: `as_base` only reinterprets the same allocation as `T`, and `T: Remote` makes any byte pattern a valid element.
        let mem_region = unsafe { data.mem_region.as_base::<T>() };
        let array = UnsafeArray {
            inner: UnsafeArrayInner {
                data,
                distribution,
                orig_elem_per_pe: elem_per_pe,
                orig_remaining_elems: remaining_elems,
                elem_size: std::mem::size_of::<T>(),
                offset: 0,             //relative to size of T
                size: full_array_size, //relative to size of T
                sub: false,
            },
            mem_region,
            atomic_support: Self::detect_atomic_support(team.lamellae.comm()),
            collective_support: Self::detect_collective_support(team.lamellae.comm()),
            phantom: PhantomData,
        };

        trace!(target: "new", "finished async new UnsafeArray");
        if full_array_size != array_size {
            println!(
                "WARNING: Array size {array_size} is less than number of pes {full_array_size}, each PE will not contain data"
            );
            array.sub_array(0..array_size)
        } else {
            array
        }
    }
}
impl<T: Dist + 'static> UnsafeArray<T> {
    pub(crate) fn detect_atomic_support(comm: &crate::lamellae::Comm) -> UnsafeAtomicOpSupport {
        UnsafeAtomicOpSupport {
            load: comm.atomic_op_avail::<T>(AtomicOpType::Read),
            store: comm.atomic_op_avail::<T>(AtomicOpType::Write),
            swap: comm.atomic_op_avail::<T>(AtomicOpType::Write),
            cas: comm.atomic_op_avail::<T>(AtomicOpType::Cas),
            add: comm.atomic_op_avail::<T>(AtomicOpType::Sum),
            fetch_add: comm.atomic_op_avail::<T>(AtomicOpType::FetchSum),
            prod: comm.atomic_op_avail::<T>(AtomicOpType::Prod),
            fetch_prod: comm.atomic_op_avail::<T>(AtomicOpType::FetchProd),
            bit_or: comm.atomic_op_avail::<T>(AtomicOpType::BitOr),
            fetch_bit_or: comm.atomic_op_avail::<T>(AtomicOpType::FetchBitOr),
            bit_xor: comm.atomic_op_avail::<T>(AtomicOpType::BitXor),
            fetch_bit_xor: comm.atomic_op_avail::<T>(AtomicOpType::FetchBitXor),
            bit_and: comm.atomic_op_avail::<T>(AtomicOpType::BitAnd),
            fetch_bit_and: comm.atomic_op_avail::<T>(AtomicOpType::FetchBitAnd),
            min: minmax_hw_type_ok::<T>() && comm.atomic_op_avail::<T>(AtomicOpType::Min),
            fetch_min: minmax_hw_type_ok::<T>()
                && comm.atomic_op_avail::<T>(AtomicOpType::FetchMin),
            max: minmax_hw_type_ok::<T>() && comm.atomic_op_avail::<T>(AtomicOpType::Max),
            fetch_max: minmax_hw_type_ok::<T>()
                && comm.atomic_op_avail::<T>(AtomicOpType::FetchMax),
        }
    }

    pub(crate) fn detect_collective_support(
        comm: &crate::lamellae::Comm,
    ) -> UnsafeCollectiveSupport {
        UnsafeCollectiveSupport {
            barrier: comm.collective_avail::<()>(CollectiveOpKind::Barrier),
            broadcast: comm.collective_avail::<T>(CollectiveOpKind::Broadcast),
            alltoall: comm.collective_avail::<T>(CollectiveOpKind::AllToAll),
            all_sum: comm.collective_avail::<T>(CollectiveOpKind::AllReduce(ReduceOp::Sum)),
            all_prod: comm.collective_avail::<T>(CollectiveOpKind::AllReduce(ReduceOp::Prod)),
            all_min: comm.collective_avail::<T>(CollectiveOpKind::AllReduce(ReduceOp::Min)),
            all_max: comm.collective_avail::<T>(CollectiveOpKind::AllReduce(ReduceOp::Max)),
            all_bit_or: comm.collective_avail::<T>(CollectiveOpKind::AllReduce(ReduceOp::BitOr)),
            all_bit_xor: comm.collective_avail::<T>(CollectiveOpKind::AllReduce(ReduceOp::BitXor)),
            all_bit_and: comm.collective_avail::<T>(CollectiveOpKind::AllReduce(ReduceOp::BitAnd)),
            allgather: comm.collective_avail::<T>(CollectiveOpKind::AllGather),
            sum_scatter: comm.collective_avail::<T>(CollectiveOpKind::ReduceScatter(ReduceOp::Sum)),
            prod_scatter: comm
                .collective_avail::<T>(CollectiveOpKind::ReduceScatter(ReduceOp::Prod)),
            min_scatter: comm.collective_avail::<T>(CollectiveOpKind::ReduceScatter(ReduceOp::Min)),
            max_scatter: comm.collective_avail::<T>(CollectiveOpKind::ReduceScatter(ReduceOp::Max)),
            bit_or_scatter: comm
                .collective_avail::<T>(CollectiveOpKind::ReduceScatter(ReduceOp::BitOr)),
            bit_xor_scatter: comm
                .collective_avail::<T>(CollectiveOpKind::ReduceScatter(ReduceOp::BitXor)),
            bit_and_scatter: comm
                .collective_avail::<T>(CollectiveOpKind::ReduceScatter(ReduceOp::BitAnd)),
            sum: comm.collective_avail::<T>(CollectiveOpKind::Reduce(ReduceOp::Sum)),
            prod: comm.collective_avail::<T>(CollectiveOpKind::Reduce(ReduceOp::Prod)),
            min: comm.collective_avail::<T>(CollectiveOpKind::Reduce(ReduceOp::Min)),
            max: comm.collective_avail::<T>(CollectiveOpKind::Reduce(ReduceOp::Max)),
            bit_or: comm.collective_avail::<T>(CollectiveOpKind::Reduce(ReduceOp::BitOr)),
            bit_xor: comm.collective_avail::<T>(CollectiveOpKind::Reduce(ReduceOp::BitXor)),
            bit_and: comm.collective_avail::<T>(CollectiveOpKind::Reduce(ReduceOp::BitAnd)),
            scatter: comm.collective_avail::<T>(CollectiveOpKind::Scatter),
            gather: comm.collective_avail::<T>(CollectiveOpKind::Gather),
        }
    }
    #[doc(alias("One-sided", "onesided"))]
    /// Change the distribution this array handle uses to index into the data of the array.
    ///
    /// # One-sided Operation
    /// This is a one-sided call and does not redistribute or modify the actual data, it simply changes how the array is indexed for this particular handle.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    /// // do something interesting... or not
    /// let block_view = array.clone().use_distribution(Distribution::Block);
    ///```
    pub fn use_distribution(mut self, distribution: Distribution) -> Self {
        self.inner.distribution = distribution;
        self
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Return the calling PE's local data as an immutable slice
    ///
    /// # Safety
    /// While the returned slice is alive nothing may write this PE's local data: no mutable local slice on this PE, and
    /// no element operation or RDMA `put` from any PE. UnsafeArray does not check any of this; breaking it is
    /// undefined behaviour.
    ///
    /// # One-sided Operation
    /// Only returns local data on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// unsafe {
    ///     let slice = array.local_as_slice();
    ///     println!("PE{my_pe} data: {slice:?}");
    /// }
    ///```
    pub unsafe fn local_as_slice(&self) -> &[T] {
        // SAFETY: `local_raw_slice` is this PE's live local elements (the range `local_as_mut_slice` covers), and the
        // caller upholds this fn's contract that nothing writes them while the slice lives. Going through the raw
        // pointer forms no `&mut`, so several concurrent readers no longer each create one over the same memory.
        unsafe { &*self.local_raw_slice() }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Return the calling PE's local data as a mutable slice
    ///
    /// # Safety
    /// The returned slice is a `&mut` to this PE's local data, so while it is alive no other reference to that data may
    /// exist or be created: not from a second call to this or any other local-data function (`local_as_slice`,
    /// `local_data`, local iterators or chunks), and not from element operations or RDMA `put`/`get` by any PE, which
    /// access the same memory. UnsafeArray does not check any of this; breaking it is undefined behaviour.
    ///
    /// # One-sided Operation
    /// Only returns local data on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// unsafe {
    ///     let slice =  array.local_as_mut_slice();
    ///     for elem in slice{
    ///         *elem += 1;
    ///     }
    /// }
    ///```
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub unsafe fn local_as_mut_slice(&self) -> &mut [T] {
        // SAFETY: the caller upholds this fn's contract on aliasing and concurrent access to local data.
        let u8_slice = unsafe { self.inner.local_as_mut_slice() };
        // SAFETY: `u8_slice` is this PE's local region of `T: Dist` elements, so the pointer is valid for
        // `len / size_of::<T>()` whole `T`s; the caller accepts the aliasing contract.
        unsafe {
            std::slice::from_raw_parts_mut(
                u8_slice.as_mut_ptr().cast::<T>(),
                u8_slice.len() / std::mem::size_of::<T>(),
            )
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Return the calling PE's local data as an immutable slice
    ///
    /// # Safety
    /// While the returned slice is alive nothing may write this PE's local data: no mutable local slice on this PE, and
    /// no element operation or RDMA `put` from any PE. UnsafeArray does not check any of this; breaking it is
    /// undefined behaviour.
    ///
    /// # One-sided Operation
    /// Only returns local data on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    /// unsafe {
    ///     let slice = array.local_data();
    ///     println!("PE{my_pe} data: {slice:?}");
    /// }
    ///```
    pub unsafe fn local_data(&self) -> &[T] {
        // SAFETY: the caller guarantees nothing writes the local data while the slice lives (this fn's contract),
        // which is what `local_as_slice` needs. It builds the shared slice from the raw local pointer; the old
        // `local_as_mut_slice` formed a `&mut` per call, so the concurrent readers this contract allows each made one.
        unsafe { self.local_as_slice() }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Return the calling PE's local data as a mutable slice
    ///
    /// # Safety
    /// The returned slice is a `&mut` to this PE's local data, so while it is alive no other reference to that data may
    /// exist or be created: not from a second call to this or any other local-data function (`local_as_slice`,
    /// `local_data`, local iterators or chunks), and not from element operations or RDMA `put`/`get` by any PE, which
    /// access the same memory. UnsafeArray does not check any of this; breaking it is undefined behaviour.
    ///
    /// # One-sided Operation
    /// Only returns local data on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// unsafe {
    ///     let slice = array.mut_local_data();
    ///     for elem in slice{
    ///         *elem += 1;
    ///     }
    /// }
    ///```
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub unsafe fn mut_local_data(&self) -> &mut [T] {
        // SAFETY: the caller upholds this fn's contract on aliasing and concurrent access to local data.
        unsafe { self.local_as_mut_slice() }
    }

    /// Raw slice pointer to this PE's local elements: the same memory and length as
    /// [`local_as_mut_slice`](Self::local_as_mut_slice), but no reference is formed. The atomic array types use it so
    /// that element operations on different threads, which access the memory only through atomics or under a lock,
    /// do not each hold a `&mut [T]` over the whole local data (which would alias).
    /// Element-wise view of this PE's local data for the operation handlers (see [`__LocalElems`]).
    ///
    /// # Safety
    /// No element accessed through the view may be accessed concurrently by anything else during that access (the
    /// caller contract of the unsafe element operations).
    #[doc(hidden)]
    pub unsafe fn __local_elems(&self) -> crate::array::__LocalElems<'_, T> {
        let slice = self.local_raw_slice();
        // SAFETY: `slice` is this PE's live local elements, which outlive the borrow of `self`; per-element
        // exclusivity is this fn's caller contract.
        unsafe { crate::array::__LocalElems::__new(slice.cast::<T>(), slice.len()) }
    }

    pub(crate) fn local_raw_slice(&self) -> *mut [T] {
        let len = self.inner.num_elems_local() * self.inner.elem_size / std::mem::size_of::<T>();
        std::ptr::slice_from_raw_parts_mut(self.local_as_mut_ptr(), len)
    }

    pub(crate) fn local_as_mut_ptr(&self) -> *mut T {
        // SAFETY: `local_as_mut_ptr` only requires the UnsafeArray access contract; this wrapper returns a raw pointer and dereferences nothing.
        let u8_ptr = unsafe { self.inner.local_as_mut_ptr() };
        u8_ptr.cast::<T>()
    }

    /// Return the index range with respect to the original array over which this array handle represents)
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// assert_eq!(array.sub_array_range(),(0..100));
    ///
    /// let sub_array = array.sub_array(25..75);
    /// assert_eq!(sub_array.sub_array_range(),(25..75));
    ///```
    pub fn sub_array_range(&self) -> std::ops::Range<usize> {
        self.inner.offset..(self.inner.offset + self.inner.size)
    }

    pub(crate) fn team_rt(&self) -> Darc<LamellarTeamRT> {
        self.inner.data.team.clone()
    }

    // The array API names PEs by their rank in the array's team, but the memory region (the allocation under it) is addressed by
    // world PE; for the world team the two are the same.
    // The collectives of this array: each runs the backend's native implementation when it has one for the element type and
    // the put/get algorithms (`array/collective/algorithm.rs`) when it does not, over the array's own region and sync
    // allocation (the same choice the region collectives make).
    pub(crate) fn region_collective(
        &self,
    ) -> crate::memregion::collective_manual::RegionCollective<T> {
        use crate::memregion::collective_manual::{ArrayRegionSource, RegionCollective};
        let data = &self.inner.data;
        RegionCollective::for_array(
            // SAFETY: `as_base` only reinterprets the same allocation as `T`, and `T: Remote` makes any byte pattern a valid element.
            unsafe { data.mem_region.as_base::<T>() },
            // SAFETY: `as_base` only reinterprets the same allocation as `T`, and `T: Remote` makes any byte pattern a valid element.
            ArrayRegionSource::new(unsafe { data.mem_region.as_base::<T>() }, data.team.clone()),
            self.inner.local_start_index_for_pe(data.my_pe),
        )
    }

    // `region_collective` for the gathers, which every PE may call with a different length: on an array whose PEs hold
    // different numbers of elements they run as the put/get algorithms, which check that the lengths agree (LI-08).
    pub(crate) fn gather_collective(
        &self,
    ) -> crate::memregion::collective_manual::RegionCollective<T> {
        self.region_collective()
            .with_uneven_counts(self.inner.local_counts_differ())
    }

    pub(crate) fn world_pe(&self, team_pe: usize) -> usize {
        let team = &self.inner.data.team;
        if team.num_pes == team.num_world_pes {
            team_pe
        } else {
            team.arch
                .world_pe(team_pe)
                .expect("the PE is in the array's team")
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) async fn await_all(&self) {
        self.inner.data.team.lamellae.comm().wait_all(); //wait on operations from all threads
        let am_counters = self.inner.data.array_counters.clone();

        let mut temp_now = Instant::now();
        let mut orig_reqs = am_counters.send_req_cnt.load(Ordering::SeqCst);
        let mut orig_launched = am_counters.launched_req_cnt.load(Ordering::SeqCst);
        let mut done = false;
        while !done {
            while self.team().panic.load(Ordering::SeqCst) == 0
                && ((am_counters.outstanding_reqs.load(Ordering::SeqCst) > 0)
                    || orig_reqs != am_counters.send_req_cnt.load(Ordering::SeqCst)
                    || orig_launched != am_counters.launched_req_cnt.load(Ordering::SeqCst))
            {
                orig_reqs = am_counters.send_req_cnt.load(Ordering::SeqCst);
                orig_launched = am_counters.launched_req_cnt.load(Ordering::SeqCst);
                crate::utils::yield_now().await;
                if temp_now.elapsed().as_secs_f64() > config().deadlock_warning_timeout {
                    println!(
                        "in darc await_all mype: {:?} cnt: {:?} {:?}",
                        self.team_rt().world_pe,
                        am_counters.send_req_cnt.load(Ordering::SeqCst),
                        am_counters.outstanding_reqs.load(Ordering::SeqCst),
                    );
                    temp_now = Instant::now();
                }
            }
            if am_counters.send_req_cnt.load(Ordering::SeqCst)
                != am_counters.launched_req_cnt.load(Ordering::SeqCst)
            {
                if am_counters.outstanding_reqs.load(Ordering::SeqCst) > 0
                    || orig_reqs != am_counters.send_req_cnt.load(Ordering::SeqCst)
                    || orig_launched != am_counters.launched_req_cnt.load(Ordering::SeqCst)
                {
                    continue;
                }
                println!(
                    "in darc await_all mype: {:?} cnt: {:?} {:?} {:?}",
                    self.team_rt().world_pe,
                    am_counters.send_req_cnt.load(Ordering::SeqCst),
                    am_counters.outstanding_reqs.load(Ordering::SeqCst),
                    am_counters.launched_req_cnt.load(Ordering::SeqCst)
                );
                RuntimeWarning::UnspawnedTask(
                    "`await_all` before all tasks/active messages have been spawned",
                )
                .print();
            }
            done = true;
        }

        self.inner.data.task_group.await_all().await;
    }

    pub(crate) async fn await_on_outstanding(&self, mode: DarcMode) {
        self.await_all().await;
        let array_darc = self.inner.data.clone();
        array_darc.block_on_outstanding(mode, 1).await;
    }

    #[doc(alias = "Collective")]
    /// Convert this UnsafeArray into a (safe) [ReadOnlyArray]
    ///
    /// This is a collective and blocking function which will only return when there is at most a single reference on each PE
    /// to this Array, and that reference is currently calling this function.
    ///
    /// When it returns, it is gauranteed that there are only  `ReadOnlyArray` handles to the underlying data
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `array` to enter the call otherwise deadlock will occur (i.e. team barriers are being called internally)
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let read_only_array = array.into_read_only().block();
    ///```
    ///
    /// # Warning
    /// Because this call blocks there is the possibility for deadlock to occur, as highlighted below:
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let array1 = array.clone();
    /// let mut_slice = unsafe {array1.local_as_mut_slice()};
    ///
    /// // no borrows to this specific instance (array) so it can enter the "into_read_only" call
    /// // but array1 will not be dropped until after mut_slice is dropped.
    /// // Given the ordering of these calls we will get stuck in "into_read_only" as it
    /// // waits for the reference count to go down to "1" (but we will never be able to drop mut_slice/array1).
    /// let ro_array = array.into_read_only().block();
    /// ro_array.print();
    /// println!("{mut_slice:?}");
    ///```
    /// Instead we would want to do something like:
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let array1 = array.clone();
    /// let slice = unsafe {array1.local_data()};
    ///
    /// // do something interesting with the slice and then manually drop the slice and array1 to ensure the reference count for array is 1.
    /// println!("{:?}",slice[0]);
    /// drop(slice);
    /// drop(array1);
    /// // now we can call into_read_only and it will not deadlock
    /// let ro_array = array.into_read_only().block();
    /// ro_array.print();
    ///```
    pub fn into_read_only(self) -> IntoReadOnlyArrayHandle<T> {
        IntoReadOnlyArrayHandle {
            team: self.team_rt(),
            launched: false,
            outstanding_future: Box::pin(self.async_into()),
        }
    }

    #[doc(alias = "Collective")]
    /// Convert this UnsafeArray into a (safe) [LocalLockArray]
    ///
    /// This is a collective and blocking function which will only return when there is at most a single reference on each PE
    /// to this Array, and that reference is currently calling this function.
    ///
    /// When it returns, it is gauranteed that there are only `LocalLockArray` handles to the underlying data
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `array` to enter the call otherwise deadlock will occur (i.e. team barriers are being called internally)
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let local_lock_array = array.into_local_lock().block();
    ///```
    /// # Warning
    /// Because this call blocks there is the possibility for deadlock to occur, as highlighted below:
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let array1 = array.clone();
    /// let mut_slice = unsafe {array1.local_as_mut_slice()};
    ///
    /// // no borrows to this specific instance (array) so it can enter the "into_local_lock" call
    /// // but array1 will not be dropped until after mut_slice is dropped.
    /// // Given the ordering of these calls we will get stuck in "into_local_lock" as it
    /// // waits for the reference count to go down to "1" (but we will never be able to drop mut_slice/array1).
    /// let local_lock_array = array.into_local_lock().block();
    /// local_lock_array.print();
    /// println!("{mut_slice:?}");
    ///```
    /// Instead we would want to do something like:
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let array1 = array.clone();
    /// let slice = unsafe {array1.local_data()};
    ///
    /// // do something interesting with the slice and then manually drop the slice and array1 to ensure the reference count for array is 1.
    /// println!("{:?}",slice[0]);
    /// drop(slice);
    /// drop(array1);
    /// // now we can call into_local_lock and it will not deadlock
    /// let local_lock_array = array.into_local_lock().block();
    /// local_lock_array.print();
    ///```
    pub fn into_local_lock(self) -> IntoLocalLockArrayHandle<T> {
        IntoLocalLockArrayHandle {
            team: self.team_rt(),
            launched: false,
            outstanding_future: Box::pin(self.async_into()),
        }
    }

    #[doc(alias = "Collective")]
    /// Convert this UnsafeArray into a (safe) [GlobalLockArray]
    ///
    /// This is a collective and blocking function which will only return when there is at most a single reference on each PE
    /// to this Array, and that reference is currently calling this function.
    ///
    /// When it returns, it is gauranteed that there are only `GlobalLockArray` handles to the underlying data
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `array` to enter the call otherwise deadlock will occur (i.e. team barriers are being called internally)
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let global_lock_array = array.into_global_lock().block();
    ///```
    /// # Warning
    /// Because this call blocks there is the possibility for deadlock to occur, as highlighted below:
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let array1 = array.clone();
    /// let slice = unsafe {array1.local_data()};
    ///
    /// // no borrows to this specific instance (array) so it can enter the "into_global_lock" call
    /// // but array1 will not be dropped until after mut_slice is dropped.
    /// // Given the ordering of these calls we will get stuck in "into_global_lock" as it
    /// // waits for the reference count to go down to "1" (but we will never be able to drop slice/array1).
    /// let global_lock_array = array.into_global_lock().block();
    /// global_lock_array.print();
    /// println!("{slice:?}");
    ///```
    /// Instead we would want to do something like:
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let array1 = array.clone();
    /// let slice = unsafe {array1.local_data()};
    ///
    /// // do something interesting with the slice and then manually drop the slice and array1 to ensure the reference count for array is 1.
    /// println!("{:?}",slice[0]);
    /// drop(slice);
    /// drop(array1);
    /// // now we can call into_global_lock and it will not deadlock
    /// let global_lock_array = array.into_global_lock().block();
    /// global_lock_array.print();
    ///```
    pub fn into_global_lock(self) -> IntoGlobalLockArrayHandle<T> {
        IntoGlobalLockArrayHandle {
            team: self.team_rt(),
            launched: false,
            outstanding_future: Box::pin(self.async_into()),
        }
    }

    pub(crate) fn async_barrier(&self) -> BarrierHandle {
        self.inner.data.team.async_barrier()
    }
}

impl<T: Dist + 'static> UnsafeArray<T> {
    #[doc(alias = "Collective")]
    /// Convert this UnsafeArray into a (safe) [AtomicArray]
    ///
    /// This is a collective and blocking function which will only return when there is at most a single reference on each PE
    /// to this Array, and that reference is currently calling this function.
    ///
    /// When it returns, it is gauranteed that there are only `AtomicArray` handles to the underlying data
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `array` to enter the call otherwise deadlock will occur (i.e. team barriers are being called internally)
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let atomic_array = array.into_atomic().block();
    ///```
    /// # Warning
    /// Because this call blocks there is the possibility for deadlock to occur, as highlighted below:
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let array1 = array.clone();
    /// let mut_slice = unsafe {array1.local_as_mut_slice()};
    ///
    /// // no borrows to this specific instance (array) so it can enter the "into_atomic" call
    /// // but array1 will not be dropped until after mut_slice is dropped.
    /// // Given the ordering of these calls we will get stuck in "into_atomic" as it
    /// // waits for the reference count to go down to "1" (but we will never be able to drop mut_slice/array1).
    /// let atomic_array = array.into_atomic().block();
    /// atomic_array.print();
    /// println!("{mut_slice:?}");
    ///```
    /// Instead we would want to do something like:
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world,100,Distribution::Cyclic).block();
    ///
    /// let array1 = array.clone();
    /// let slice = unsafe {array1.local_data()};
    ///
    /// // do something interesting with the slice and then manually drop the slice and array1 to ensure the reference count for array is 1.
    /// println!("{:?}",slice[0]);
    /// drop(slice);
    /// drop(array1);
    /// // now we can call into_atomic and it will not deadlock
    /// let atomic_array = array.into_atomic().block();
    /// atomic_array.print();
    ///```
    pub fn into_atomic(self) -> IntoAtomicArrayHandle<T> {
        IntoAtomicArrayHandle {
            team: self.team_rt(),
            launched: false,
            outstanding_future: Box::pin(self.async_into()),
        }
    }

    /// Convert this array into a strict [NetworkAtomicArray], where every element update is performed by the NIC.
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the array to await/block the handle, otherwise deadlock will occur.
    pub fn into_network_atomic(self) -> IntoNetworkAtomicArrayHandle<T> {
        IntoNetworkAtomicArrayHandle {
            team: self.team_rt(),
            launched: false,
            outstanding_future: Box::pin(self.async_into()),
        }
    }
}

impl<T: Dist + ArrayOps + Default> TeamFrom<(Vec<T>, Distribution)> for UnsafeArray<T> {
    fn team_from(input: (Vec<T>, Distribution), team: &Arc<LamellarTeam>) -> Self {
        let (vals, distribution) = input;
        let input = (&vals, distribution);
        TeamInto::team_into(input, team)
    }
}

impl<T: Dist + ArrayOps + Default> AsyncTeamFrom<(Vec<T>, Distribution)> for UnsafeArray<T> {
    async fn team_from(input: (Vec<T>, Distribution), team: &Arc<LamellarTeam>) -> Self {
        let (local_vals, distribution) = input;
        let team = team.team.clone();
        team.async_barrier().await;
        let local_sizes = UnsafeArray::<usize>::async_new(
            team.clone(),
            team.num_pes,
            Distribution::Block,
            crate::darc::DarcMode::UnsafeArray,
        )
        .await;
        // SAFETY: the freshly created `local_sizes` array is only accessed by this PE until the following barrier.
        unsafe {
            local_sizes.local_as_mut_slice()[0] = local_vals.len();
        }
        team.async_barrier().await;
        let mut size = 0;
        let mut my_start = 0;
        let my_pe = team.team_pe.expect("pe not part of team");
        // SAFETY: the one-sided iteration runs after the barrier, when no PE is mutating `local_sizes`.
        unsafe {
            local_sizes
                .buffered_onesided_iter(team.num_pes)
                .into_stream()
                .enumerate()
                .for_each(|(i, local_size)| {
                    size += local_size;
                    if i < my_pe {
                        my_start += local_size;
                    }
                    future::ready(())
                })
                .await;
        }
        let array = UnsafeArray::<T>::async_new(
            team.clone(),
            size,
            distribution,
            crate::darc::DarcMode::UnsafeArray,
        )
        .await;
        if !local_vals.is_empty() {
            // SAFETY: `my_start` plus `local_vals.len()` lies within the new array's size (sum of all PE contributions).
            unsafe { array.put_buffer(my_start, local_vals).await };
        }
        team.async_barrier().await;
        array
    }
}

impl<T: Dist + ArrayOps + Default> TeamFrom<(&Vec<T>, Distribution)> for UnsafeArray<T> {
    fn team_from(input: (&Vec<T>, Distribution), team: &Arc<LamellarTeam>) -> Self {
        let (local_vals, distribution) = input;
        let team = team.team.clone();
        let local_sizes =
            UnsafeArray::<usize>::new(team.clone(), team.num_pes, Distribution::Block).block();
        // SAFETY: the freshly created `local_sizes` array is only accessed by this PE until the following barrier.
        unsafe {
            local_sizes.local_as_mut_slice()[0] = local_vals.len();
        }
        local_sizes.barrier();
        let mut size = 0;
        let mut my_start = 0;
        let my_pe = team.team_pe.expect("pe not part of team");
        // SAFETY: the one-sided iteration runs after the barrier, when no PE is mutating `local_sizes`.
        unsafe {
            local_sizes
                .buffered_onesided_iter(team.num_pes)
                .into_iter()
                .enumerate()
                .for_each(|(i, local_size)| {
                    size += local_size;
                    if i < my_pe {
                        my_start += local_size;
                    }
                });
        }
        let array = UnsafeArray::<T>::new(team.clone(), size, distribution).block();
        if !local_vals.is_empty() {
            // SAFETY: `my_start` plus `local_vals.len()` lies within the new array's size (sum of all PE contributions).
            array.block_on(unsafe { array.put_buffer(my_start, local_vals) });
        }
        array.barrier();
        array
    }
}

impl<T: Dist> AsyncFrom<AtomicArray<T>> for UnsafeArray<T> {
    async fn async_from(array: AtomicArray<T>) -> Self {
        match array {
            AtomicArray::NativeAtomicArray(array) => UnsafeArray::<T>::async_from(array).await,
            AtomicArray::GenericAtomicArray(array) => UnsafeArray::<T>::async_from(array).await,
        }
    }
}

impl<T: Dist> AsyncFrom<NativeAtomicArray<T>> for UnsafeArray<T> {
    async fn async_from(array: NativeAtomicArray<T>) -> Self {
        array
            .array
            .await_on_outstanding(DarcMode::UnsafeArray)
            .await;
        array.array
    }
}

impl<T: Dist> AsyncFrom<GenericAtomicArray<T>> for UnsafeArray<T> {
    async fn async_from(array: GenericAtomicArray<T>) -> Self {
        array
            .array
            .await_on_outstanding(DarcMode::UnsafeArray)
            .await;
        array.array
    }
}

impl<T: Dist> AsyncFrom<LocalLockArray<T>> for UnsafeArray<T> {
    async fn async_from(array: LocalLockArray<T>) -> Self {
        array
            .array
            .await_on_outstanding(DarcMode::UnsafeArray)
            .await;
        array.array.clone()
    }
}

impl<T: Dist> AsyncFrom<GlobalLockArray<T>> for UnsafeArray<T> {
    async fn async_from(array: GlobalLockArray<T>) -> Self {
        array
            .array
            .await_on_outstanding(DarcMode::UnsafeArray)
            .await;
        array.array
    }
}

impl<T: Dist> AsyncFrom<ReadOnlyArray<T>> for UnsafeArray<T> {
    async fn async_from(array: ReadOnlyArray<T>) -> Self {
        array
            .array
            .await_on_outstanding(DarcMode::UnsafeArray)
            .await;
        array.array
    }
}

impl<T: Dist> AsyncFrom<NetworkAtomicArray<T>> for UnsafeArray<T> {
    async fn async_from(array: NetworkAtomicArray<T>) -> Self {
        array
            .array
            .await_on_outstanding(DarcMode::UnsafeArray)
            .await;
        array.array
    }
}

impl UnsafeArrayInner {
    /// H-5: the byte array → `UnsafeArray<T>` conversions are safe, so they check that `T` has the element size the
    /// array was created with and that this PE's local data is aligned for it; otherwise the typed view would read
    /// and write past or between elements. Panics on a mismatch. (Element validity is the element-type contract's
    /// job, H-6.)
    #[inline]
    fn check_elem_type<T>(&self) {
        let size = std::mem::size_of::<T>();
        let aligned = self
            .data
            .mem_region
            .as_casted_mut_ptr::<u8>()
            .map_or(true, |p| p.cast::<T>().is_aligned());
        if self.elem_size != size || !aligned {
            elem_type_mismatch::<T>(self.elem_size, aligned);
        }
    }
}

#[cold]
#[inline(never)]
fn elem_type_mismatch<T>(elem_size: usize, aligned: bool) -> ! {
    panic!(
        "[LAMELLAR ERROR] a type-erased array was converted to an array of `{}` (size {}, align {}), but its elements \
         are {elem_size} bytes{}; convert it back to the element type it was created with (H-5)",
        std::any::type_name::<T>(),
        std::mem::size_of::<T>(),
        std::mem::align_of::<T>(),
        if aligned {
            ""
        } else {
            " and its local data is not aligned for that type"
        },
    )
}

impl<T: Dist + 'static> From<__UnsafeByteArray> for UnsafeArray<T> {
    fn from(array: __UnsafeByteArray) -> Self {
        let inner = array.inner;
        inner.check_elem_type::<T>();
        // SAFETY: `check_elem_type` confirmed that `T` has the array's element size and that the local data is
        // aligned for it, so `as_base` reinterprets the allocation as whole, aligned `T`s; `T: Remote` makes any byte
        // pattern a valid element.
        let mem_region = unsafe { inner.data.mem_region.as_base::<T>() };
        let atomic_support =
            UnsafeArray::<T>::detect_atomic_support(inner.data.team.lamellae.comm());

        let collective_support =
            UnsafeArray::<T>::detect_collective_support(inner.data.team.lamellae.comm());
        UnsafeArray {
            inner,
            mem_region,
            atomic_support,
            collective_support,
            phantom: PhantomData,
        }
    }
}

impl<T: Dist + 'static> From<&__UnsafeByteArray> for UnsafeArray<T> {
    fn from(array: &__UnsafeByteArray) -> Self {
        array.inner.check_elem_type::<T>();
        // SAFETY: as in `From<__UnsafeByteArray>`: `check_elem_type` confirmed size and alignment, and `T: Remote`
        // makes any byte pattern a valid element.
        let mem_region = unsafe { array.inner.data.mem_region.as_base::<T>() };
        let atomic_support =
            UnsafeArray::<T>::detect_atomic_support(array.inner.data.team.lamellae.comm());
        let collective_support =
            UnsafeArray::<T>::detect_collective_support(array.inner.data.team.lamellae.comm());
        UnsafeArray {
            inner: array.inner.clone(),
            mem_region,
            atomic_support,
            collective_support,
            phantom: PhantomData,
        }
    }
}

impl<T: Dist> From<UnsafeArray<T>> for __UnsafeByteArray {
    fn from(array: UnsafeArray<T>) -> Self {
        __UnsafeByteArray {
            inner: array.inner.clone(),
        }
    }
}

impl<T: Dist> From<&UnsafeArray<T>> for __UnsafeByteArray {
    fn from(array: &UnsafeArray<T>) -> Self {
        __UnsafeByteArray {
            inner: array.inner.clone(),
        }
    }
}

impl<T: Dist> From<UnsafeArray<T>> for LamellarByteArray {
    fn from(array: UnsafeArray<T>) -> Self {
        LamellarByteArray::UnsafeArray(array.into())
    }
}

impl<T: Dist> From<LamellarByteArray> for UnsafeArray<T> {
    fn from(array: LamellarByteArray) -> Self {
        if let LamellarByteArray::UnsafeArray(array) = array {
            array.into()
        } else {
            panic!("Expected LamellarByteArray::UnsafeArray")
        }
    }
}

impl<T: Dist> ArrayExecAm<T> for UnsafeArray<T> {
    fn team_rt(&self) -> Darc<LamellarTeamRT> {
        self.team_rt()
    }
    fn team_counters(&self) -> Arc<AMCounters> {
        self.inner.data.array_counters.clone()
    }
}
impl<T: Dist> LamellarArrayPrivate<T> for UnsafeArray<T> {
    fn inner_array(&self) -> &UnsafeArray<T> {
        self
    }
    fn local_as_ptr(&self) -> *const T {
        self.local_as_mut_ptr()
    }
    fn local_as_mut_ptr(&self) -> *mut T {
        self.local_as_mut_ptr()
    }
    fn pe_for_dist_index(&self, index: usize) -> Option<usize> {
        self.inner.pe_for_dist_index(index)
    }
    fn pe_offset_for_dist_index(&self, pe: usize, index: usize) -> Option<usize> {
        if self.inner.sub {
            self.inner.pe_sub_offset_for_dist_index(pe, index)
        } else {
            self.inner.pe_full_offset_for_dist_index(pe, index)
        }
    }

    unsafe fn into_inner(self) -> UnsafeArray<T> {
        self
    }
    fn as_lamellar_byte_array(&self) -> LamellarByteArray {
        self.clone().into()
    }
}

impl<T: Dist> ActiveMessaging for UnsafeArray<T> {
    type SinglePeAmHandle<R: AmDist> = AmHandle<R>;
    type MultiAmHandle<R: AmDist> = MultiAmHandle<R>;
    type LocalAmHandle<L> = LocalAmHandle<L>;
    fn exec_am_all<F>(&self, am: F) -> Self::MultiAmHandle<F::Output>
    where
        F: RemoteActiveMessage + LamellarAM + Serde + AmDist,
    {
        self.inner
            .data
            .team
            .exec_am_all_tg(am, Some(self.team_counters()))
    }
    fn exec_am_pe<F>(&self, pe: usize, am: F) -> Self::SinglePeAmHandle<F::Output>
    where
        F: RemoteActiveMessage + LamellarAM + Serde + AmDist,
    {
        self.inner
            .data
            .team
            .exec_am_pe_tg(pe, am, Some(self.team_counters()))
    }
    fn exec_am_local<F>(&self, am: F) -> Self::LocalAmHandle<F::Output>
    where
        F: LamellarActiveMessage + LocalAM + 'static,
    {
        self.inner
            .data
            .team
            .exec_am_local_tg(am, Some(self.team_counters()), None)
    }
    //#[tracing::instrument(skip_all, level = "debug")]
    fn wait_all(&self) {
        self.inner.data.team.lamellae.comm().wait_all(); //wait on operations from all threads
        let mut temp_now = Instant::now();
        // Wrapped once around the whole spin loop so a tokio worker thread blocking
        // here doesn't exhaust the whole worker pool.
        let scheduler = self.inner.data.team.scheduler.clone();
        scheduler.block_in_place(|| {
            while self
                .inner
                .data
                .array_counters
                .outstanding_reqs
                .load(Ordering::SeqCst)
                > 0
                || self.inner.data.req_cnt.load(Ordering::SeqCst) > 0
            {
                self.inner.data.team.scheduler.exec_task(); //mmight as well do useful work while we wait
                if temp_now.elapsed().as_secs_f64() > config().deadlock_warning_timeout {
                    println!(
                        "in array wait_all mype: {:?} cnt: {:?} {:?} {:?}",
                        self.inner.data.team.world_pe,
                        self.inner
                            .data
                            .array_counters
                            .send_req_cnt
                            .load(Ordering::SeqCst),
                        self.inner
                            .data
                            .array_counters
                            .outstanding_reqs
                            .load(Ordering::SeqCst),
                        self.inner.data.req_cnt.load(Ordering::SeqCst)
                    );
                    temp_now = Instant::now();
                }
            }
        });
        if self
            .inner
            .data
            .array_counters
            .send_req_cnt
            .load(Ordering::SeqCst)
            != self
                .inner
                .data
                .array_counters
                .launched_req_cnt
                .load(Ordering::SeqCst)
        {
            println!(
                "in array wait_all  cnt: {:?} {:?} {:?}",
                self.inner
                    .data
                    .array_counters
                    .send_req_cnt
                    .load(Ordering::SeqCst),
                self.inner
                    .data
                    .array_counters
                    .outstanding_reqs
                    .load(Ordering::SeqCst),
                self.inner
                    .data
                    .array_counters
                    .launched_req_cnt
                    .load(Ordering::SeqCst)
            );
            RuntimeWarning::UnspawnedTask(
                "`wait_all` on an array before all operations, iterators, etc, created by the array have been spawned",
            )
            .print();
        }
        self.inner.data.task_group.wait_all();
    }
    fn await_all(&self) -> impl Future<Output = ()> + Send {
        self.await_all()
    }
    fn barrier(&self) {
        self.inner.data.team.barrier()
    }
    fn async_barrier(&self) -> BarrierHandle {
        self.inner.data.team.async_barrier()
    }
    fn spawn<F>(&self, f: F) -> LamellarTask<F::Output>
    where
        F: Future<Output: Send> + Send + 'static,
    {
        self.inner.data.team.scheduler.spawn_task(
            f,
            Some(Arc::from([
                self.inner.data.team.world_counters.clone(),
                self.inner.data.team.team_counters.clone(),
                self.inner.data.array_counters.clone(),
            ])),
        )
    }
    fn block_on<F: Future>(&self, f: F) -> F::Output {
        self.inner.data.team.scheduler.block_on(f)
    }
    fn block_on_all<I>(&self, iter: I) -> Vec<<<I as IntoIterator>::Item as Future>::Output>
    where
        I: IntoIterator,
        <I as IntoIterator>::Item: Future + Send + 'static,
        <<I as IntoIterator>::Item as Future>::Output: Send,
    {
        self.inner.data.team.block_on_all(iter)
    }
}

impl<T: Dist> LamellarArray<T> for UnsafeArray<T> {
    fn len(&self) -> usize {
        self.inner.size
    }

    fn num_elems_local(&self) -> usize {
        self.inner.num_elems_local()
    }
    //#[tracing::instrument(skip_all, level = "debug")]
    fn pe_and_offset_for_global_index(&self, index: usize) -> Option<(usize, usize)> {
        if self.inner.sub {
            let pe = self.inner.pe_for_dist_index(index)?;
            let offset = self.inner.pe_sub_offset_for_dist_index(pe, index)?;
            Some((pe, offset))
        } else {
            self.inner.full_pe_and_offset_for_global_index(index)
        }
    }

    fn first_global_index_for_pe(&self, pe: usize) -> Option<usize> {
        self.inner.start_index_for_pe(pe)
    }

    fn last_global_index_for_pe(&self, pe: usize) -> Option<usize> {
        self.inner.end_index_for_pe(pe)
    }
}

impl<T: Dist> UnsafeArray<T> {
    /// Like `pe_and_offset_for_global_index` but always returns the absolute PE-local
    /// memory offset (not sub-array-relative). Required for raw RDMA operations that
    /// address PE memory directly (e.g. `mem_region.get_pe(pe, offset)`).
    pub(crate) fn pe_and_rdma_offset_for_global_index(
        &self,
        index: usize,
    ) -> Option<(usize, usize)> {
        let pe = self.inner.pe_for_dist_index(index)?;
        let offset = self.inner.pe_full_offset_for_dist_index(pe, index)?;
        Some((pe, offset))
    }
}

impl<T: Dist> LamellarEnv for UnsafeArray<T> {
    fn my_pe(&self) -> usize {
        self.inner.data.my_pe
    }

    fn num_pes(&self) -> usize {
        self.inner.data.num_pes
    }

    fn num_threads_per_pe(&self) -> usize {
        self.inner.data.team.num_threads()
    }
    fn world(&self) -> Arc<LamellarTeam> {
        self.inner.data.team.world()
    }
    fn team(&self) -> Arc<LamellarTeam> {
        self.inner.data.team.team()
    }
}

impl<T: Dist> LamellarWrite for UnsafeArray<T> {}
impl<T: Dist> LamellarRead for UnsafeArray<T> {}

impl<T: Dist> SubArray<T> for UnsafeArray<T> {
    type Array = UnsafeArray<T>;
    fn sub_array<R: std::ops::RangeBounds<usize>>(&self, range: R) -> Self::Array {
        let (start, len) = crate::utils::range_to_start_len(range, self.inner.size, "array");
        let mut inner = self.inner.clone();
        inner.offset += start;
        inner.size = len;
        inner.sub = true;
        // SAFETY: `as_base` only reinterprets the same allocation as `T`, and `T: Remote` makes any byte pattern a valid element.
        let mem_region = unsafe { inner.data.mem_region.as_base::<T>() };
        UnsafeArray {
            inner,
            mem_region,
            atomic_support: self.atomic_support,
            collective_support: self.collective_support,
            phantom: PhantomData,
        }
    }
    fn global_index(&self, sub_index: usize) -> usize {
        self.inner.offset + sub_index
    }
}

impl<T: Dist + std::fmt::Debug> UnsafeArray<T> {
    #[doc(alias = "Collective")]
    /// Print the data within a lamellar array
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the array to enter the print call otherwise deadlock will occur (i.e. barriers are being called internally)
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let block_array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
    /// let cyclic_array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// unsafe{
    ///     let _ =block_array.dist_iter_mut().enumerate().for_each(move |(i,elem)| {
    ///         *elem = i;
    ///     }).spawn();
    ///     let _ = cyclic_array.dist_iter_mut().enumerate().for_each(move |(i,elem)| {
    ///         *elem = i;
    ///     }).spawn();
    /// }
    /// world.wait_all();
    /// block_array.print();
    /// println!();
    /// cyclic_array.print();
    ///```
    pub fn print(&self) {
        <UnsafeArray<T> as ArrayPrint<T>>::print(self);
    }
}

impl<T: Dist + std::fmt::Debug> ArrayPrint<T> for UnsafeArray<T> {
    fn print(&self) {
        self.inner.data.team.tasking_barrier(); //TODO: have barrier accept a string so we can print where we are stalling.
        for pe in 0..self.inner.data.num_pes {
            self.inner.data.team.tasking_barrier();
            if self.inner.data.my_pe == pe {
                // SAFETY: debug printing; callers of `print` accept the UnsafeArray aliasing contract.
                println!("[pe {:?} data] {:?}", pe, unsafe { self.local_as_slice() });
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        self.inner.data.team.tasking_barrier();
    }
}

impl<T: Dist + AmDist + 'static> UnsafeArray<T> {
    pub(crate) fn get_reduction_op(
        &self,
        op: &str,
        byte_array: LamellarByteArray,
    ) -> LamellarArcAm {
        REDUCE_OPS
            .get(&(std::any::TypeId::of::<T>(), op))
            .expect("unexpected reduction type")(byte_array, self.inner.data.num_pes)
    }
    pub(crate) fn reduce_data_user(
        &self,
        op: &str,
        byte_array: LamellarByteArray,
    ) -> crate::array::ArrayReduceHandle<T> {
        self.reduce_data(self.get_reduction_op(op, byte_array))
    }
    pub(crate) fn reduce_data(&self, am: LamellarArcAm) -> crate::array::ArrayReduceHandle<T> {
        let raw = if let Ok(my_pe) = self.inner.data.team.team_pe_id() {
            self.inner.data.team.exec_arc_am_pe::<Vec<u8>>(
                my_pe,
                am,
                Some(self.inner.data.array_counters.clone()),
            )
        } else {
            self.inner.data.team.exec_arc_am_pe::<Vec<u8>>(
                0,
                am,
                Some(self.inner.data.array_counters.clone()),
            )
        };
        crate::array::ArrayReduceHandle::new(raw)
    }
}

// This is esentially impl LamellarArrayReduce, but we man to explicity have UnsafeArray expose unsafe functions
impl<T: Dist + AmDist + 'static> UnsafeArray<T> {
    #[doc(alias("One-sided", "onesided"))]
    /// Perform a reduction on the entire distributed array, returning the value to the calling PE.
    ///
    /// Please see the documentation for the [register_reduction] procedural macro for
    /// more details and examples on how to create your own reductions.
    ///
    /// # Safety
    /// Data in UnsafeArrays are always unsafe as there are no protections on how remote PE's or local threads may access this PE's local data.
    /// Any updates to local data are not guaranteed to be Atomic.
    ///
    /// # One-sided Operation
    /// The calling PE is responsible for launching `Reduce` active messages on the other PEs associated with the array.
    /// the returned reduction result is only available on the calling PE
    /// # Note
    /// The future retuned by this function is lazy and does nothing unless awaited, [spawned][AmHandle::spawn] or [blocked on][AmHandle::block]
    /// # Examples
    /// ```
    /// use lamellar::array::prelude::*;
    /// use rand::Rng;
    ///
    /// register_reduction!(unsafe_array_registered_sum, |a,b| a+b, usize);
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let num_pes = world.num_pes();
    /// let array = UnsafeArray::<usize>::new(&world,1000000,Distribution::Block).block();
    /// let array_clone = array.clone();
    /// unsafe { // THIS IS NOT SAFE -- we are randomly updating elements, no protections, updates may be lost... DONT DO THIS
    ///     let req = array.local_iter().for_each(move |_| {
    ///         let index = rand::thread_rng().gen_range(0..array_clone.len());
    ///         let _ = array_clone.add(index,1).spawn(); //randomly at one to an element in the array.
    ///     }).spawn();
    /// }
    /// array.wait_all();
    /// array.barrier();
    /// let sum = unsafe {array.registered_reduce("unsafe_array_registered_sum").block()}; // equivalent to calling array.sum()
    /// //assert_eq!(array.len()*num_pes,sum); // may or may not fail
    ///```
    #[must_use = "this function is lazy and does nothing unless awaited. Either await the returned future, or call 'spawn()' or 'block()' on it "]
    pub unsafe fn registered_reduce(&self, op: &str) -> crate::array::ArrayReduceHandle<T> {
        self.reduce_data_user(op, self.clone().into())
    }
}

impl<T: Dist + AmDist + ElementArithmeticOps + 'static> UnsafeArray<T> {
    #[doc(alias("One-sided", "onesided"))]
    /// Perform a sum reduction on the entire distributed array, returning the value to the calling PE.
    ///
    /// This equivalent to `reduce("sum")`.
    ///
    /// # Safety
    /// Data in UnsafeArrays are always unsafe as there are no protections on how remote PE's or local threads may access this PE's local data.
    /// Any updates to local data are not guaranteed to be Atomic.
    ///
    /// # One-sided Operation
    /// The calling PE is responsible for launching `Sum` active messages on the other PEs associated with the array.
    /// the returned sum reduction result is only available on the calling PE
    /// # Note
    /// The future retuned by this function is lazy and does nothing unless awaited, [spawned][AmHandle::spawn] or [blocked on][AmHandle::block]
    /// # Examples
    /// ```
    /// use lamellar::array::prelude::*;
    /// use rand::Rng;
    /// let world = LamellarWorldBuilder::new().build();
    /// let num_pes = world.num_pes();
    /// let array = UnsafeArray::<usize>::new(&world,1000000,Distribution::Block).block();
    /// let array_clone = array.clone();
    /// unsafe { // THIS IS NOT SAFE -- we are randomly updating elements, no protections, updates may be lost... DONT DO THIS
    ///     let req = array.local_iter().for_each(move |_| {
    ///         let index = rand::thread_rng().gen_range(0..array_clone.len());
    ///         let _ = array_clone.add(index,1).spawn(); //randomly at one to an element in the array.
    ///     }).spawn();
    /// }
    /// array.wait_all();
    /// array.barrier();
    /// let sum = unsafe{array.sum().block()}; //Safe in this instance as we have ensured no updates are currently happening
    /// // assert_eq!(array.len()*num_pes,sum);//this may or may not fail
    ///```
    #[must_use = "this function is lazy and does nothing unless awaited. Either await the returned future, or call 'spawn()' or 'block()' on it "]
    pub unsafe fn sum(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => self.reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                self.clone().into(),
                scalar_type,
                BuiltinOp::Sum,
            ))),
            None => self.reduce_data_user("sum", self.clone().into()),
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Perform a production reduction on the entire distributed array, returning the value to the calling PE.
    ///
    /// This equivalent to `reduce("prod")`.
    ///
    /// # Safety
    /// Data in UnsafeArrays are always unsafe as there are no protections on how remote PE's or local threads may access this PE's local data.
    /// Any updates to local data are not guaranteed to be Atomic.
    ///
    /// # One-sided Operation
    /// The calling PE is responsible for launching `Prod` active messages on the other PEs associated with the array.
    /// the returned prod reduction result is only available on the calling PE
    /// # Note
    /// The future retuned by this function is lazy and does nothing unless awaited, [spawned][AmHandle::spawn] or [blocked on][AmHandle::block]
    /// # Examples
    /// ```
    /// use lamellar::array::prelude::*;
    /// use rand::Rng;
    /// let world = LamellarWorldBuilder::new().build();
    /// let num_pes = world.num_pes();
    /// let array = UnsafeArray::<usize>::new(&world,10,Distribution::Block).block();
    /// unsafe {
    ///     let req = array.dist_iter_mut().enumerate().for_each(move |(i,elem)| {
    ///         *elem = i+1;
    ///     }).spawn();
    /// }
    /// array.print();
    /// array.wait_all();
    /// array.print();
    /// let prod = unsafe{ array.prod().block().expect("array len > 0")};
    /// assert_eq!((1..=array.len()).product::<usize>(),prod);
    ///```
    #[must_use = "this function is lazy and does nothing unless awaited. Either await the returned future, or call 'spawn()' or 'block()' on it "]
    pub unsafe fn prod(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => self.reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                self.clone().into(),
                scalar_type,
                BuiltinOp::Prod,
            ))),
            None => self.reduce_data_user("prod", self.clone().into()),
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Like [`sum`](Self::sum), but each PE may add its local elements in a different order from a left-to-right fold (eight independent
    /// accumulators), which lets the loop vectorise. The result is identical for integers; for floating point it can differ from
    /// `sum` in the last bits, so use it where that is acceptable. The values from the different PEs are still combined in a fixed order.
    ///
    /// # Safety
    /// Same contract as [`sum`](Self::sum): every PE reads its local elements with ordinary, non-atomic loads, so until the
    /// reduction has completed nothing may write any element of the array, from any PE (no element operation, RDMA `put`,
    /// or write through a local mutable slice).
    #[must_use = "this function is lazy and does nothing unless awaited. Either await the returned future, or call 'spawn()' or 'block()' on it "]
    pub unsafe fn sum_fast(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => self.reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                self.clone().into(),
                scalar_type,
                BuiltinOp::SumFast,
            ))),
            None => self.reduce_data_user("sum", self.clone().into()),
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Like [`prod`](Self::prod), but each PE may multiply its local elements in a different order from a left-to-right fold (eight independent
    /// accumulators), which lets the loop vectorise. The result is identical for integers; for floating point it can differ from
    /// `prod` in the last bits, so use it where that is acceptable. The values from the different PEs are still combined in a fixed order.
    ///
    /// # Safety
    /// Same contract as [`prod`](Self::prod): every PE reads its local elements with ordinary, non-atomic loads, so until the
    /// reduction has completed nothing may write any element of the array, from any PE (no element operation, RDMA `put`,
    /// or write through a local mutable slice).
    #[must_use = "this function is lazy and does nothing unless awaited. Either await the returned future, or call 'spawn()' or 'block()' on it "]
    pub unsafe fn prod_fast(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => self.reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                self.clone().into(),
                scalar_type,
                BuiltinOp::ProdFast,
            ))),
            None => self.reduce_data_user("prod", self.clone().into()),
        }
    }
}

impl<T: Dist + AmDist + ElementComparePartialEqOps + 'static> UnsafeArray<T> {
    #[doc(alias("One-sided", "onesided"))]
    /// Find the max element in the entire destributed array, returning to the calling PE
    ///
    /// This equivalent to `reduce("max")`.
    ///
    /// # Safety
    /// Data in UnsafeArrays are always unsafe as there are no protections on how remote PE's or local threads may access this PE's local data.
    /// Any updates to local data are not guaranteed to be Atomic.
    ///
    /// # One-sided Operation
    /// The calling PE is responsible for launching `Max` active messages on the other PEs associated with the array.
    /// the returned max reduction result is only available on the calling PE
    /// # Note
    /// The future retuned by this function is lazy and does nothing unless awaited, [spawned][AmHandle::spawn] or [blocked on][AmHandle::block]
    /// # Examples
    /// ```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let num_pes = world.num_pes();
    /// let array = UnsafeArray::<usize>::new(&world,10,Distribution::Block).block();
    /// let array_clone = array.clone();
    /// let _ = unsafe{array.dist_iter_mut().enumerate().for_each(|(i,elem)| *elem = i*2).spawn()}; //safe as we are accessing in a data parallel fashion
    /// array.wait_all();
    /// array.barrier();
    /// let max_req = unsafe{array.max()}; //Safe in this instance as we have ensured no updates are currently happening
    /// let max = max_req.block().expect("array len > 0");
    /// assert_eq!((array.len()-1)*2,max);
    ///```
    #[must_use = "this function is lazy and does nothing unless awaited. Either await the returned future, or call 'spawn()' or 'block()' on it "]
    pub unsafe fn max(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => self.reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                self.clone().into(),
                scalar_type,
                BuiltinOp::Max,
            ))),
            None => self.reduce_data_user("max", self.clone().into()),
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Find the min element in the entire destributed array, returning to the calling PE
    ///
    /// This equivalent to `reduce("min")`.
    ///
    /// # Safety
    /// Data in UnsafeArrays are always unsafe as there are no protections on how remote PE's or local threads may access this PE's local data.
    /// Any updates to local data are not guaranteed to be Atomic.
    ///
    /// # One-sided Operation
    /// The calling PE is responsible for launching `Min` active messages on the other PEs associated with the array.
    /// the returned min reduction result is only available on the calling PE
    /// # Note
    /// The future retuned by this function is lazy and does nothing unless awaited, [spawned][AmHandle::spawn] or [blocked on][AmHandle::block]
    /// # Examples
    /// ```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let num_pes = world.num_pes();
    /// let array = UnsafeArray::<usize>::new(&world,10,Distribution::Block).block();
    /// let array_clone = array.clone();
    /// let _ = unsafe{array.dist_iter_mut().enumerate().for_each(|(i,elem)| *elem = i*2).spawn()}; //safe as we are accessing in a data parallel fashion
    /// array.wait_all();
    /// array.barrier();
    /// let min_req = unsafe{array.min()}; //Safe in this instance as we have ensured no updates are currently happening
    /// let min = min_req.block().expect("array len > 0");
    /// assert_eq!(0,min);
    ///```
    #[must_use = "this function is lazy and does nothing unless awaited. Either await the returned future, or call 'spawn()' or 'block()' on it "]
    pub unsafe fn min(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => self.reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                self.clone().into(),
                scalar_type,
                BuiltinOp::Min,
            ))),
            None => self.reduce_data_user("min", self.clone().into()),
        }
    }
}

impl<T: Dist + AmDist + ElementBitWiseOps + 'static> UnsafeArray<T> {
    #[doc(alias("One-sided", "onesided"))]
    /// Perform a bitwise AND reduction on the entire distributed array, returning the value to the calling PE.
    ///
    /// This is equivalent to `reduce("and")`.
    ///
    /// # Safety
    /// Data in UnsafeArrays are always unsafe as there are no protections on how remote PE's or local threads may access this PE's local data.
    /// Any updates to local data are not guaranteed to be Atomic.
    ///
    /// # One-sided Operation
    /// The calling PE is responsible for launching `And` active messages on the other PEs associated with the array.
    /// The returned bitwise AND reduction result is only available on the calling PE.
    ///
    /// # Note
    /// The future returned by this function is lazy and does nothing unless awaited, [spawned][AmHandle::spawn] or [blocked on][AmHandle::block]
    /// # Examples
    /// ```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = UnsafeArray::<u8>::new(&world, 10, Distribution::Block).block();
    /// unsafe {
    ///     let _ = array.dist_iter_mut().for_each(|elem| *elem = 0xFF).spawn();
    /// }
    /// array.wait_all();
    /// array.barrier();
    /// let and_result = unsafe { array.and().block().expect("array len > 0") };
    /// assert_eq!(0xFF_u8, and_result);
    /// ```
    #[must_use = "this function is lazy and does nothing unless awaited. Either await the returned future, or call 'spawn()' or 'block()' on it "]
    pub unsafe fn and(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => self.reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                self.clone().into(),
                scalar_type,
                BuiltinOp::And,
            ))),
            None => self.reduce_data_user("and", self.clone().into()),
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Perform a bitwise OR reduction on the entire distributed array, returning the value to the calling PE.
    ///
    /// This is equivalent to `reduce("or")`.
    ///
    /// # Safety
    /// Data in UnsafeArrays are always unsafe as there are no protections on how remote PE's or local threads may access this PE's local data.
    /// Any updates to local data are not guaranteed to be Atomic.
    ///
    /// # One-sided Operation
    /// The calling PE is responsible for launching `Or` active messages on the other PEs associated with the array.
    /// The returned bitwise OR reduction result is only available on the calling PE.
    ///
    /// # Note
    /// The future returned by this function is lazy and does nothing unless awaited, [spawned][AmHandle::spawn] or [blocked on][AmHandle::block]
    /// # Examples
    /// ```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = UnsafeArray::<u8>::new(&world, 10, Distribution::Block).block();
    /// unsafe {
    ///     let _ = array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i as u8).spawn();
    /// }
    /// array.wait_all();
    /// array.barrier();
    /// let or_result = unsafe { array.or().block().expect("array len > 0") };
    /// // or_result is the bitwise OR of all elements
    /// ```
    #[must_use = "this function is lazy and does nothing unless awaited. Either await the returned future, or call 'spawn()' or 'block()' on it "]
    pub unsafe fn or(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => self.reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                self.clone().into(),
                scalar_type,
                BuiltinOp::Or,
            ))),
            None => self.reduce_data_user("or", self.clone().into()),
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Perform a bitwise XOR reduction on the entire distributed array, returning the value to the calling PE.
    ///
    /// This is equivalent to `reduce("xor")`.
    ///
    /// # Safety
    /// Data in UnsafeArrays are always unsafe as there are no protections on how remote PE's or local threads may access this PE's local data.
    /// Any updates to local data are not guaranteed to be Atomic.
    ///
    /// # One-sided Operation
    /// The calling PE is responsible for launching `Xor` active messages on the other PEs associated with the array.
    /// The returned bitwise XOR reduction result is only available on the calling PE.
    ///
    /// # Note
    /// The future returned by this function is lazy and does nothing unless awaited, [spawned][AmHandle::spawn] or [blocked on][AmHandle::block]
    /// # Examples
    /// ```
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = UnsafeArray::<u8>::new(&world, 10, Distribution::Block).block();
    /// unsafe {
    ///     let _ = array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i as u8).spawn();
    /// }
    /// array.wait_all();
    /// array.barrier();
    /// let xor_result = unsafe { array.xor().block().expect("array len > 0") };
    /// // xor_result is the bitwise XOR of all elements
    /// ```
    #[must_use = "this function is lazy and does nothing unless awaited. Either await the returned future, or call 'spawn()' or 'block()' on it "]
    pub unsafe fn xor(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => self.reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                self.clone().into(),
                scalar_type,
                BuiltinOp::Xor,
            ))),
            None => self.reduce_data_user("xor", self.clone().into()),
        }
    }
}

// impl UnsafeArrayInnerWeak {
//     #[allow(dead_code)]
//     pub(crate) fn upgrade(&self) -> Option<UnsafeArrayInner> {
//         if let Some(data) = self.data.upgrade() {
//             Some(UnsafeArrayInner {
//                 data,
//                 distribution: self.distribution.clone(),
//                 orig_elem_per_pe: self.orig_elem_per_pe,
//                 orig_remaining_elems: self.orig_remaining_elems,
//                 elem_size: self.elem_size,
//                 offset: self.offset,
//                 size: self.size,
//                 sub: self.sub,
//             })
//         } else {
//             None
//         }
//     }
// }

impl UnsafeArrayInner {
    pub(crate) fn spawn<F>(&self, f: F) -> LamellarTask<F::Output>
    where
        F: Future<Output: Send> + Send + 'static,
    {
        self.data.team.scheduler.spawn_task(
            f,
            Some(Arc::from([
                self.data.team.world_counters.clone(),
                self.data.team.team_counters.clone(),
                self.data.array_counters.clone(),
            ])),
        )
    }
    pub(crate) fn block_on<F: Future>(&self, f: F) -> F::Output {
        self.data.team.scheduler.block_on(f)
    }
    // #[allow(dead_code)]
    // pub(crate) fn downgrade(array: &UnsafeArrayInner) -> UnsafeArrayInnerWeak {
    //     UnsafeArrayInnerWeak {
    //         data: Darc::downgrade(&array.data),
    //         distribution: array.distribution.clone(),
    //         orig_elem_per_pe: array.orig_elem_per_pe,
    //         orig_remaining_elems: array.orig_remaining_elems,
    //         elem_size: array.elem_size,
    //         offset: array.offset,
    //         size: array.size,
    //         sub: array.sub,
    //     }
    // }

    pub(crate) fn full_pe_and_offset_for_global_index(
        &self,
        index: usize,
    ) -> Option<(usize, usize)> {
        if self.size > index {
            let global_index = index;
            match self.distribution {
                Distribution::Block => {
                    let rem_index = self.orig_remaining_elems * (self.orig_elem_per_pe + 1);

                    let (pe, offset) = if global_index < rem_index {
                        //index is on a pe with extra elems
                        let pe = global_index / (self.orig_elem_per_pe + 1); // accounts for the reamining elems
                        let offset = global_index - (pe * (self.orig_elem_per_pe + 1));
                        (pe, offset)
                    } else {
                        //index is on a pe without extra elems
                        let temp_index = global_index - rem_index; //get the remainin index after accounter for PEs with extra elements
                        let temp_pe = temp_index / self.orig_elem_per_pe; //the pe after accounting for PEs with extra elements
                        let pe = self.orig_remaining_elems  // N pes that have extra elements
                            + temp_pe;
                        let offset = temp_index - (temp_pe * self.orig_elem_per_pe);
                        (pe, offset)
                    };
                    Some((pe, offset))
                }
                Distribution::Cyclic => Some((
                    global_index % self.data.num_pes,
                    global_index / self.data.num_pes,
                )),
            }
        } else {
            None
        }
    }

    //index is relative to (sub)array (i.e. index=0 doesnt necessarily live on pe=0)
    // //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn pe_for_dist_index(&self, index: usize) -> Option<usize> {
        if self.size > index {
            let global_index = index + self.offset;

            match self.distribution {
                Distribution::Block => {
                    let rem_index = self.orig_remaining_elems * (self.orig_elem_per_pe + 1);
                    let pe = if global_index < rem_index {
                        global_index / (self.orig_elem_per_pe + 1) // accounts for the reamining elems
                    } else {
                        self.orig_remaining_elems  // N pes that have extra elements
                            + ((global_index - rem_index) //get the remainin index after accounter for PEs with extra elements
                            / self.orig_elem_per_pe)
                    };
                    Some(pe)
                }
                Distribution::Cyclic => Some(global_index % self.data.num_pes),
            }
        } else {
            None
        }
    }

    //index relative to subarray, return offset relative to subarray
    // //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn pe_full_offset_for_dist_index(&self, pe: usize, index: usize) -> Option<usize> {
        let global_index = self.offset + index;
        match self.distribution {
            Distribution::Block => {
                let rem_index = self.orig_remaining_elems * (self.orig_elem_per_pe + 1);
                let offset = if global_index < rem_index {
                    //index is on a pe with extra elems
                    global_index - (pe * (self.orig_elem_per_pe + 1))
                } else {
                    //index is on a pe without extra elems
                    let temp_index = global_index - rem_index; //get the remainin index after accounter for PEs with extra elements
                    let temp_pe = temp_index / self.orig_elem_per_pe; //the pe after accounting for PEs with extra elements

                    temp_index - (temp_pe * self.orig_elem_per_pe)
                };
                Some(offset)
            }
            Distribution::Cyclic => {
                let num_pes = self.data.num_pes;
                if global_index % num_pes == pe {
                    Some(global_index / num_pes)
                } else {
                    None
                }
            }
        }
    }

    //index relative to subarray, return offset relative to subarray
    pub(crate) fn pe_sub_offset_for_dist_index(&self, pe: usize, index: usize) -> Option<usize> {
        let start_pe = self.pe_for_dist_index(0)?;

        match self.distribution {
            Distribution::Block => {
                if start_pe == pe {
                    if index < self.size { Some(index) } else { None }
                } else {
                    self.pe_full_offset_for_dist_index(pe, index)
                }
            }
            Distribution::Cyclic => {
                let num_pes = self.data.num_pes;
                if (index + self.offset) % num_pes == pe {
                    Some(index / num_pes)
                } else {
                    None
                }
            }
        }
    }

    //index is local with respect to subarray
    //returns local offset relative to full array
    // //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn pe_full_offset_for_local_index(&self, pe: usize, index: usize) -> Option<usize> {
        let global_index = self.global_index_from_local(index)?;
        match self.distribution {
            Distribution::Block => {
                let pe_start_index = self.global_start_index_for_pe(pe);
                let mut pe_end_index = pe_start_index + self.orig_elem_per_pe;
                if pe < self.orig_remaining_elems {
                    pe_end_index += 1;
                }
                if pe_start_index <= global_index && global_index < pe_end_index {
                    Some(global_index - pe_start_index)
                } else {
                    None
                }
            }
            Distribution::Cyclic => {
                let num_pes = self.data.num_pes;
                if global_index % num_pes == pe {
                    Some(global_index / num_pes)
                } else {
                    None
                }
            }
        }
    }

    //index is local with respect to subarray
    //returns index with respect to original full length array
    // //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn global_index_from_local(&self, index: usize) -> Option<usize> {
        let my_pe = self.data.my_pe;
        match self.distribution {
            Distribution::Block => {
                let global_start = self.global_start_index_for_pe(my_pe);
                let start = global_start as isize - self.offset as isize;
                if start >= 0 {
                    //the (sub)array starts before my pe
                    if (start as usize) < self.size {
                        //sub(array) exists on my node
                        Some(global_start + index)
                    } else {
                        //sub array does not exist on my node
                        None
                    }
                } else {
                    //inner starts on or after my pe
                    let mut global_end = global_start + self.orig_elem_per_pe;
                    if my_pe < self.orig_remaining_elems {
                        global_end += 1;
                    }
                    if self.offset < global_end {
                        //the (sub)array starts on my pe
                        Some(self.offset + index)
                    } else {
                        //the (sub)array starts after my pe
                        None
                    }
                }
            }
            Distribution::Cyclic => {
                let num_pes = self.data.num_pes;
                let Some(start_pe) = self.pe_for_dist_index(0) else {
                    panic!("index 0 out of bounds for array of length {:?}", self.size);
                };
                let Some(end_pe) = self.pe_for_dist_index(self.size - 1) else {
                    panic!(
                        "index {:?} out of bounds for array of length {:?}",
                        self.size - 1,
                        self.size
                    );
                };

                let mut num_elems = self.size / num_pes;

                if !self.size.is_multiple_of(num_pes) {
                    //we have leftover elements
                    if start_pe <= end_pe {
                        //no wrap around occurs
                        if start_pe <= my_pe && my_pe <= end_pe {
                            num_elems += 1;
                        }
                    } else {
                        //wrap around occurs
                        if start_pe <= my_pe || my_pe <= end_pe {
                            num_elems += 1;
                        }
                    }
                }

                if index < num_elems {
                    if start_pe <= my_pe {
                        Some(num_pes * index + self.offset + (my_pe - start_pe))
                    } else {
                        Some(num_pes * index + self.offset + (num_pes - start_pe) + my_pe)
                    }
                } else {
                    None
                }
            }
        }
    }

    //index is local with respect to subarray
    //returns index with respect to subarrayy
    // //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn subarray_index_from_local(&self, index: usize) -> Option<usize> {
        let my_pe = self.data.my_pe;
        let my_start_index = self.start_index_for_pe(my_pe)?; //None means subarray doesnt exist on this PE
        match self.distribution {
            Distribution::Block => {
                if my_start_index + index < self.size {
                    //local index is in subarray
                    Some(my_start_index + index)
                } else {
                    //local index outside subarray
                    None
                }
            }
            Distribution::Cyclic => {
                let num_pes = self.data.num_pes;
                let num_elems_local = self.num_elems_local();
                if index < num_elems_local {
                    //local index is in subarray
                    Some(my_start_index + num_pes * index)
                } else {
                    //local index outside subarray
                    None
                }
            }
        }
    }

    // return index relative to the full array
    pub(crate) fn global_start_index_for_pe(&self, pe: usize) -> usize {
        match self.distribution {
            Distribution::Block => {
                let global_start = self.orig_elem_per_pe * pe;
                global_start + std::cmp::min(pe, self.orig_remaining_elems)
            }
            Distribution::Cyclic => pe,
        }
    }
    //return index relative to the subarray
    // //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn start_index_for_pe(&self, pe: usize) -> Option<usize> {
        match self.distribution {
            Distribution::Block => {
                let global_start = self.global_start_index_for_pe(pe);
                let start = global_start as isize - self.offset as isize;
                if start >= 0 {
                    //the (sub)array starts before my pe
                    if (start as usize) < self.size {
                        //sub(array) exists on my node
                        Some(start as usize)
                    } else {
                        //sub array does not exist on my node
                        None
                    }
                } else {
                    let mut global_end = global_start + self.orig_elem_per_pe;
                    if pe < self.orig_remaining_elems {
                        global_end += 1;
                    }
                    if self.offset < global_end {
                        //the (sub)array starts on my pe
                        Some(0)
                    } else {
                        //the (sub)array starts after my pe
                        None
                    }
                }
            }
            Distribution::Cyclic => {
                let num_pes = self.data.num_pes;
                if let Some(start_pe) = self.pe_for_dist_index(0) {
                    let temp_len = if self.size < num_pes {
                        //sub array might not exist on my array
                        self.size
                    } else {
                        num_pes
                    };
                    for i in 0..temp_len {
                        if (i + start_pe) % num_pes == pe {
                            return Some(i);
                        }
                    }
                }
                None
            }
        }
    }

    #[expect(dead_code)]
    pub(crate) fn global_end_index_for_pe(&self, pe: usize) -> usize {
        self.global_start_index_for_pe(pe) + self.num_elems_pe(pe)
    }

    //return index relative to the subarray
    // //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn end_index_for_pe(&self, pe: usize) -> Option<usize> {
        let start_i = self.start_index_for_pe(pe)?;
        match self.distribution {
            Distribution::Block => {
                //(sub)array ends on our pe
                if pe == self.pe_for_dist_index(self.size - 1)? {
                    Some(self.size - 1)
                } else {
                    // (sub)array ends on another pe
                    Some(self.start_index_for_pe(pe + 1)? - 1)
                }
            }
            Distribution::Cyclic => {
                let num_elems = self.num_elems_pe(pe);
                let num_pes = self.data.num_pes;
                let end_i = start_i + (num_elems - 1) * num_pes;
                Some(end_i)
            }
        }
    }

    // //#[tracing::instrument(skip_all, level = "debug")]
    /// Cheap upper bound on `max_pe num_elems_pe(pe)` (exact for full arrays).
    pub(crate) fn max_num_elems_pe_bound(&self) -> usize {
        let bound = match self.distribution {
            Distribution::Block => self.orig_elem_per_pe + (self.orig_remaining_elems > 0) as usize,
            Distribution::Cyclic => self.size.div_ceil(self.data.num_pes.max(1)),
        };
        std::cmp::min(bound, self.size)
    }

    pub(crate) fn num_elems_pe(&self, pe: usize) -> usize {
        match self.distribution {
            Distribution::Block => {
                if let Some(start_i) = self.start_index_for_pe(pe) {
                    //inner starts before or on pe
                    let end_i = if let Some(end_i) = self.start_index_for_pe(pe + 1) {
                        //inner ends after pe
                        end_i
                    } else {
                        //inner ends on pe
                        self.size
                    };
                    // println!("num_elems_pe pe {:?} si {:?} ei {:?}",pe,start_i,end_i);
                    end_i - start_i
                } else {
                    0
                }
            }
            Distribution::Cyclic => {
                let num_pes = self.data.num_pes;
                if let Some(start_pe) = self.pe_for_dist_index(0) {
                    let Some(end_pe) = self.pe_for_dist_index(self.size - 1) else {
                        panic!(
                            "index {:?} out of bounds for array of length {:?}",
                            self.size - 1,
                            self.size
                        );
                    }; //inclusive
                    let mut num_elems = self.size / num_pes;
                    if !self.size.is_multiple_of(num_pes) {
                        //we have left over elements
                        if start_pe <= end_pe {
                            //no wrap around occurs
                            if pe >= start_pe && pe <= end_pe {
                                num_elems += 1
                            }
                        } else {
                            //wrap arround occurs
                            if pe >= start_pe || pe <= end_pe {
                                num_elems += 1
                            }
                        }
                    }
                    num_elems
                } else {
                    0
                }
            }
        }
    }
    // //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn num_elems_local(&self) -> usize {
        self.num_elems_pe(self.data.my_pe)
    }

    /// Whether the PEs of this (sub-)array hold different numbers of elements (LI-08).
    pub(crate) fn local_counts_differ(&self) -> bool {
        let first = self.num_elems_pe(0);
        (1..self.data.num_pes).any(|pe| self.num_elems_pe(pe) != first)
    }

    /// The number of elements in this PE's physical allocation, which is the same on every PE and does not
    /// depend on whether `self` is a sub-array. `UnsafeArray::async_new` sizes the allocation as
    /// `elem_per_pe + 1` when the length does not divide evenly, else `elem_per_pe`; this reproduces that.
    /// Use it to size anything indexed by `pe_full_offset_for_local_index`, whose results range over the whole
    /// allocation rather than over the (sub-)array's local window.
    pub(crate) fn full_alloc_elems_per_pe(&self) -> usize {
        self.orig_elem_per_pe + usize::from(self.orig_remaining_elems > 0)
    }

    /// The element index, within PE `pe`'s local allocation, at which this (sub-)array's window on that PE
    /// begins. It is 0 for an array that covers the whole allocation, and non-zero on the PEs where a sub-array
    /// starts part-way into the PE's data. Per-PE offsets in the sub-array's local window (as used by the
    /// collectives) must be shifted by this before they address the PE's physical allocation.
    pub(crate) fn local_start_index_for_pe(&self, pe: usize) -> usize {
        match self.distribution {
            Distribution::Block => {
                // An empty (sub-)array has no element on any PE, so its local window is empty wherever it would start;
                // 0 keeps the empty slice inside the allocation. This used to `expect` a first element and panicked on
                // every local-data access to a zero-length Block array (review finding ARR-12).
                let Some(start_pe) = self.pe_for_dist_index(0) else {
                    return 0;
                }; //index is relative to inner
                if pe == start_pe {
                    //inner starts on this pe
                    let global_start = self.global_start_index_for_pe(pe);
                    self.offset - global_start
                } else {
                    0
                }
            }
            Distribution::Cyclic => {
                let num_pes = self.data.num_pes;
                let global_index = self.offset;
                global_index / num_pes + if pe >= global_index % num_pes { 0 } else { 1 }
            }
        }
    }

    /// # Safety
    /// The returned bytes are a `&mut` to all of this PE's local data: while they are borrowed no other reference to
    /// that data may exist or be created, and no PE may access it (element operations or RDMA).
    // //#[tracing::instrument(skip_all, level = "debug")]
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub(crate) unsafe fn local_as_mut_slice(&self) -> &mut [u8] {
        // SAFETY: the caller upholds this fn's contract on aliasing and concurrent access to local data.
        let slice = unsafe { self.data.mem_region.as_casted_mut_slice::<u8>() }
            .expect("memory doesnt exist on this pe (this should not happen for arrays currently)");
        let num_elems_local = self.num_elems_local();
        let start_index = self.local_start_index_for_pe(self.data.my_pe);
        let end_index = start_index + num_elems_local;
        &mut slice[start_index * self.elem_size..end_index * self.elem_size]
    }

    // //#[tracing::instrument(skip_all, level = "debug")]
    /// # Safety
    /// The returned pointer aliases this PE's local data, which remote PEs may access concurrently;
    /// the caller must ensure any access through it respects that.
    pub(crate) unsafe fn local_as_mut_ptr(&self) -> *mut u8 {
        let ptr =
            self.data.mem_region.as_casted_mut_ptr::<u8>().expect(
                "memory doesnt exist on this pe (this should not happen for arrays currently)",
            );
        let start_index = self.local_start_index_for_pe(self.data.my_pe);
        // SAFETY: `start_index * elem_size` is within this PE's local allocation of the region.
        unsafe { ptr.add(start_index * self.elem_size) }
    }

    pub(crate) fn barrier_handle(&self) -> BarrierHandle {
        self.data.team.barrier.barrier_handle()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg_attr(
        miri,
        ignore = "exhaustive over 2..200 PEs x up to 2000 elements; too slow under miri"
    )]
    fn pe_for_dist_index() {
        for num_pes in 2..200 {
            println!("num_pes {:?}", num_pes);
            for len in num_pes..2000 {
                let mut elems_per_pe = vec![0; num_pes];
                let mut pe_for_elem = vec![0; len];
                let epp = len as f32 / num_pes as f32;
                let mut cur_elem = 0;
                for pe in 0..num_pes {
                    elems_per_pe[pe] =
                        (((pe + 1) as f32 * epp).round() - (pe as f32 * epp).round()) as usize;
                    for _i in 0..elems_per_pe[pe] {
                        pe_for_elem[cur_elem] = pe;
                        cur_elem += 1;
                    }
                }
                for elem in 0..len {
                    //the actual calculation
                    let mut calc_pe = (((elem) as f32 / epp).floor()) as usize;
                    let end_i = (epp * (calc_pe + 1) as f32).round() as usize;
                    if elem >= end_i {
                        calc_pe += 1;
                    }
                    //--------------------
                    if calc_pe != pe_for_elem[elem] {
                        println!(
                            "npe: {:?} len {:?} e: {:?} eep: {:?} cpe: {:?}  ei {:?}",
                            num_pes,
                            len,
                            elem,
                            epp,
                            ((elem) as f32 / epp),
                            end_i
                        );
                        println!("{:?}", elems_per_pe);
                        println!("{:?}", pe_for_elem);
                    }
                    assert_eq!(calc_pe, pe_for_elem[elem]);
                }
            }
        }
    }
}

impl<T: Dist> UnsafeArray<T> {
    /// Panics at the caller's location if this handle is a sub-array that does not cover the whole array.
    /// Used by the public per-PE entry points of every array type; see `rdma::sub_array_guard`.
    #[track_caller]
    pub(crate) fn reject_per_pe_call_on_sub_array(&self, call: &str) {
        crate::array::rdma::sub_array_guard::reject_per_pe_call(
            call,
            self.inner.offset,
            self.inner.size,
            self.inner.data.logical_len,
        );
    }
}
