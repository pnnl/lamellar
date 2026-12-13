//! Memory regions are unsafe low-level abstractions around shared memory segments that have been allocated by a lamellae provider.
//!
//! These memory region APIs provide the functionality to perform RDMA operations on the shared memory segments, and are at the core
//! of how the Runtime communicates in a distributed environment (or using shared memory when using the `shmem` backend).
//!
//! # Atomic coherence
//! The `atomic_*` methods of the shared memory regions are executed by the backend's transport: by the network device on
//! the UCX backends over InfiniBand, by the target CPU on the libfabric, shared-memory and local backends. Where the device
//! executes them, they are atomic only with respect to other device atomics, and not with respect to CPU atomics or plain
//! stores to the same word (a `put`, or a write through the region's local slice); mixing them loses updates. Keep every
//! update of a given word in one mechanism, or use an [AtomicArray][crate::array::AtomicArray] or a
//! [NetworkAtomicArray][crate::array::NetworkAtomicArray], which do (see the
//! [array documentation](crate::array#atomic-coherence)).
//!
//! # Warning
//! This is a low-level module, unless you are very comfortable/confident in low level distributed memory (and even then) it is highly recommended you use the [LamellarArrays][crate::array] and [Active Messaging][crate::active_messaging] interfaces to perform distributed communications and computation.
#![deny(unsafe_op_in_unsafe_fn)]
use crate::{
    LamellarEnv,
    active_messaging::{AMCounters, AmDist, RemotePtr},
    array::{
        LamellarArrayRdmaInput, LamellarArrayRdmaOutput, LamellarRead, LamellarWrite, TeamFrom,
        TeamTryFrom,
    },
    darc::Darc,
    lamellae::{
        AllocationType, AtomicFetchOpHandle, AtomicOp, AtomicOpHandle, Backend, CommAlloc,
        CommAllocAddr, CommAllocAtomic, CommAllocRdma, CommInfo, CommMem, CommProgress, CommSlice,
        Lamellae, RdmaGetBufferHandle, RdmaGetHandle, RdmaGetIntoBufferHandle, RdmaHandle, Remote,
        collective::{
            BroadcastInput, CollectiveAllGatherIntoBufferOpHandle, CollectiveAllGatherOpHandle,
            CollectiveAllReduceInPlaceOpHandle, CollectiveAllReduceIntoBufferOpHandle,
            CollectiveAllReduceOpHandle, CollectiveAllToAllIntoBufferOpHandle,
            CollectiveAllToAllOpHandle, CollectiveBroadcastIntoBufferOpHandle,
            CollectiveBroadcastOpHandle, CollectiveGatherIntoBufferOpHandle,
            CollectiveGatherOpHandle, CollectiveReduceIntoBufferOpHandle, CollectiveReduceOpHandle,
            CollectiveReduceScatterIntoBufferOpHandle, CollectiveReduceScatterOpHandle,
            CollectiveScatterIntoBufferOpHandle, CollectiveScatterOpHandle,
            CommAllocCollectiveAllGather, CommAllocCollectiveAllReduce,
            CommAllocCollectiveAllToAll, CommAllocCollectiveBroadcast, CommAllocCollectiveGather,
            CommAllocCollectiveReduce, CommAllocCollectiveReduceScatter,
            CommAllocCollectiveScatter, ReduceOp, RootOrLamellarBuffer, RootSrcOrLamellarBuffer,
            ScatterInput,
        },
    },
    lamellar_team::{LamellarTeam, LamellarTeamRT},
    scheduler::Scheduler,
};
use core::marker::PhantomData;
use std::sync::Arc;
use std::{
    hash::{Hash, Hasher},
    sync::atomic::AtomicUsize,
};

/// Prelude for using the [LamellarMemoryRegion] module
pub mod prelude;

pub(crate) mod collective_manual;
pub(crate) mod shared;
mod shared_local_view;
pub use shared::SharedMemoryRegion;

pub(crate) mod one_sided;
pub use one_sided::OneSidedMemoryRegion;

pub(crate) mod handle;
use handle::{FallibleSharedMemoryRegionHandle, SharedMemoryRegionHandle};

pub(crate) mod input;
pub use input::MemregionRdmaInput;
pub(crate) use input::MemregionRdmaInputInner;

pub(crate) mod buffer;
pub use buffer::{AsLamellarBuffer, LamellarBuffer};

use enum_dispatch::enum_dispatch;
use tracing::trace;

/// This error occurs when you are trying to directly access data locally on a PE through a memregion handle,
/// but that PE does not contain any data for that memregion
///
/// This can occur when tryin to get the local data from a [OneSidedMemoryRegion] on any PE but the one which created it.
///
/// It can also occur if a subteam creates a shared memory region, and then a PE that does not exist in the team tries to access local data directly.
///
/// In both these cases the solution would be to use the memregion handle to perfrom a `get` operation, transferring the data from a remote node into a local buffer.
#[derive(Debug, Clone, Copy)]
pub enum MemRegionError {
    /// The memory region is not local to this PE; use a `get` operation to transfer data first.
    MemNotLocalError,
    /// The memory region's address or size is not properly aligned for the requested element type.
    MemNotAlignedError,
}

impl std::fmt::Display for MemRegionError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            MemRegionError::MemNotLocalError => write!(
                f,
                "trying to access the local data of a mem region that is remote",
            ),
            MemRegionError::MemNotAlignedError => {
                write!(f, "trying to convert a mem region to a non aligned type",)
            }
        }
    }
}

impl std::error::Error for MemRegionError {}

/// A Result type for LamellarMemoryRegion Operations
pub type MemResult<T> = Result<T, MemRegionError>;

/// Trait representing types that can be used in remote operations
///
/// as well as [Copy] so we can perform bitwise copies
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be used as remote data",
    label = "`{Self}` does not implement `Dist`",
    note = "`Dist` types must be `Copy + Send + Sync + 'static` and implement serde `Serialize` and `Deserialize`, for example with `#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]` or `#[lamellar::AmData(Clone, Copy)]`"
)]
pub trait Dist:
    AmDist + Remote + Sync + serde::ser::Serialize + serde::de::DeserializeOwned
// + Default
// AmDist + Copy
{
}

// pub struct LamellarRdmaOutput{
//     buffer: MemregionRdmaOutputInner,
//     byte_alloc:
// }
// pub(crate) enum MemregionRdmaOutputInner {}

/// Enum used to expose common methods for all registered memory regions
// #[enum_dispatch(RegisteredMemoryRegion<T>, MemRegionId, AsBase, MemoryRegionRDMA<T>, RTMemoryRegionRDMA<T>, LamellarEnv)]
#[enum_dispatch(RegisteredMemoryRegion<T>, MemoryRegionRDMA<T>,RTMemoryRegionRDMA<T>,MemRegionId, AsBase,LamellarEnv)]
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
#[serde(bound = "T: Remote + serde::Serialize + serde::de::DeserializeOwned")]
pub enum LamellarMemoryRegion<T: Remote> {
    /// A shared (symmetric) memory region that is accessible from all PEs via RDMA.
    Shared(SharedMemoryRegion<T>),
    /// A one-sided memory region that is local to the calling PE but can be used as the
    /// source or destination of one-sided RDMA operations.
    Local(OneSidedMemoryRegion<T>),
    // Unsafe(UnsafeArray<T>),
}

#[lamellar_prof::prof]
impl<T: Remote> crate::active_messaging::DarcSerde for LamellarMemoryRegion<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn ser(&self, num_pes: usize, darcs: &mut Vec<RemotePtr>) {
        // println!("in shared ser");
        match self {
            LamellarMemoryRegion::Shared(mr) => mr.ser(num_pes, darcs),
            LamellarMemoryRegion::Local(mr) => mr.ser(num_pes, darcs),
            // LamellarMemoryRegion::Unsafe(mr) => mr.ser(num_pes,darcs),
        }
    }
    // //#[tracing::instrument(skip_all, level = "debug")]
    // fn des(&self, cur_pe: Result<usize, crate::IdError>) {
    //     // println!("in shared des");
    //     match self {
    //         LamellarMemoryRegion::Shared(mr) => mr.des(cur_pe),
    //         LamellarMemoryRegion::Local(mr) => mr.des(cur_pe),
    //         // LamellarMemoryRegion::Unsafe(mr) => mr.des(cur_pe),
    //     }
    //     // self.mr.print();
    // }
}

#[lamellar_prof::prof]
impl<T: Remote> LamellarMemoryRegion<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    /// If the memory region contains local data, return it as a mutable slice
    /// else return a 0 length slice
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(100).block();
    /// let mem_region: LamellarMemoryRegion<usize> = mem_region.into();
    /// let slice = unsafe { mem_region.as_mut_slice() };
    ///```
    ///
    /// # Safety
    /// The caller must ensure no other reference (local or remote RDMA) reads or writes the region while the returned slice is alive.
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub unsafe fn as_mut_slice(&self) -> &mut [T] {
        match self {
            // SAFETY: the caller upholds the `# Safety` contract of `as_mut_slice` for the wrapped region.
            LamellarMemoryRegion::Shared(memregion) => unsafe { memregion.as_mut_slice() },
            // SAFETY: the caller upholds the `# Safety` contract of `as_mut_slice` for the wrapped region.
            LamellarMemoryRegion::Local(memregion) => unsafe { memregion.as_mut_slice() },
            // LamellarMemoryRegion::Unsafe(memregion) => memregion.as_mut_slice(),
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    /// if the memory region contains local data, return it as a slice
    /// else return a 0 length slice
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(100).block();
    /// let mem_region: LamellarMemoryRegion<usize> = mem_region.into();
    /// let slice = unsafe { mem_region.as_slice() };
    ///```
    ///
    /// # Safety
    /// The caller must ensure no other reference (local or remote RDMA) writes the region while the returned slice is alive.
    pub unsafe fn as_slice(&self) -> &[T] {
        match self {
            // SAFETY: the caller upholds the `# Safety` contract of `as_slice` for the wrapped region.
            LamellarMemoryRegion::Shared(memregion) => unsafe { memregion.as_slice() },
            // SAFETY: the caller upholds the `# Safety` contract of `as_slice` for the wrapped region.
            LamellarMemoryRegion::Local(memregion) => unsafe { memregion.as_slice() },
            // LamellarMemoryRegion::Unsafe(memregion) => memregion.as_slice(),
        }
    }

    // //#[tracing::instrument(skip_all, level = "debug")]
    // pub fn sub_region<R: std::ops::RangeBounds<usize>>(&self, range: R) -> LamellarMemoryRegion<T> {
    //     match self {
    //         LamellarMemoryRegion::Shared(memregion) => memregion.sub_region(range).into(),
    //         LamellarMemoryRegion::Local(memregion) => memregion.sub_region(range).into(),
    //         // LamellarMemoryRegion::Unsafe(memregion) => memregion.sub_region(range).into(),
    //     }
    // }
}

#[lamellar_prof::prof]
impl<T: Remote> SubRegion<T> for LamellarMemoryRegion<T> {
    fn sub_region<R: std::ops::RangeBounds<usize>>(&self, range: R) -> Self {
        match self {
            LamellarMemoryRegion::Shared(memregion) => memregion.sub_region(range).into(),
            LamellarMemoryRegion::Local(memregion) => memregion.sub_region(range).into(),
        }
    }
}

#[lamellar_prof::prof]
impl<T: Dist> From<LamellarArrayRdmaOutput<T>> for LamellarMemoryRegion<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn from(output: LamellarArrayRdmaOutput<T>) -> Self {
        match output {
            LamellarArrayRdmaOutput::LamellarMemRegion(mr) => mr,
            LamellarArrayRdmaOutput::SharedMemRegion(mr) => mr.into(),
            LamellarArrayRdmaOutput::LocalMemRegion(mr) => mr.into(),
        }
    }
}

#[lamellar_prof::prof]
impl<T: Dist> From<LamellarArrayRdmaInput<T>> for LamellarMemoryRegion<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn from(input: LamellarArrayRdmaInput<T>) -> Self {
        match input {
            LamellarArrayRdmaInput::LamellarMemRegion(mr) => mr,
            LamellarArrayRdmaInput::SharedMemRegion(mr) => mr.into(),
            LamellarArrayRdmaInput::LocalMemRegion(mr) => mr.into(),
            LamellarArrayRdmaInput::Owned(_) | LamellarArrayRdmaInput::OwnedVec(_) => {
                panic!("Owned values are not supported")
            }
        }
    }
}

#[lamellar_prof::prof]
impl<T: Dist> From<&LamellarMemoryRegion<T>> for LamellarArrayRdmaInput<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn from(mr: &LamellarMemoryRegion<T>) -> Self {
        LamellarArrayRdmaInput::LamellarMemRegion(mr.clone())
    }
}

#[lamellar_prof::prof]
impl<T: Dist> TeamFrom<&LamellarMemoryRegion<T>> for LamellarArrayRdmaInput<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn team_from(mr: &LamellarMemoryRegion<T>, _team: &Arc<LamellarTeam>) -> Self {
        LamellarArrayRdmaInput::LamellarMemRegion(mr.clone())
    }
}

#[lamellar_prof::prof]
impl<T: Dist> TeamFrom<LamellarMemoryRegion<T>> for LamellarArrayRdmaInput<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn team_from(mr: LamellarMemoryRegion<T>, _team: &Arc<LamellarTeam>) -> Self {
        LamellarArrayRdmaInput::LamellarMemRegion(mr)
    }
}

#[lamellar_prof::prof]
impl<T: Dist> TeamTryFrom<&LamellarMemoryRegion<T>> for LamellarArrayRdmaInput<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn team_try_from(
        mr: &LamellarMemoryRegion<T>,
        _team: &Arc<LamellarTeam>,
    ) -> Result<Self, anyhow::Error> {
        Ok(LamellarArrayRdmaInput::LamellarMemRegion(mr.clone()))
    }
}

#[lamellar_prof::prof]
impl<T: Dist> TeamTryFrom<LamellarMemoryRegion<T>> for LamellarArrayRdmaInput<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn team_try_from(
        mr: LamellarMemoryRegion<T>,
        _team: &Arc<LamellarTeam>,
    ) -> Result<Self, anyhow::Error> {
        Ok(LamellarArrayRdmaInput::LamellarMemRegion(mr))
    }
}

#[lamellar_prof::prof]
impl<T: Dist> From<&LamellarMemoryRegion<T>> for LamellarArrayRdmaOutput<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn from(mr: &LamellarMemoryRegion<T>) -> Self {
        LamellarArrayRdmaOutput::LamellarMemRegion(mr.clone())
    }
}

#[lamellar_prof::prof]
impl<T: Dist> TeamFrom<&LamellarMemoryRegion<T>> for LamellarArrayRdmaOutput<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn team_from(mr: &LamellarMemoryRegion<T>, _team: &Arc<LamellarTeam>) -> Self {
        LamellarArrayRdmaOutput::LamellarMemRegion(mr.clone())
    }
}

#[lamellar_prof::prof]
impl<T: Dist> TeamFrom<LamellarMemoryRegion<T>> for LamellarArrayRdmaOutput<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn team_from(mr: LamellarMemoryRegion<T>, _team: &Arc<LamellarTeam>) -> Self {
        LamellarArrayRdmaOutput::LamellarMemRegion(mr)
    }
}

#[lamellar_prof::prof]
impl<T: Dist> TeamTryFrom<&LamellarMemoryRegion<T>> for LamellarArrayRdmaOutput<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn team_try_from(
        mr: &LamellarMemoryRegion<T>,
        _team: &Arc<LamellarTeam>,
    ) -> Result<Self, anyhow::Error> {
        Ok(LamellarArrayRdmaOutput::LamellarMemRegion(mr.clone()))
    }
}

#[lamellar_prof::prof]
impl<T: Dist> TeamTryFrom<LamellarMemoryRegion<T>> for LamellarArrayRdmaOutput<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn team_try_from(
        mr: LamellarMemoryRegion<T>,
        _team: &Arc<LamellarTeam>,
    ) -> Result<Self, anyhow::Error> {
        Ok(LamellarArrayRdmaOutput::LamellarMemRegion(mr))
    }
}
/// An  abstraction for a memory region that has been registered with the underlying lamellae (network provider)
/// allowing for RDMA operations.
///
/// Memory Regions are low-level unsafe abstraction not really intended for use in higher-level applications
///
///  
/// Unless you are very confident in low level distributed memory access it is highly recommended you utilize the
/// [LamellarArray][crate::array::LamellarArray] interface to construct and interact with distributed memory.
#[enum_dispatch]
pub(crate) trait RegisteredMemoryRegion<T: Remote> {
    #[doc(alias("One-sided", "onesided"))]
    /// The length (in number of elements of `T`) of the local segment of the memory region (i.e. not the global length of the memory region)  
    ///
    /// # One-sided Operation
    /// the result is returned only on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1000).block();
    /// assert_eq!(mem_region.len(),1000);
    ///```
    fn len(&self) -> usize;

    //TODO: move this function to a private trait or private method
    #[doc(hidden)]
    fn addr(&self) -> MemResult<CommAllocAddr>;

    #[doc(alias("One-sided", "onesided"))]
    /// Return a slice of the local (to the calling PE) data of the memory region
    ///
    /// Returns a 0-length slice if the PE does not contain any local data associated with this memory region
    ///
    /// # Safety
    /// this call is always unsafe as there is no gaurantee that there do not exist mutable references elsewhere in the distributed system.
    ///
    /// # One-sided Operation
    /// the result is returned only on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1000).block();
    /// let slice = unsafe { mem_region.as_slice() };
    ///```
    unsafe fn as_slice(&self) -> &[T];

    #[doc(alias("One-sided", "onesided"))]
    /// Return a mutable slice of the local (to the calling PE) data of the memory region
    ///
    /// Returns a 0-length slice if the PE does not contain any local data associated with this memory region
    ///
    /// # Safety
    /// While the returned slice is alive, no other reference to this PE's local data of the region may exist or be
    /// created (including through a clone of the handle or a second call), and no PE may access that data by RDMA.
    /// Breaking this is undefined behaviour.
    ///
    /// # One-sided Operation
    /// the result is returned only on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1000).block();
    /// let slice = unsafe { mem_region.as_mut_slice() };
    ///```
    // `allow`, not `expect`: on a trait method declaration clippy reports the `expect` as unfulfilled even though
    // it suppresses the lint.
    #[allow(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    unsafe fn as_mut_slice(&self) -> &mut [T];

    #[doc(alias("One-sided", "onesided"))]
    /// Return a ptr to the local (to the calling PE) data of the memory region
    ///
    /// Returns an error if the PE does not contain any local data associated with this memory region
    ///
    /// # Safety
    /// this call is always unsafe as there is no gaurantee that there do not exist mutable references elsewhere in the distributed system.
    ///
    /// # One-sided Operation
    /// the result is returned only on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1000).block();
    /// let ptr = unsafe { mem_region.as_ptr().expect("PE is part of the world team")};
    ///```
    unsafe fn as_ptr(&self) -> MemResult<*const T>;

    #[doc(alias("One-sided", "onesided"))]
    /// Return a mutable ptr to the local (to the calling PE) data of the memory region
    ///
    /// Returns an error if the PE does not contain any local data associated with this memory region
    ///
    /// # Safety
    /// this call is always unsafe as there is no gaurantee that there do not exist mutable references elsewhere in the distributed system.
    ///
    /// # One-sided Operation
    /// the result is returned only on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1000).block();
    /// let ptr = unsafe { mem_region.as_mut_ptr().expect("PE is part of the world team")};
    ///```
    unsafe fn as_mut_ptr(&self) -> MemResult<*mut T>;
}

#[enum_dispatch]
pub(crate) trait MemRegionId {
    fn id(&self) -> usize;
}

// RegisteredMemoryRegion<T>, MemRegionId, AsBase, SubRegion<T>, MemoryRegionRDMA<T>, RTMemoryRegionRDMA<T>
// we seperate SubRegion and AsBase out as their own traits
// because we want MemRegion to impl RegisteredMemoryRegion (so that it can be used in Shared + Local)
// but MemRegion should not return LamellarMemoryRegions directly (as both SubRegion and AsBase require)
// we will implement seperate functions for MemoryRegion itself.

/// Trait for creating subregions of a memory region
pub trait SubRegion<T: Remote> {
    #[doc(alias("One-sided", "onesided"))]
    /// Create a sub region of this RegisteredMemoryRegion using the provided range
    ///
    /// # One-sided Operation
    /// the result is returned only on the calling PE
    ///
    /// # Panics
    /// panics if the end range is larger than the length of the memory region
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(100).block();
    ///
    /// let sub_region = mem_region.sub_region(30..70);
    ///```
    fn sub_region<R: std::ops::RangeBounds<usize>>(&self, range: R) -> Self;
}

// #[enum_dispatch]
// pub(crate) trait AsBase {
//     unsafe fn to_base<B: Dist>(self) -> LamellarMemoryRegion<B>;
// }

// #[enum_dispatch]
// pub trait MemoryRegionRDMA<T: Remote> {

// }

/// The Inteface for exposing RDMA operations on a memory region. These provide the actual mechanism for performing a transfer.

#[enum_dispatch]
pub(crate) trait RTMemoryRegionRDMA<T: Remote> {
    #[doc(alias("One-sided", "onesided"))]
    unsafe fn put(&self, pe: usize, index: usize, data: T) -> RdmaHandle<T>;

    #[doc(alias("One-sided", "onesided"))]
    unsafe fn put_blocking(&self, pe: usize, index: usize, data: T);

    #[doc(alias("One-sided", "onesided"))]
    unsafe fn put_unmanaged(&self, pe: usize, index: usize, data: T);

    #[doc(alias("One-sided", "onesided"))]
    /// "Puts" (copies) data from a local memory location into a remote memory location on the specified PE
    ///
    /// The data buffer may not be safe to upon return from this call, a handle is returned that can be used to check for completion,
    ///
    /// # Safety
    /// This call is always unsafe as mutual exclusitivity is not enforced, i.e. many other reader/writers can exist simultaneously.
    /// Additionally, when this call returns the underlying fabric provider may or may not have already copied the data buffer
    ///
    /// # One-sided Operation
    /// the calling PE initaites the remote transfer
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let dst_mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes*10).block();
    /// let src_mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(10).block();
    /// unsafe{ for elem in dst_mem_region.as_mut_slice() {*elem = num_pes;}}
    /// unsafe{ for elem in src_mem_region.as_mut_slice() {*elem = my_pe;}}
    ///
    /// for pe in 0..num_pes{
    ///    unsafe{dst_mem_region.put_buffer(pe,my_pe*src_mem_region.len(),&src_mem_region)}.block();
    /// }
    /// unsafe {
    ///     let dst_slice = dst_mem_region.as_slice();
    ///     for (i,elem) in dst_slice.iter().enumerate(){
    ///         let pe = i / &src_mem_region.len();
    ///         while *elem == num_pes{
    ///             std::thread::yield_now();
    ///         }
    ///         assert_eq!(pe,*elem);
    ///     }
    /// }
    ///```
    unsafe fn put_buffer(
        &self,
        pe: usize,
        index: usize,
        data: impl Into<MemregionRdmaInputInner<T>>,
    ) -> RdmaHandle<T>;

    #[doc(alias("One-sided", "onesided"))]
    /// "Puts" (copies) data from a local memory location into a remote memory location on the specified PE
    ///
    /// The data buffer may not be safe to upon return from this call, no handle is returned so the user may ensure completion
    /// via calling `wait_all` on the underlying memory region, lamellarworld or team.
    ///
    /// # Safety
    /// This call is always unsafe as mutual exclusitivity is not enforced, i.e. many other reader/writers can exist simultaneously.
    /// Additionally, when this call returns the underlying fabric provider may or may not have already copied the data buffer
    ///
    /// # One-sided Operation
    /// the calling PE initaites the remote transfer
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let dst_mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes*10).block();
    /// let src_mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(10).block();
    /// unsafe{ for elem in dst_mem_region.as_mut_slice() {*elem = num_pes;}}
    /// unsafe{ for elem in src_mem_region.as_mut_slice() {*elem = my_pe;}}
    ///
    /// for pe in 0..num_pes{
    ///    unsafe{dst_mem_region.put_buffer_unmanaged(pe,my_pe*src_mem_region.len(),&src_mem_region)};
    /// }
    /// dst_mem_region.wait_all();
    ///```
    unsafe fn put_buffer_unmanaged(
        &self,
        pe: usize,
        index: usize,
        data: impl Into<MemregionRdmaInputInner<T>>,
    );

    unsafe fn put_all(&self, index: usize, data: T) -> RdmaHandle<T>;

    unsafe fn put_all_unmanaged(&self, index: usize, data: T);

    /// "Puts" (copies) data from a local memory location into a remote memory location on all PEs containing the memory region
    ///
    /// This is similar to broadcast
    ///
    /// The data buffer may not be safe to upon return from this call, currently the user is responsible for completion detection
    ///
    /// # Safety
    /// This call is always unsafe as mutual exclusitivity is not enforced, i.e. many other reader/writers can exist simultaneously.
    /// Additionally, when this call returns the underlying fabric provider may or may not have already copied the data buffer
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let dst_mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes*10).block();
    /// let src_mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(10).block();
    /// unsafe{ for elem in dst_mem_region.as_mut_slice() {*elem = num_pes;}}
    /// unsafe{ for elem in src_mem_region.as_mut_slice() {*elem = my_pe;}}
    ///
    /// unsafe{dst_mem_region.put_all_buffer(my_pe*src_mem_region.len(),&src_mem_region)}.block();
    ///
    /// unsafe {
    ///     let dst_slice = dst_mem_region.as_slice();
    ///     for (i,elem) in dst_slice.iter().enumerate(){
    ///         let pe = i / &src_mem_region.len();
    ///         while *elem == num_pes{
    ///             std::thread::yield_now();
    ///         }
    ///         assert_eq!(pe,*elem);
    ///     }
    /// }
    ///```
    unsafe fn put_all_buffer(
        &self,
        index: usize,
        data: impl Into<MemregionRdmaInputInner<T>>,
    ) -> RdmaHandle<T>;

    unsafe fn put_all_buffer_unmanaged(
        &self,
        index: usize,
        data: impl Into<MemregionRdmaInputInner<T>>,
    );

    #[doc(alias("One-sided", "onesided"))]
    /// "Gets" (copies) data from remote memory location on the specified PE and returns it.
    /// After calling this function, a handle is returned that the user can use to retrieve the result.
    ///
    /// # Safety
    /// This call is always unsafe as mutual exclusivity is not enforced, i.e. many other reader/writers can exist simultaneously.
    /// Additionally, when this call returns the underlying fabric provider may or may not have already copied data into the data buffer.
    ///
    /// # One-sided Operation
    /// the calling PE initiates the remote transfer
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let src_mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(10).block();
    ///
    /// unsafe{ for elem in src_mem_region.as_mut_slice() {*elem = my_pe;}}
    ///
    /// let result = unsafe { src_mem_region.get(1,5) }.block();
    ///```
    unsafe fn get(&self, pe: usize, index: usize) -> RdmaGetHandle<T>;

    #[doc(alias("One-sided", "onesided"))]
    /// "Gets" (copies) data from remote memory location on the specified PE into the provided data buffer.
    /// After calling this function, the data may or may not have actually arrived into the data buffer.
    /// The user is responsible for transmission termination detection
    ///
    /// # Safety
    /// This call is always unsafe as mutual exclusitivity is not enforced, i.e. many other reader/writers can exist simultaneously.
    /// Additionally, when this call returns the underlying fabric provider may or may not have already copied data into the data buffer.
    ///
    /// # One-sided Operation
    /// the calling PE initiates the remote transfer
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let src_mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(10).block();
    ///
    /// unsafe{ for elem in src_mem_region.as_mut_slice() {*elem = my_pe;}}
    ///
    /// let result = unsafe { src_mem_region.get_buffer(0, 0, src_mem_region.len()) }.block();
    ///```
    unsafe fn get_buffer(&self, pe: usize, index: usize, len: usize) -> RdmaGetBufferHandle<T>;

    unsafe fn get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B>;

    unsafe fn get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        index: usize,
        data: LamellarBuffer<T, B>,
    );

    // #[doc(alias("One-sided", "onesided"))]
    // /// Blocking "Gets" (copies) data from remote memory location on the specified PE into the provided data buffer.
    // /// After calling this function, the data is guaranteed to be placed in the data buffer
    // ///
    // /// # Safety
    // /// This call is always unsafe as mutual exclusitivity is not enforced, i.e. many other reader/writers can exist simultaneously.
    // ///
    // /// # One-sided Operation
    // /// the calling PE initaites the remote transfer
    // ///
    // /// # Examples
    // ///```
    // /// use lamellar::memregion::prelude::*;
    // ///
    // /// let world = LamellarWorldBuilder::new().build();
    // /// let my_pe = world.my_pe();
    // /// let num_pes = world.num_pes();
    // ///
    // /// let src_mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(10).block();
    // /// let dst_mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes*10).block();
    // ///
    // /// unsafe{ for elem in src_mem_region.as_mut_slice() {*elem = my_pe;}}
    // /// unsafe{ for elem in dst_mem_region.as_mut_slice() {*elem = num_pes;}}
    // ///
    // /// for pe in 0..num_pes{
    // ///     let start_i = pe*src_mem_region.len();
    // ///     let end_i = start_i+src_mem_region.len();
    // ///     unsafe{src_mem_region.blocking_get(pe,0,dst_mem_region.sub_region(start_i..end_i))};
    // /// }
    // ///
    // /// unsafe {
    // ///     let dst_slice = dst_mem_region.as_slice().expect("PE in world team");
    // ///     for (i,elem) in dst_slice.iter().enumerate(){
    // ///         let pe = i / &src_mem_region.len();
    // ///         assert_eq!(pe,*elem);
    // ///     }
    // /// }
    // ///```
    // unsafe fn blocking_get<U: Into<LamellarMemoryRegion<T>>>(
    //     &self,
    //     pe: usize,
    //     index: usize,
    //     data: U,
    // );
    // unsafe fn put_comm_slice(&self, pe: usize, index: usize, data: CommSlice<T>) -> RdmaHandle<T>;
    // unsafe fn get_comm_slice(&self, pe: usize, index: usize, data: CommSlice<T>) -> RdmaHandle<T>;
}

impl<T: Remote> Hash for LamellarMemoryRegion<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id().hash(state);
    }
}

impl<T: Remote> PartialEq for LamellarMemoryRegion<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn eq(&self, other: &LamellarMemoryRegion<T>) -> bool {
        self.id() == other.id()
    }
}

impl<T: Remote> Eq for LamellarMemoryRegion<T> {}

impl<T: Remote> LamellarWrite for LamellarMemoryRegion<T> {}
impl<T: Remote> LamellarWrite for &LamellarMemoryRegion<T> {}
impl<T: Remote> LamellarRead for LamellarMemoryRegion<T> {}
impl<T: Remote> LamellarRead for &LamellarMemoryRegion<T> {}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Mode {
    Local,
    Remote,
    Shared,
}

/// Serves a memregion's manual collectives in ticket order. A waiter parks its task until its
/// ticket comes up instead of yield-spinning, so many queued collectives don't flood the
/// scheduler with requeues.
///
/// Tickets are drawn in call order when a collective handle is created (see [`CollTicket`]); a ticket whose handle
/// is dropped before its turn is *skipped*, so it does not wedge the collectives queued behind it (H-14).
#[derive(Debug, Default)]
pub(crate) struct CollTicketGate {
    // written only under `state`'s lock; read without it on the fast path of `wait`
    now_serving: AtomicUsize,
    state: parking_lot::Mutex<GateState>,
}

#[derive(Debug, Default)]
struct GateState {
    waiters: std::collections::HashMap<usize, std::task::Waker>,
    // tickets dropped before their turn; `advance` passes over them
    skipped: std::collections::HashSet<usize>,
}

impl CollTicketGate {
    /// Resolves once `ticket` is being served.
    fn wait(&self, ticket: usize) -> impl std::future::Future<Output = ()> + '_ {
        std::future::poll_fn(move |cx| {
            if self.now_serving.load(std::sync::atomic::Ordering::Acquire) == ticket {
                return std::task::Poll::Ready(());
            }
            let mut state = self.state.lock();
            // recheck under the lock: `advance` moves the counter only while holding it
            if self.now_serving.load(std::sync::atomic::Ordering::Acquire) == ticket {
                state.waiters.remove(&ticket);
                return std::task::Poll::Ready(());
            }
            state.waiters.insert(ticket, cx.waker().clone());
            std::task::Poll::Pending
        })
    }

    /// Finishes the ticket being served and wakes the holder of the next live one.
    fn release(&self) {
        let waker = self.advance(&mut self.state.lock());
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// Gives up `ticket` without running it: released now if it is being served, else passed over when its turn
    /// comes.
    fn skip(&self, ticket: usize) {
        let mut state = self.state.lock();
        let waker = if self.now_serving.load(std::sync::atomic::Ordering::Acquire) == ticket {
            self.advance(&mut state)
        } else {
            state.waiters.remove(&ticket);
            state.skipped.insert(ticket);
            None
        };
        drop(state);
        if let Some(w) = waker {
            w.wake();
        }
    }

    // Moves `now_serving` past the current ticket and any skipped ones; returns the waker of the ticket now served.
    fn advance(&self, state: &mut GateState) -> Option<std::task::Waker> {
        let mut next = self.now_serving.load(std::sync::atomic::Ordering::Acquire) + 1;
        while state.skipped.remove(&next) {
            next += 1;
        }
        self.now_serving
            .store(next, std::sync::atomic::Ordering::Release);
        state.waiters.remove(&next)
    }
}

/// One manual collective's place in its memory region's [`CollTicketGate`], drawn when the collective's handle is
/// created and owned by the collective's future, so dropping the handle drops it.
///
/// On drop:
/// - never served (the handle was dropped, or the task torn down, before its turn): the ticket is skipped, so later
///   collectives on this region are not wedged;
/// - served and finished ([`CollTicket::release`]): nothing to do;
/// - served but not finished (dropped or panicked mid-operation): the gate is left stuck on purpose and an error is
///   printed. The other PEs are still in the protocol and keep writing this PE's sync allocation, so letting the
///   next collective start on it would mix two operations' signals. Every later manual collective on this region
///   on this PE then waits forever.
#[derive(Debug)]
pub(crate) struct CollTicket {
    gate: Arc<CollTicketGate>,
    ticket: usize,
    state: CollTicketState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CollTicketState {
    Waiting,
    Served,
    Released,
}

impl CollTicket {
    fn take(counter: &AtomicUsize, gate: Arc<CollTicketGate>) -> Self {
        Self {
            ticket: counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            gate,
            state: CollTicketState::Waiting,
        }
    }

    /// This ticket's number (for logs).
    pub(crate) fn number(&self) -> usize {
        self.ticket
    }

    /// Waits for this ticket's turn.
    pub(crate) async fn wait(&mut self) {
        debug_assert_eq!(self.state, CollTicketState::Waiting);
        self.gate.wait(self.ticket).await;
        self.state = CollTicketState::Served;
    }

    /// Ends this ticket's turn after the collective finished, and lets the next one run.
    pub(crate) fn release(&mut self) {
        debug_assert_eq!(self.state, CollTicketState::Served);
        self.state = CollTicketState::Released;
        self.gate.release();
    }
}

impl Drop for CollTicket {
    fn drop(&mut self) {
        match self.state {
            CollTicketState::Waiting => self.gate.skip(self.ticket),
            CollTicketState::Released => {}
            CollTicketState::Served => {
                let why = if std::thread::panicking() {
                    "panicked"
                } else {
                    "was dropped"
                };
                tracing::error!(
                    target: "collective::ticket",
                    ticket = self.ticket,
                    "manual collective {why} part-way through; its memory region's collectives are now blocked on this PE"
                );
                eprintln!(
                    "[LAMELLAR ERROR] a collective operation {why} part-way through (ticket {}). The other PEs may still \
                     be writing this memory region's collective sync buffer, so it is not reused: every later \
                     put/get-based collective on this array or memory region will wait forever on this PE. Poll \
                     (spawn/block/await) collective handles to completion on every PE.",
                    self.ticket
                );
            }
        }
    }
}

// this is not intended to be accessed directly by a user
// it will be wrapped in either a shared region or local region
// in shared regions its wrapped in a darc which allows us to send
// to different nodes, in local its wrapped in Arc (we dont currently support sending to other nodes)
// for local we would probably need to develop something like a one-sided initiated darc...
pub(crate) struct MemoryRegion<T: Remote> {
    pub(crate) alloc: CommAlloc,
    // the synchronization allocation the Manual collectives (and the ticket gate below) run on; made only for shared
    // (Global/Sub) regions. `None` for local and externally registered regions, whose collectives panic by design.
    pub(crate) coll_sync_alloc: Option<Arc<CommAlloc>>,
    // local (never remotely visible) ticket lock guarding the Manual collective path's
    // shared sync region -- ensures PEs agree on which logical call "owns" the region even
    // when multiple calls are pipelined via spawn() before any are blocked on. Assumes all
    // PEs issue collectives against this array in the same program order (standard SPMD
    // assumption already required by this array's other collective protocols).
    pub(crate) coll_ticket: Arc<AtomicUsize>,
    pub(crate) coll_now_serving: Arc<CollTicketGate>,
    pe: usize,
    backend: Backend,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) rdma: Arc<Lamellae>,
    mode: Mode,
    // freeable: bool, //indicates if this object is responsible for freeing the underlying data -- calling as_base creates a new object that shares the same underlying data but we don't want to free it twice
    phantom: PhantomData<T>,
}

#[lamellar_prof::prof]
impl<T: Remote> MemoryRegion<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn new(
        num_elems: usize, //number of elements of type T
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        lamellae: &Arc<Lamellae>,
        alloc: AllocationType,
    ) -> MemoryRegion<T> {
        match MemoryRegion::try_new(num_elems, scheduler, counters, lamellae, alloc) {
            Ok(memreg) => memreg,
            Err(e) => {
                // Out of memory on the registered heap. Abort rather than panic: other PEs may
                // already be blocked on this allocation and unwinding cannot recover them.
                eprintln!(
                    "lamellar: out of memory allocating a memory region of {} elements x {} bytes = {} bytes: {e}",
                    num_elems,
                    std::mem::size_of::<T>(),
                    num_elems.saturating_mul(std::mem::size_of::<T>())
                );
                std::process::abort()
            }
        }
    }
    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn try_new(
        num_elems: usize, //number of elements of type T
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        lamellae: &Arc<Lamellae>,
        alloc: AllocationType,
    ) -> Result<MemoryRegion<T>, anyhow::Error> {
        Self::try_new_inner(num_elems, scheduler, counters, lamellae, alloc, true)
    }

    /// Like `try_new`, but a `Local` region's contents are left uninitialized.
    ///
    /// # Safety
    /// The caller must write every element before anything reads it.
    pub(crate) unsafe fn try_new_uninit(
        num_elems: usize, //number of elements of type T
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        lamellae: &Arc<Lamellae>,
        alloc: AllocationType,
    ) -> Result<MemoryRegion<T>, anyhow::Error> {
        Self::try_new_inner(num_elems, scheduler, counters, lamellae, alloc, false)
    }

    fn try_new_inner(
        num_elems: usize, //number of elements of type T
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        lamellae: &Arc<Lamellae>,
        alloc: AllocationType,
        zero: bool,
    ) -> Result<MemoryRegion<T>, anyhow::Error> {
        trace!(
            "creating new lamellar memory region size: {:?} align: {:?}",
            num_elems * std::mem::size_of::<T>(),
            std::mem::align_of::<T>()
        );
        let mut mode = Mode::Shared;
        let mut coll_sync_alloc = None;
        let alloc = if num_elems > 0 {
            if let AllocationType::Local = alloc {
                mode = Mode::Local;
                let (size, align) = (
                    num_elems * std::mem::size_of::<T>(),
                    std::mem::align_of::<T>(),
                );
                if zero {
                    lamellae.comm().rt_alloc(size, align)?
                } else {
                    lamellae.comm().rt_alloc_uninit(size, align)?
                }
            } else {
                let bytes = match &alloc {
                    AllocationType::Local => unreachable!(),
                    AllocationType::Global => {
                        (lamellae.comm().num_pes() + 2) * std::mem::size_of::<AtomicUsize>()
                    }
                    AllocationType::Sub(pes) => {
                        (pes.len() + 2) * std::mem::size_of::<AtomicUsize>()
                    }
                };
                let sync_alloc = lamellae.comm().alloc(
                    bytes,
                    alloc.clone(),
                    std::mem::align_of::<AtomicUsize>(),
                )?;
                let sync_slice = sync_alloc.as_comm_slice::<AtomicUsize>();
                sync_slice
                    .iter()
                    .for_each(|elem| elem.store(0, std::sync::atomic::Ordering::SeqCst)); // initialize sync array to 0

                coll_sync_alloc = Some(Arc::new(sync_alloc));
                lamellae.comm().alloc(
                    num_elems * std::mem::size_of::<T>(),
                    alloc,
                    std::mem::align_of::<T>(),
                )? //did we call team barrer before this?
            }
        } else {
            println!(
                "cant have zero sized memregion {:?}",
                std::backtrace::Backtrace::capture()
            );
            panic!("cant have zero sized memregion");
            // return Err(anyhow::anyhow!("cant have negative sized memregion"));
        };
        let temp = MemoryRegion {
            alloc,
            coll_sync_alloc,
            coll_ticket: Arc::new(AtomicUsize::new(0)),
            coll_now_serving: Arc::new(CollTicketGate::default()),
            pe: lamellae.comm().my_pe(),
            scheduler: scheduler.clone(),
            counters,
            backend: lamellae.comm().backend(),
            rdma: lamellae.clone(),
            mode,
            // freeable: true,
            phantom: PhantomData,
        };
        trace!(target: "lamellae_debug", "new memregion id: {:?} pe: {:?} alloc: {:?} num_bytes: {:?} mode: {:?} lamellae cnt: {:?}", temp.id(), temp.pe, temp.alloc, temp.alloc.num_bytes(), temp.mode, Arc::strong_count(&temp.rdma));
        Ok(temp)
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn from_remote_addr(
        addr: usize,
        pe: usize,
        num_bytes: usize,
        team: Darc<LamellarTeamRT>,
        lamellae: Arc<Lamellae>,
    ) -> Result<MemoryRegion<T>, anyhow::Error> {
        trace!(
            "creating new lamellar memory region from remote addr: {:?} pe: {:?} num_bytes: {:?}",
            addr, pe, num_bytes
        );
        let mem_region = Ok(MemoryRegion {
            alloc: lamellae
                .comm()
                .one_sided_alloc_from_remote_pe_and_addr(pe, addr, num_bytes),
            coll_sync_alloc: None,
            coll_ticket: Arc::new(AtomicUsize::new(0)),
            coll_now_serving: Arc::new(CollTicketGate::default()),
            pe,
            // num_elems,
            scheduler: team.scheduler.clone(),
            counters: team.counters(),
            backend: lamellae.comm().backend(),
            rdma: lamellae,
            mode: Mode::Remote,
            // freeable: true,
            phantom: PhantomData,
        });
        trace!(target: "lamellae_debug", "new memregion from remote addr id: {:?} pe: {:?} num_bytes: {:?} mode: {:?} lamellae cnt: {:?}", mem_region.as_ref().unwrap().id(), pe, num_bytes, Mode::Remote, Arc::strong_count(&mem_region.as_ref().unwrap().rdma));
        mem_region
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) unsafe fn to_base<B: Dist>(self) -> MemoryRegion<B> {
        //this is allowed as we consume the old object..
        assert_eq!(
            self.alloc.num_bytes() % std::mem::size_of::<B>(),
            0,
            "Error converting memregion to new base, does not align"
        );
        MemoryRegion {
            alloc: self.alloc.clone(),
            coll_sync_alloc: self.coll_sync_alloc.clone(),
            coll_ticket: self.coll_ticket.clone(),
            coll_now_serving: self.coll_now_serving.clone(),
            pe: self.pe,
            scheduler: self.scheduler.clone(),
            counters: self.counters.clone(),
            backend: self.backend,
            rdma: self.rdma.clone(),
            mode: self.mode,
            phantom: PhantomData,
        }
    }
    pub(crate) unsafe fn as_base<B: Remote>(&self) -> MemoryRegion<B> {
        assert_eq!(
            self.alloc.num_bytes() % std::mem::size_of::<B>(),
            0,
            "Error converting memregion to new base, does not align"
        );
        MemoryRegion {
            alloc: self.alloc.clone(),
            coll_sync_alloc: self.coll_sync_alloc.clone(),
            coll_ticket: self.coll_ticket.clone(),
            coll_now_serving: self.coll_now_serving.clone(),
            pe: self.pe,
            // num_elems: self.alloc.num_bytes() / std::mem::size_of::<B>(),
            scheduler: self.scheduler.clone(),
            counters: self.counters.clone(),
            backend: self.backend,
            rdma: self.rdma.clone(),
            mode: self.mode,
            // freeable: false,
            phantom: PhantomData,
        }
    }

    pub(crate) fn get_collective_sync_alloc(&self) -> Option<Arc<CommAlloc>> {
        self.coll_sync_alloc.clone()
    }

    /// Draws this region's next collective ticket, in call order; see [`CollTicket`].
    pub(crate) fn take_collective_ticket(&self) -> CollTicket {
        CollTicket::take(&self.coll_ticket, self.coll_now_serving.clone())
    }

    // # Safety (the `put*` and `get*` fns below)
    // The `CommAllocRdma` contract (lamellae/comm/rdma.rs) for this region's allocation, with `index`/`offset`
    // counting elements of `E` from its start: range on `pe`, alignment for the buffer forms, no conflicting access,
    // and buffer sources unwritten until the put completes.
    pub(crate) unsafe fn put<E: Remote>(&self, pe: usize, index: usize, data: E) -> RdmaHandle<E> {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant put value of type {:?} into memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!("put memregion {:?} index: {:?}", self.alloc, index);
        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc
                .inner_alloc
                .put(&self.scheduler, self.counters.clone(), data, pe, index)
        }
    }

    pub(crate) unsafe fn put_blocking<E: Remote>(&self, pe: usize, index: usize, data: E) {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant put value of type {:?} into memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!("put blocking memregion {:?} index: {:?}", self.alloc, index);
        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc
                .inner_alloc
                .put_blocking(&self.scheduler, data, pe, index)
        }
    }

    pub(crate) unsafe fn put_unmanaged<E: Remote>(&self, pe: usize, index: usize, data: E) {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant put value of type {:?} into memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!(
            "put unmanaged memregion {:?} index: {:?}",
            self.alloc, index
        );
        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe { self.alloc.inner_alloc.put_unmanaged(data, pe, index) }
    }

    // impl<T: AmDist+ 'static> MemoryRegionRDMA<T> for MemoryRegion<T> {
    /// copy data from local memory location into a remote memory location
    ///
    /// # Arguments
    ///
    /// * `pe` - id of remote PE to grab data from
    /// * `index` - offset into the remote memory window
    /// * `data` - address (which is "registered" with network device) of local input buffer that will be put into the remote memory
    /// the data buffer may not be safe to upon return from this call, currently the user is responsible for completion detection,
    /// or you may use the similar iput call (with a potential performance penalty);
    //#[tracing::instrument(skip(self, data), level = "debug")]
    pub(crate) unsafe fn put_buffer<E: Remote>(
        &self,
        pe: usize,
        index: usize,
        data: impl Into<MemregionRdmaInputInner<E>>,
    ) -> RdmaHandle<E> {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     println!("[LAMELLAR INTERNAL ERROR]: cant put buffer of type {:?} into memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!("put buffer memregion {:?} index: {:?}", self.alloc, index);
        let data = data.into();
        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc.inner_alloc.put_buffer(
                &self.scheduler,
                self.counters.clone(),
                data,
                pe,
                index,
            )
        }
    }

    pub(crate) unsafe fn put_buffer_unmanaged<E: Remote>(
        &self,
        pe: usize,
        index: usize,
        data: impl Into<MemregionRdmaInputInner<E>>,
    ) {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant put buffer of type {:?} into memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!("put buffer memregion {:?} index: {:?}", self.alloc, index);
        let data = data.into();
        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe { self.alloc.inner_alloc.put_buffer_unmanaged(data, pe, index) }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) unsafe fn put_all<E: Remote>(&self, offset: usize, data: E) -> RdmaHandle<E> {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant put value of type {:?} into memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!("put all memregion {:?} index: {:?}", self.alloc, offset);
        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc
                .inner_alloc
                .put_all(&self.scheduler, self.counters.clone(), data, offset)
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) unsafe fn put_all_unmanaged<E: Remote>(&self, offset: usize, data: E) {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant put value of type {:?} into memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!(
            "put all unmanaged memregion {:?} index: {:?}",
            self.alloc, offset
        );
        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe { self.alloc.inner_alloc.put_all_unmanaged(data, offset) };
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) unsafe fn put_all_buffer<E: Remote>(
        &self,
        offset: usize,
        data: impl Into<MemregionRdmaInputInner<E>>,
    ) -> RdmaHandle<E> {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant put buffer of type {:?} into memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!(
            "put all buffer memregion {:?} index: {:?}",
            self.alloc, offset
        );
        let data = data.into();

        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc.inner_alloc.put_all_buffer(
                &self.scheduler,
                self.counters.clone(),
                data,
                offset,
            )
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) unsafe fn put_all_buffer_unmanaged<E: Remote>(
        &self,
        offset: usize,
        data: impl Into<MemregionRdmaInputInner<E>>,
    ) {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant put buffer of type {:?} into memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!(
            "put all buffer unmanaged memregion {:?} index: {:?}",
            self.alloc, offset
        );
        let data = data.into();

        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc
                .inner_alloc
                .put_all_buffer_unmanaged(data, offset)
        };
    }

    pub(crate) unsafe fn get<E: Remote>(&self, pe: usize, index: usize) -> RdmaGetHandle<E> {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant get value of type {:?} from memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!("get memregion {:?} index: {:?}", self.alloc, index);

        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc
                .inner_alloc
                .get(&self.scheduler, self.counters.clone(), pe, index)
        }
    }

    pub(crate) unsafe fn blocking_get<E: Remote>(&self, pe: usize, index: usize) -> E {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant get value of type {:?} from memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!("get blocking memregion {:?} index: {:?}", self.alloc, index);

        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc
                .inner_alloc
                .blocking_get(&self.scheduler, pe, index)
        }
    }

    //TODO: once we have a reliable asynchronos get wait mechanism, we return a request handle,
    //data probably needs to be referenced count or lifespan controlled so we know it exists when the get trys to complete
    //in the handle drop method we will wait until the request completes before dropping...  ensuring the data has a place to go
    /// copy data from remote memory location into provided data buffer
    ///
    /// # Arguments
    ///
    /// * `pe` - id of remote PE to grab data from
    /// * `index` - offset into the remote memory window
    /// * `data` - address (which is "registered" with network device) of destination buffer to store result of the get
    pub(crate) unsafe fn get_buffer<E: Remote>(
        &self,
        pe: usize,
        index: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<E> {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant get buffer of type {:?} from memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!(
            "get buffer memregion pe: {:?} index: {:?} num_elems: {:?} alloc {:?}",
            pe, index, len, self.alloc
        );

        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc.inner_alloc.get_buffer(
                &self.scheduler,
                self.counters.clone(),
                pe,
                index,
                len,
            )
        }
    }
    pub(crate) unsafe fn blocking_get_buffer<E: Remote>(
        &self,
        pe: usize,
        index: usize,
        len: usize,
    ) -> Vec<E> {
        trace!(
            "get buffer blocking memregion {:?} index: {:?}",
            self.alloc, index
        );

        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc
                .inner_alloc
                .blocking_get_buffer(&self.scheduler, pe, index, len)
        }
    }

    pub(crate) unsafe fn get_into_buffer<E: Remote, B: AsLamellarBuffer<E>>(
        &self,
        pe: usize,
        index: usize,
        data: LamellarBuffer<E, B>,
    ) -> RdmaGetIntoBufferHandle<E, B> {
        trace!(
            "get into buffer memregion {:?} index: {:?}",
            self.alloc, index
        );

        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc.inner_alloc.get_into_buffer(
                &self.scheduler,
                self.counters.clone(),
                pe,
                index,
                data,
            )
        }
    }

    pub(crate) unsafe fn blocking_get_into_buffer<E: Remote, B: AsLamellarBuffer<E>>(
        &self,
        pe: usize,
        index: usize,
        data: LamellarBuffer<E, B>,
    ) {
        trace!(
            "get into buffer blocking memregion {:?} index: {:?}",
            self.alloc, index
        );

        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc
                .inner_alloc
                .blocking_get_into_buffer(&self.scheduler, pe, index, data)
        }
    }

    pub(crate) unsafe fn get_into_buffer_unmanaged<E: Remote, B: AsLamellarBuffer<E>>(
        &self,
        pe: usize,
        index: usize,
        data: LamellarBuffer<E, B>,
    ) {
        // if std::any::type_name::<R>() != std::any::type_name::<T>() {
        //     panic!("[LAMELLAR INTERNAL ERROR]: cant get into unmanaged buffer of type {:?} from memregion of type {:?} (use to_base to convert the memregion to the correct base type)",std::any::type_name::<R>(),std::any::type_name::<T>());
        // }
        trace!(
            "get into buffer unmanaged memregion {:?} index: {:?}",
            self.alloc, index
        );

        // SAFETY: this unsafe fn's caller provides the `CommAllocRdma` contract for this region's allocation
        // (`index`/`offset` are element offsets of `E` into it), which is passed on unchanged.
        unsafe {
            self.alloc
                .inner_alloc
                .get_into_buffer_unmanaged(pe, index, data)
        };
    }

    pub(crate) fn atomic_op<E: Remote>(
        &self,
        pe: usize,
        index: usize,
        op: AtomicOp<E>,
    ) -> AtomicOpHandle<E> {
        trace!("atomic_op memregion {:?} index: {:?}", self.alloc, index);
        self.alloc
            .inner_alloc
            .atomic_op(&self.scheduler, self.counters.clone(), op, pe, index)
    }
    pub(crate) fn atomic_op_blocking<E: Remote>(&self, pe: usize, index: usize, op: AtomicOp<E>) {
        trace!(
            "atomic_op blocking memregion {:?} index: {:?}",
            self.alloc, index
        );
        self.alloc
            .inner_alloc
            .atomic_op_blocking(&self.scheduler, op, pe, index)
    }
    pub(crate) fn atomic_op_unmanaged<E: Remote>(&self, pe: usize, index: usize, op: AtomicOp<E>) {
        trace!(
            "atomic_op unmanaged memregion {:?} index: {:?}",
            self.alloc, index
        );
        self.alloc.inner_alloc.atomic_op_unmanaged(op, pe, index)
    }

    pub(crate) fn atomic_op_all<E: Remote>(
        &self,
        offset: usize,
        op: AtomicOp<E>,
    ) -> AtomicOpHandle<E> {
        trace!(
            "atomic_op_all memregion {:?} index: {:?}",
            self.alloc, offset
        );
        self.alloc
            .inner_alloc
            .atomic_op_all(&self.scheduler, self.counters.clone(), op, offset)
    }
    pub(crate) fn atomic_op_all_unmanaged<E: Remote>(&self, offset: usize, op: AtomicOp<E>) {
        trace!(
            "atomic_op_all unmanaged memregion {:?} index: {:?}",
            self.alloc, offset
        );
        self.alloc.inner_alloc.atomic_op_all_unmanaged(op, offset)
    }

    pub(crate) fn atomic_fetch_op<E: Remote>(
        &self,
        pe: usize,
        index: usize,
        op: AtomicOp<E>,
    ) -> AtomicFetchOpHandle<E> {
        trace!(
            "atomic_fetch_op memregion {:?} index: {:?}",
            self.alloc, index
        );
        self.alloc.inner_alloc.atomic_fetch_op(
            &self.scheduler,
            self.counters.clone(),
            op,
            pe,
            index,
        )
    }

    pub(crate) fn atomic_fetch_op_blocking<E: Remote>(
        &self,
        pe: usize,
        index: usize,
        op: AtomicOp<E>,
    ) -> E {
        trace!(
            "atomic_fetch_op memregion {:?} index: {:?}",
            self.alloc, index
        );
        self.alloc
            .inner_alloc
            .atomic_fetch_op_blocking(&self.scheduler, op, pe, index)
    }

    pub(crate) fn reduce_all(
        &self,
        index: usize,
        len: usize,
        op: ReduceOp,
    ) -> CollectiveAllReduceOpHandle<T> {
        trace!("reduce_all memregion {:?} ", self.alloc,);
        self.alloc
            .inner_alloc
            .reduce_all(&self.scheduler, self.counters.clone(), index, len, op)
    }

    pub(crate) fn reduce_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        op: ReduceOp,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        trace!("reduce_all into buffer memregion {:?} ", self.alloc,);
        self.alloc.inner_alloc.reduce_all_into_buffer(
            &self.scheduler,
            self.counters.clone(),
            index,
            len,
            op,
            buffer,
        )
    }

    pub(crate) fn reduce_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
        op: ReduceOp,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        trace!("reduce_all in place memregion {:?} ", self.alloc,);
        self.alloc.inner_alloc.reduce_all_in_place(
            &self.scheduler,
            self.counters.clone(),
            src_and_dst,
            op,
        )
    }

    pub(crate) fn reduce(
        &self,
        op: ReduceOp,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T> {
        trace!(
            "reduce at root memregion {:?} root_pe: {:?}",
            self.alloc, root_pe
        );

        self.alloc.inner_alloc.reduce(
            &self.scheduler,
            self.counters.clone(),
            op,
            index,
            len,
            root_pe,
        )
    }

    pub(crate) fn reduce_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        op: ReduceOp,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        trace!("reduce at root memregion {:?}", self.alloc);

        self.alloc.inner_alloc.reduce_into_buffer(
            &self.scheduler,
            self.counters.clone(),
            op,
            index,
            len,
            root_or_buffer,
        )
    }

    // pub(crate) fn reduce_in_place(
    //     &self,
    //     op: ReduceOp,
    //     root_pe: usize,
    // ) -> CollectiveReduceInPlaceOpHandle<T> {
    //     trace!(
    //         "reduce at root memregion {:?} root_pe: {:?}",
    //         self.alloc,
    //         root_pe
    //     );

    //     self.alloc
    //         .inner_alloc
    //         .reduce_in_place(
    //             &self.scheduler,
    //             self.counters.clone(),
    //             op,
    //             root_pe
    //         )
    // }

    pub(crate) fn gather_all(&self, index: usize, len: usize) -> CollectiveAllGatherOpHandle<T> {
        trace!("gather_all memregion {:?} ", self.alloc,);
        self.alloc
            .inner_alloc
            .gather_all(&self.scheduler, self.counters.clone(), index, len)
    }

    pub(crate) fn gather_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B> {
        trace!("gather_all into buffer memregion {:?} ", self.alloc,);
        self.alloc.inner_alloc.gather_all_into_buffer(
            &self.scheduler,
            self.counters.clone(),
            index,
            len,
            buffer,
        )
    }

    pub(crate) fn gather(
        &self,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveGatherOpHandle<T> {
        trace!(
            "gather at root memregion {:?} root_pe: {:?}",
            self.alloc, root_pe
        );

        self.alloc
            .inner_alloc
            .gather(&self.scheduler, self.counters.clone(), index, len, root_pe)
    }

    pub(crate) fn gather_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B> {
        trace!("gather at root memregion {:?}", self.alloc);

        self.alloc.inner_alloc.gather_into_buffer(
            &self.scheduler,
            self.counters.clone(),
            index,
            len,
            root_or_buffer,
        )
    }

    pub(crate) fn alltoall(&self, index: usize, len: usize) -> CollectiveAllToAllOpHandle<T> {
        trace!("alltoall memregion {:?} ", self.alloc,);
        self.alloc
            .inner_alloc
            .alltoall(&self.scheduler, self.counters.clone(), index, len)
    }

    pub(crate) fn alltoall_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B> {
        trace!("alltoall into buffer memregion {:?} ", self.alloc,);
        self.alloc.inner_alloc.alltoall_into_buffer(
            &self.scheduler,
            self.counters.clone(),
            index,
            len,
            buffer,
        )
    }

    pub(crate) fn broadcast(
        &self,
        src_or_root_pe: BroadcastInput,
        len: usize,
    ) -> CollectiveBroadcastOpHandle<T> {
        // trace!(
        //     "broadcast memregion {:?} root pe {}",
        //     self.alloc,
        //     root_pe
        // );
        self.alloc.inner_alloc.broadcast(
            &self.scheduler,
            self.counters.clone(),
            src_or_root_pe,
            len,
        )
    }

    pub(crate) fn broadcast_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        target: RootSrcOrLamellarBuffer<T, B>,
        len: usize,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B> {
        trace!("broadcast into buffer memregion {:?}", self.alloc,);
        self.alloc.inner_alloc.broadcast_into_buffer(
            &self.scheduler,
            self.counters.clone(),
            target,
            len,
        )
    }

    pub(crate) fn scatter(
        &self,
        src_or_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterOpHandle<T> {
        // trace!(
        //     "scatter memregion {:?} root pe {}",
        //     self.alloc,
        //     root_pe
        // );
        self.alloc
            .inner_alloc
            .scatter(&self.scheduler, self.counters.clone(), src_or_pe, len)
    }

    pub(crate) fn scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        result: LamellarBuffer<T, B>,
        src_or_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B> {
        trace!("scatter into buffer memregion {:?}", self.alloc,);
        self.alloc.inner_alloc.scatter_into_buffer(
            &self.scheduler,
            self.counters.clone(),
            result,
            src_or_pe,
            len,
        )
    }

    pub(crate) fn reduce_scatter(
        &self,
        op: ReduceOp,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        trace!("reduce_scatter memregion {:?} ", self.alloc,);
        self.alloc.inner_alloc.reduce_scatter(
            &self.scheduler,
            self.counters.clone(),
            op,
            index,
            len,
        )
    }

    pub(crate) fn reduce_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        op: ReduceOp,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        trace!("reduce_scatter into buffer memregion {:?} ", self.alloc,);
        self.alloc.inner_alloc.reduce_scatter_into_buffer(
            &self.scheduler,
            self.counters.clone(),
            op,
            index,
            len,
            buffer,
        )
    }

    pub(crate) fn wait_all(&self) {
        self.rdma.comm().wait_all();
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn addr(&self) -> MemResult<CommAllocAddr> {
        if self.mode == Mode::Remote {
            return Err(MemRegionError::MemNotLocalError);
        }
        Ok(self.alloc.inner_alloc.addr())
    }

    /// Number of `T` elements in the local allocation (0 for a remote region). Reads no element, so it needs none
    /// of [`Self::as_slice`]'s guarantees.
    pub(crate) fn local_len(&self) -> usize {
        if self.mode == Mode::Remote {
            return 0;
        }
        self.alloc.num_bytes() / std::mem::size_of::<T>()
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    ///
    /// Shared view of the local allocation (empty for a remote region). Built directly as `&[T]`, never through
    /// `as_mut_slice`: a transient `&mut` over the whole allocation would invalidate other live views and race with
    /// RDMA readers. For the length alone use [`Self::local_len`]; for a word other PEs write, `atomic_load_usize`.
    ///
    /// # Safety
    /// While the returned slice is alive, nothing may write any part of the allocation: no local `&mut`/raw-pointer
    /// write and no incoming RDMA put or atomic from another PE.
    pub(crate) unsafe fn as_slice(&self) -> &[T] {
        if self.mode == Mode::Remote {
            return &[];
        }
        // SAFETY: `as_mut_ptr` only casts the allocation's address; nothing is dereferenced here.
        let base = unsafe { self.alloc.as_mut_ptr::<T>() }.cast_const();
        // SAFETY: a non-remote region's allocation is local, valid for `num_bytes()` bytes, aligned for `T` and
        // initialised; the caller guarantees no writer while the view lives (see the `# Safety` contract of this fn).
        unsafe {
            std::slice::from_raw_parts(base, self.alloc.num_bytes() / std::mem::size_of::<T>())
        }
    }

    /// Reads element `index` of this (local) region as an atomic `usize`, for memory that another PE writes
    /// through the network.
    ///
    /// `as_slice()[index]` is a plain read that the compiler may hoist out of a wait loop, so a
    /// `while region.as_slice()[pe] != expected` wait on a remotely written word may never exit (review finding
    /// CORE-9). Wait loops on remotely written words use this instead. Only for `T` with the size and alignment of
    /// `usize`. Panics on a remote region or an out-of-range index.
    pub(crate) fn atomic_load_usize(
        &self,
        index: usize,
        order: std::sync::atomic::Ordering,
    ) -> usize {
        const {
            assert!(std::mem::size_of::<T>() == std::mem::size_of::<usize>());
            assert!(std::mem::align_of::<T>() == std::mem::align_of::<usize>());
        }
        assert!(
            self.mode != Mode::Remote,
            "atomic_load_usize on a remote memory region"
        );
        let len = self.alloc.num_bytes() / std::mem::size_of::<T>();
        assert!(
            index < len,
            "memory region index {index} out of range (len {len})"
        );
        // SAFETY: `as_mut_ptr` only casts the allocation's address; nothing is dereferenced here.
        let base = unsafe { self.alloc.as_mut_ptr::<T>() };
        // SAFETY: the region is local and `index < len` (checked above), so the offset stays inside the allocation.
        let slot = unsafe { base.add(index) }.cast::<usize>();
        // SAFETY: `slot` is a live, aligned `usize`-sized slot in this allocation (`T` has the size and alignment of
        // `usize`, checked at compile time above), and it comes from the allocation's address, not from a reference.
        let word = unsafe { std::sync::atomic::AtomicUsize::from_ptr(slot) };
        word.load(order)
    }

    /// Sets every byte of the local allocation to zero, through the raw address (no `&mut [T]` over the region is
    /// formed). No-op for a remote region.
    ///
    /// # Safety
    /// Nothing else (local code or a remote PE's RDMA/atomic) may read or write the region while this runs, and
    /// all-zero bytes must be a valid `T`.
    pub(crate) unsafe fn zero_local(&self) {
        if self.mode == Mode::Remote {
            return;
        }
        // SAFETY: `as_mut_ptr` only casts the allocation's address; nothing is dereferenced here.
        let base = unsafe { self.alloc.as_mut_ptr::<u8>() };
        // SAFETY: a non-remote region's allocation is local and valid for `num_bytes()` bytes; the caller excludes
        // every other access while it is written and guarantees zero bytes are a valid `T`.
        unsafe { std::ptr::write_bytes(base, 0, self.alloc.num_bytes()) };
    }

    /// Writes `val` to every element of the local allocation, through the raw address: the bytes before the call need
    /// not be valid `T`s (a fresh allocation), so no `&mut [T]` over them is formed. No-op for a remote region.
    ///
    /// # Safety
    /// Nothing else (local code or a remote PE's RDMA/atomic) may read or write the region while this runs.
    pub(crate) unsafe fn fill_local(&self, val: T) {
        if self.mode == Mode::Remote {
            return;
        }
        // SAFETY: `as_mut_ptr` only casts the allocation's address; nothing is dereferenced here.
        let base = unsafe { self.alloc.as_mut_ptr::<T>() };
        for i in 0..self.alloc.num_bytes() / std::mem::size_of::<T>() {
            // SAFETY: a non-remote region's allocation is local and valid for `num_bytes()` bytes, so element `i` is in
            // bounds.
            let slot = unsafe { base.add(i) };
            // SAFETY: `slot` is in bounds (above) and aligned for `T`; `write` does not read or drop the old bytes, and
            // the caller excludes every other access while this runs.
            unsafe { slot.write(val) };
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    ///
    /// # Safety
    /// The caller must ensure no other reference (local or remote RDMA) reads or writes the region while the returned slice is alive.
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub(crate) unsafe fn as_mut_slice(&self) -> &mut [T] {
        if self.mode == Mode::Remote {
            return &mut [];
        }
        // trace!(
        //     "as_mut_slice memregion {:?} num_elems: {:?} size: {:?} calced elems: {:?}",
        //     self.alloc,
        //     self.num_elems,
        //     self.alloc.num_bytes(),
        //     self.alloc.num_bytes() / std::mem::size_of::<T>()
        // );
        // SAFETY: `as_mut_ptr` only casts the allocation's address; nothing is dereferenced here.
        let base = unsafe { self.alloc.as_mut_ptr::<T>() };
        // SAFETY: a non-remote region's allocation is local, valid for `num_bytes()` bytes and aligned for `T`;
        // the caller guarantees no other reference aliases it (see the `# Safety` contract of this fn).
        unsafe {
            std::slice::from_raw_parts_mut(base, self.alloc.num_bytes() / std::mem::size_of::<T>())
        }
    }

    // //#[tracing::instrument(skip_all, level = "debug")]
    // pub(crate) fn as_mut_ptr(&self) -> MemResult<*mut T> {
    //     if self.mode == Mode::Remote {
    //         return Err(MemRegionError::MemNotLocalError);
    //     }
    //     unsafe { Ok(self.alloc.as_mut_ptr()) }
    // }
}
impl<T: Remote> MemoryRegion<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    ///
    /// # Safety
    /// The caller must ensure no other reference (local or remote RDMA) reads or writes the region while the returned slice is alive.
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub(crate) unsafe fn as_casted_mut_slice<R: Remote>(&self) -> MemResult<&mut [R]> {
        if self.mode == Mode::Remote {
            return Ok(&mut []);
        }
        if !self
            .alloc
            .num_bytes()
            .is_multiple_of(std::mem::size_of::<R>())
        {
            return Err(MemRegionError::MemNotAlignedError);
        }
        // SAFETY: `as_mut_ptr` only casts the allocation's address; nothing is dereferenced here.
        let base = unsafe { self.alloc.as_mut_ptr::<R>() };
        // SAFETY: the allocation is local and valid for `num_bytes()` bytes; the check above ensures the byte length
        // is a multiple of `size_of::<R>()`; the caller guarantees no aliasing references exist.
        Ok(unsafe {
            std::slice::from_raw_parts_mut(base, self.alloc.num_bytes() / std::mem::size_of::<R>())
        })
    }
    // //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn as_casted_mut_ptr<R: Remote>(&self) -> MemResult<*mut R> {
        if self.mode == Mode::Remote {
            return Err(MemRegionError::MemNotLocalError);
        }
        // SAFETY: only produces a raw pointer to the local allocation; dereferencing it is the caller's responsibility.
        unsafe { Ok(self.alloc.as_mut_ptr()) }
    }

    pub(crate) unsafe fn as_comm_slice(&self) -> MemResult<CommSlice<T>> {
        if self.mode == Mode::Remote {
            return Err(MemRegionError::MemNotLocalError);
        }
        Ok(self.alloc.as_comm_slice())
    }
}

#[lamellar_prof::prof]
impl<T: Remote> MemoryRegion<T> {
    pub(crate) fn atomic_compare_exchange<E: Remote + PartialEq>(
        &self,
        pe: usize,
        index: usize,
        current: E,
        new: E,
    ) -> crate::lamellae::AtomicCompareExchangeOpHandle<E> {
        trace!(
            "atomic_compare_exchange memregion {:?} index: {:?}",
            self.alloc, index
        );
        self.alloc.inner_alloc.atomic_compare_exchange(
            &self.scheduler,
            self.counters.clone(),
            current,
            new,
            pe,
            index,
        )
    }

    pub(crate) fn atomic_compare_exchange_blocking<E: Remote + PartialEq>(
        &self,
        pe: usize,
        index: usize,
        current: E,
        new: E,
    ) -> Result<E, E> {
        trace!(
            "atomic_compare_exchange blocking memregion {:?} index: {:?}",
            self.alloc, index
        );
        self.alloc.inner_alloc.atomic_compare_exchange_blocking(
            &self.scheduler,
            current,
            new,
            pe,
            index,
        )
    }
}

#[lamellar_prof::prof]
impl<T: Remote> MemRegionId for MemoryRegion<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn id(&self) -> usize {
        self.alloc.inner_alloc.addr().into()
    }
}

/// The interface for allocating shared and onesided memory regions
pub trait RemoteMemoryRegion {
    #[doc(alias = "Collective")]
    /// Allocate a shared memory region from the asymmetric heap.
    /// There will be `size` number of `T` elements on each PE.
    ///
    /// Note: If there is not enough memory in the lamellar heap on the calling PE
    /// this call will trigger a "heap grow" operation (initiated and handled by the runtime),
    /// this behavior can be disabled by setting the env variable "LAMELLAR_HEAP_MODE=static",
    /// in which case this call will cause a panic if there is not enough memory.
    ///
    /// Alternatively, you can use the `try_alloc_shared_mem_region` method which returns
    /// a `Result` and allows you to handle the error case when there is not enough memory.
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `team` to enter the call otherwise deadlock will occur (i.e. team barriers are being called internally)
    ///
    fn alloc_shared_mem_region<T: Remote + std::marker::Sized>(
        &self,
        size: usize,
    ) -> SharedMemoryRegionHandle<T>;

    #[doc(alias = "Collective")]
    /// Allocate a shared memory region from the asymmetric heap.
    /// There will be `size` number of `T` elements on each PE.
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `team` to enter the call otherwise deadlock will occur (i.e. team barriers are being called internally)
    ///
    fn try_alloc_shared_mem_region<T: Remote + std::marker::Sized>(
        &self,
        size: usize,
    ) -> FallibleSharedMemoryRegionHandle<T>;

    #[doc(alias = "Collective")]
    /// Collectively register `len` elements of memory the caller already owns (for example a global or a buffer
    /// from another allocator, such as the program's `.data`/`.bss`) as a [`SharedMemoryRegion`], so that other PEs
    /// can put, get and perform atomics on it.
    ///
    /// Every PE must make the call, in the same order relative to other registrations and allocations, but the
    /// address and length may differ between PEs. Indices into the region are relative to each PE's own range.
    ///
    /// The runtime never allocates, moves or frees this memory: dropping the region only deregisters it.
    /// Only put, get and atomic operations are supported on the result; **collective operations on it panic**.
    ///
    /// Returns an error if the backend cannot register external memory, `ptr` is not aligned for `T`, `len` is
    /// zero, the range overlaps one that is already registered, or the call is made on a sub-team. The error
    /// should arise the same way on every PE; a failure on only some PEs can leave the others waiting inside the
    /// collective registration.
    ///
    /// Backend notes:
    /// * libfabric, libfabric, ucx and ucx register the range in place.
    /// * shmem is opt-in (`LAMELLAR_SHMEM_EXTERNAL=1`), needs a page-aligned start, and remaps the range
    ///   `MAP_SHARED` onto a shared file. That remap is permanent: it is not undone when the region is dropped, and
    ///   the range stays shared with any `fork()`ed child.
    /// * other backends return an error.
    ///
    /// # Safety
    /// * `ptr` must be valid for reads and writes of `len` elements and must stay mapped and writable until the
    ///   region (including every clone, and any copy sent to another PE) has been dropped on all PEs.
    /// * Drop the region, and wait for outstanding unmanaged operations (`wait_all`), before the
    ///   [`LamellarWorld`](crate::LamellarWorld) is dropped.
    /// * Mutual exclusivity is not enforced: other PEs may read and write the range at any time.
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `team` to enter the call otherwise deadlock will occur
    /// (i.e. team barriers are being called internally).
    unsafe fn try_register_external_shared_mem_region<T: Remote + std::marker::Sized>(
        &self,
        ptr: *mut T,
        len: usize,
    ) -> FallibleSharedMemoryRegionHandle<T>;

    #[doc(alias("One-sided", "onesided"))]
    /// Allocate a one-sided memory region from the internal lamellar heap.
    /// This region only exists on the calling PE, but the returned handle can be
    /// sent to other PEs allowing remote access to the region.
    /// There will be `size` number of `T` elements on the calling PE.
    ///
    /// Note: If there is not enough memory in the lamellar heap on the calling PE
    /// this call will trigger a "heap grow" operation (initiated and handled by the runtime),
    /// this behavior can be disabled by setting the env variable "LAMELLAR_HEAP_MODE=static",
    /// in which case this call will cause a panic if there is not enough memory.
    ///
    /// Alternatively, you can use the `try_alloc_one_sided_mem_region` method which returns
    /// a `Result` and allows you to handle the error case when there is not enough memory.
    ///
    /// # One-sided Operation
    /// the calling PE will allocate the memory region locally, without intervention from the other PEs.
    ///
    fn alloc_one_sided_mem_region<T: Remote + std::marker::Sized>(
        &self,
        size: usize,
    ) -> OneSidedMemoryRegion<T>;

    #[doc(alias("One-sided", "onesided"))]
    /// Allocate a one-sided memory region from the internal lamellar heap.
    /// This region only exists on the calling PE, but the returned handle can be
    /// sent to other PEs allowing remote access to the region.
    /// There will be `size` number of `T` elements on the calling PE.
    ///
    /// # One-sided Operation
    /// the calling PE will allocate the memory region locally, without intervention from the other PEs.
    ///
    fn try_alloc_one_sided_mem_region<T: Remote + std::marker::Sized>(
        &self,
        size: usize,
    ) -> Result<OneSidedMemoryRegion<T>, anyhow::Error>;
}

/// Process-wide record of the caller-owned ranges currently registered with the network, as `(start, bytes)`.
///
/// The backends key their allocation tables on the base address, so registering the same or an overlapping range
/// twice would collide; [`MemoryRegion::try_new_external`] rejects it up front. Entries are removed by
/// [`MemoryRegion::release_external`] when the distributed object holding the region is finally dropped.
static EXTERNAL_RANGES: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());

impl<T: Remote> MemoryRegion<T> {
    /// Register `num_elems` elements of caller-owned memory at `ptr` as a shared region.
    ///
    /// The runtime neither allocates nor frees this memory: dropping the region only deregisters it. Backends that
    /// cannot register external memory return an error. The registration itself is collective across the world, so
    /// every PE must call this (in the same order relative to other registrations and allocations).
    ///
    /// # Safety
    /// `ptr` must be valid for reads and writes of `num_elems` elements and stay mapped and writable until the
    /// distributed object holding the returned region has been dropped on every PE.
    pub(crate) unsafe fn try_new_external(
        ptr: *mut T,
        num_elems: usize,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        lamellae: &Arc<Lamellae>,
    ) -> Result<MemoryRegion<T>, anyhow::Error> {
        let size = num_elems * std::mem::size_of::<T>();
        if size == 0 {
            return Err(anyhow::anyhow!(
                "cannot register an empty external memory range"
            ));
        }
        let start = ptr as usize;
        if !start.is_multiple_of(std::mem::align_of::<T>()) {
            return Err(anyhow::anyhow!(
                "external memory at {start:#x} is not aligned for the requested element type (align {})",
                std::mem::align_of::<T>()
            ));
        }
        {
            let mut ranges = EXTERNAL_RANGES.lock().unwrap();
            if let Some((s, l)) = ranges
                .iter()
                .find(|&&(s, l)| start < s + l && s < start + size)
            {
                return Err(anyhow::anyhow!(
                    "external memory {start:#x}+{size} overlaps the already registered range {s:#x}+{l}"
                ));
            }
            ranges.push((start, size));
        }
        let alloc = match lamellae.comm().register_external(ptr.cast::<u8>(), size) {
            Ok(alloc) => alloc,
            Err(e) => {
                EXTERNAL_RANGES.lock().unwrap().retain(|&(s, _)| s != start);
                return Err(e.into());
            }
        };
        Ok(MemoryRegion {
            alloc,
            coll_sync_alloc: None, // collectives are not supported on external memory
            coll_ticket: Arc::new(AtomicUsize::new(0)),
            coll_now_serving: Arc::new(CollTicketGate::default()),
            pe: lamellae.comm().my_pe(),
            scheduler: scheduler.clone(),
            counters,
            backend: lamellae.comm().backend(),
            rdma: lamellae.clone(),
            mode: Mode::Shared,
            phantom: PhantomData,
        })
    }
}

impl MemoryRegion<u8> {
    /// Drop hook for the `Darc` that holds an external region: runs once, after every PE has released the object,
    /// and makes the range registrable again. (Deregistering the memory itself happens when the allocation drops.)
    pub(crate) fn release_external(&mut self) -> bool {
        let start: usize = self.alloc.inner_alloc.addr().into();
        EXTERNAL_RANGES.lock().unwrap().retain(|&(s, _)| s != start);
        true
    }
}

impl<T: Remote> Drop for MemoryRegion<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn drop(&mut self) {
        trace!(target: "lamellae_debug", "dropping memory region lamellae cnt: {:?}", Arc::strong_count(&self.rdma));
        // println!("trying to dropping mem region {:?}", self);
        // if self.freeable {
        //     match self.mode {
        //         Mode::Local => self.rdma.comm().rt_free(self.alloc.clone()),
        //         Mode::Shared => self.rdma.comm().free(self.alloc.clone()),
        //         Mode::Remote => {}
        //     }
        // }
        // println!("dropping mem region {:?}",self);
    }
}

impl<T: Remote> std::fmt::Debug for MemoryRegion<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // write!(f, "{:?}", slice)
        write!(
            f,
            "addr {:#x} size {:?} backend {:?}", // cnt: {:?}",
            self.alloc.comm_addr(),
            self.alloc.num_bytes(),
            self.backend,
            // self.freeable // self.cnt.load(Ordering::SeqCst)
        )
    }
}

#[cfg(test)]
mod coll_ticket_tests {
    use super::{CollTicket, CollTicketGate};
    use futures_util::FutureExt;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    fn gate() -> (AtomicUsize, Arc<CollTicketGate>) {
        (AtomicUsize::new(0), Arc::new(CollTicketGate::default()))
    }

    // true when `t`'s turn has come (its wait resolves at once)
    fn served_now(t: &mut CollTicket) -> bool {
        t.wait().now_or_never().is_some()
    }

    #[test]
    fn dropped_unpolled_ticket_does_not_wedge_the_next() {
        let (ctr, g) = gate();
        let first = CollTicket::take(&ctr, g.clone());
        let mut second = CollTicket::take(&ctr, g.clone());
        drop(first); // H-14: a collective handle dropped before its first poll
        assert!(served_now(&mut second));
        second.release();
    }

    #[test]
    fn ticket_dropped_while_queued_is_skipped_when_its_turn_comes() {
        let (ctr, g) = gate();
        let mut first = CollTicket::take(&ctr, g.clone());
        let second = CollTicket::take(&ctr, g.clone());
        let mut third = CollTicket::take(&ctr, g.clone());
        assert!(served_now(&mut first));
        assert!(!served_now_peek(&g, 2));
        drop(second); // queued behind `first`
        first.release();
        assert!(served_now(&mut third));
        third.release();
        assert_eq!(g.now_serving.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn ticket_dropped_mid_operation_leaves_the_gate_stuck() {
        let (ctr, g) = gate();
        let mut first = CollTicket::take(&ctr, g.clone());
        let mut second = CollTicket::take(&ctr, g.clone());
        assert!(served_now(&mut first));
        drop(first); // served, never released: remote PEs may still be writing the sync buffer
        assert!(!served_now(&mut second));
        // `second` is still waiting, so dropping it skips it rather than reporting a stuck operation
    }

    fn served_now_peek(g: &CollTicketGate, ticket: usize) -> bool {
        g.now_serving.load(std::sync::atomic::Ordering::SeqCst) == ticket
    }
}
