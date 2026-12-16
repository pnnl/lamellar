#![deny(unsafe_op_in_unsafe_fn)]

// Reviewed unsafe-operation boundaries cover RDMA/atomic/pointer adapters, constructors,
// external registration, casts, registered-view/RT traits and collective forwarding.
// Region ownership is not exclusion of aliases:
// unsafe callers retain range/type/initialization/atomic-domain and asynchronous access obligations.
// Raw-byte/padding and existing allocator address-provenance limitations are not solved by this lint.
// Unmanaged completion behavior and caller-managed lifetime obligations are deliberately unchanged.

use crate::active_messaging::RemotePtr;
use crate::array::{LamellarRead, LamellarWrite, TeamTryFrom};
use crate::darc::Darc;
use crate::lamellae::collective::{
    CollectiveAllReduceInPlaceOpHandle, CollectiveAllReduceIntoBufferOpHandle,
    CollectiveBroadcastIntoBufferOpHandle, CollectiveBroadcastOpHandle,
    CollectiveGatherIntoBufferOpHandle, CollectiveGatherOpHandle,
};
use crate::lamellae::{
    AllocationType, AtomicCompareExchangeOpHandle, LamellaeUtil, RdmaGetBufferHandle,
    RdmaGetIntoBufferHandle,
};
use crate::{LamellarEnv, LamellarTeam, memregion::*};

// use crate::active_messaging::AmDist;
use core::marker::PhantomData;
// use serde::ser::Serialize;
use std::sync::Arc;

use tracing::trace;

/// A Shared Memory Region is a [RemoteMemoryRegion] that has only been allocated on multiple PEs.
///
/// The memory region provides RDMA access to any PE which has a handle to the region.
///
/// SharedMemoryRegions implement distributed reference counting, so their handles can be sent along in active messages
/// to other Remote PE's, and it is gauranteed that the memory regions on each PE will remain valid as long as a single reference
/// exists on any PE anywhere in the distributed system (even if the original allocating PEs drops all local references to the memory region)
///
/// SharedMemoryRegions are constructed using either the LamellarWorld instance or a LamellarTeam instance.
///
/// Memory Regions are low-level unsafe abstraction not really intended for use in higher-level applications
///
/// # Collectives
/// The collective operations (`sum_all`, `gather_all`, `broadcast_*`, ...) need a small synchronization allocation that is
/// made together with the region, so they are available for regions allocated through `alloc_shared_mem_region` on a team
/// or the world. Local regions and regions built over externally registered memory have no such allocation: calling a
/// collective on one panics. This is by design; allocate a shared region and copy the data into it instead.
///
/// The operations the backend has no native version of run as put/get algorithms, which build zero-filled scratch
/// buffers, so for those the all-zero bit pattern must be a valid element (it is for the integer and float types; it is
/// not for `NonZero*`).
///
/// # Warning
/// Unless you are very confident in low level distributed memory access it is highly recommended you utilize the
/// [LamellarArray][crate::array::LamellarArray]  interface to construct and interact with distributed memory.
///
/// # Examples
///
///
///```
/// use lamellar::memregion::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
///
/// let world_mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1000).block();
/// ```
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct SharedMemoryRegion<T: Remote> {
    pub(crate) mr: Darc<MemoryRegion<u8>>,
    sub_region_offset: usize,
    sub_region_size: usize,
    phantom: PhantomData<T>,
}

impl<T: Remote> LamellarEnv for SharedMemoryRegion<T> {
    // `my_pe` and `num_pes` read the runtime team and do not go through `self.mr.team()`: that builds a user-facing
    // team handle each call, and dropping the handle of a sub-team tears the team down (a barrier, and its removal
    // from the parent), so asking a sub-team region for its PE would hang the team.
    fn my_pe(&self) -> usize {
        self.mr
            .inner()
            .rt_team()
            .team_pe_id()
            .expect("PE is apart of team")
    }
    fn num_pes(&self) -> usize {
        self.mr.inner().rt_team().num_pes()
    }
    fn num_threads_per_pe(&self) -> usize {
        self.mr.team().num_threads_per_pe()
    }
    fn world(&self) -> Arc<LamellarTeam> {
        self.mr.team().world()
    }
    fn team(&self) -> Arc<LamellarTeam> {
        self.mr.team().team()
    }
}

impl<T: Remote> crate::active_messaging::DarcSerde for SharedMemoryRegion<T> {
    fn ser(&self, num_pes: usize, darcs: &mut Vec<RemotePtr>) {
        self.mr.serialize_update_cnts(num_pes);
        darcs.push(RemotePtr::NetworkDarc(self.mr.clone().into()));
    }
}

impl<T: Remote> SharedMemoryRegion<T> {
    // pub(crate) fn new(
    //     size: usize,
    //     team: Darc<LamellarTeamRT>,
    //     alloc: AllocationType,
    // ) -> SharedMemoryRegionHandle<T> {
    //     SharedMemoryRegion::try_new(size, team, alloc).expect("Out of memory")
    // }
    pub(crate) fn lamellae(&self) -> Arc<crate::lamellae::Lamellae> {
        self.mr.rdma.clone()
    }

    #[deny(unsafe_op_in_unsafe_fn)]
    pub(crate) fn new(
        size: usize,
        team: Darc<LamellarTeamRT>,
        alloc: AllocationType,
    ) -> SharedMemoryRegionHandle<T> {
        // println!("creating new shared mem region {:?} {:?}",size,alloc);

        SharedMemoryRegionHandle {
            team: team.clone(),
            launched: false,
            creation_future: Box::pin(async move {
                team.async_barrier().await;
                let mut mr_t = MemoryRegion::<T>::try_new(
                    size,
                    &team.scheduler,
                    team.counters(),
                    &team.lamellae,
                    alloc.clone(),
                );
                while let Err(_e) = mr_t {
                    crate::utils::yield_now().await;
                    team.lamellae
                        .request_new_alloc(size * std::mem::size_of::<T>())
                        .await;
                    mr_t = MemoryRegion::try_new(
                        size,
                        &team.scheduler,
                        team.counters(),
                        &team.lamellae,
                        alloc.clone(),
                    );
                }

                // SAFETY: the successful allocation owns size * size_of::<T>() registered bytes. Rebinding its
                // ownership to u8 preserves the allocation and never reads elements or constructs typed references;
                // alignment and byte-length divisibility hold for u8. Typed access still requires initialized T.
                let mr = unsafe {
                    mr_t.expect("enough memory should have been allocated")
                        .to_base::<u8>()
                };
                SharedMemoryRegion {
                    mr: Darc::async_try_new_with_drop(
                        team.clone(),
                        mr,
                        crate::darc::DarcMode::Darc,
                        None,
                    )
                    .await
                    .expect("memregions can only be created on a member of the team"),
                    sub_region_offset: 0,
                    sub_region_size: size,
                    phantom: PhantomData,
                }
            }),
        }
    }

    #[deny(unsafe_op_in_unsafe_fn)]
    pub(crate) fn try_new(
        size: usize,
        team: Darc<LamellarTeamRT>,
        alloc: AllocationType,
    ) -> FallibleSharedMemoryRegionHandle<T> {
        // println!("creating new shared mem region {:?} {:?}",size,alloc);

        FallibleSharedMemoryRegionHandle {
            team: team.clone(),
            launched: false,
            creation_future: Box::pin(async move {
                team.async_barrier().await;
                let mr_t: MemoryRegion<T> = MemoryRegion::try_new(
                    size,
                    &team.scheduler,
                    team.counters(),
                    &team.lamellae,
                    alloc,
                )?;
                // SAFETY: this successful allocation remains owned through the byte-based Darc. u8 requires no
                // stronger alignment or length divisibility, and to_base does not read uninitialized T elements.
                let mr = unsafe { mr_t.to_base::<u8>() };
                let res: Result<SharedMemoryRegion<T>, anyhow::Error> = Ok(SharedMemoryRegion {
                    mr: Darc::async_try_new_with_drop(
                        team.clone(),
                        mr,
                        crate::darc::DarcMode::Darc,
                        None,
                    )
                    .await
                    .expect("memregions can only be created on a member of the team"),
                    sub_region_offset: 0,
                    sub_region_size: size,
                    phantom: PhantomData,
                });
                res
            }),
        }
    }

    /// Collectively register caller-owned storage; the returned lazy handle does not own that storage.
    ///
    /// # Safety
    /// The caller must supply a suitably aligned, mapped, writable range for len T elements on every world PE,
    /// enter registration in the same collective order, and retain each backing allocation until registration
    /// completes and every distributed region reference and pending operation has been released. Registration does
    /// not initialize T or exclude local/remote aliases; typed accesses require valid values and synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    pub(crate) unsafe fn try_new_external(
        ptr: *mut T,
        len: usize,
        team: Darc<LamellarTeamRT>,
    ) -> FallibleSharedMemoryRegionHandle<T> {
        // raw pointers are not Send; the address is only used again on this PE
        let ptr = ptr as usize;
        FallibleSharedMemoryRegionHandle {
            team: team.clone(),
            launched: false,
            creation_future: Box::pin(async move {
                if team.num_pes != team.num_world_pes {
                    // registering external memory is collective over the whole world, not a sub-team
                    return Err(anyhow::anyhow!(
                        "external memory can only be registered by the world team"
                    ));
                }
                team.async_barrier().await;
                // SAFETY: this unsafe constructor's caller keeps the original local allocation mapped and
                // writable through lazy registration and the distributed region lifetime. The address is only
                // restored on its originating PE; the existing exposed-address boundary is unchanged. The world
                // restriction and barrier preserve the underlying registration's collective participation.
                let mr_t: MemoryRegion<T> = unsafe {
                    MemoryRegion::try_new_external(
                        ptr as *mut T,
                        len,
                        &team.scheduler,
                        team.counters(),
                        &team.lamellae,
                    )
                }?;
                // SAFETY: rebinding the registration owner to u8 preserves its bytes and backing ownership;
                // it creates no reference or initialized-byte copy. The Darc drop hook releases registration,
                // not caller storage, whose lifetime remains the external constructor caller's responsibility.
                let mr = unsafe { mr_t.to_base::<u8>() };
                Ok(SharedMemoryRegion {
                    mr: Darc::async_try_new_with_drop(
                        team.clone(),
                        mr,
                        crate::darc::DarcMode::Darc,
                        Some(MemoryRegion::<u8>::release_external),
                    )
                    .await
                    .expect("memregions can only be created on a member of the team"),
                    sub_region_offset: 0,
                    sub_region_size: len,
                    phantom: PhantomData,
                })
            }),
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Return a slice of the local (to the calling PE) data of the memory region
    ///
    /// Returns a 0-length slice if the PE does not contain any local data associated with this memory region
    ///
    /// # Safety
    /// The selected local elements must be initialized valid `T` values. For the returned reference's lifetime,
    /// prevent writes and mutable references to this range, including remote RDMA/atomic operations and access
    /// through cloned handles. Wait for conflicting asynchronous operations to complete before borrowing it.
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
    /// let slice = unsafe{mem_region.as_slice()};
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn as_slice(&self) -> &[T] {
        // SAFETY: the caller guarantees initialized elements and no conflicting access for this self-borrow;
        // the region owns its backing and the trait implementation selects only this subregion.
        unsafe { RegisteredMemoryRegion::as_slice(self) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Return a mutable slice of the local (to the calling PE) data of the memory region
    ///
    /// Returns a 0-length slice if the PE does not contain any local data associated with this memory region
    ///
    /// # Safety
    /// The selected local elements must be initialized valid `T` values. Ensure exclusive access to this range
    /// for the returned reference's lifetime, including no overlapping references, cloned-handle accesses or
    /// remote operations. Complete outstanding conflicting asynchronous operations before borrowing it.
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
    /// let slice =unsafe { mem_region.as_mut_slice()};
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub unsafe fn as_mut_slice(&self) -> &mut [T] {
        // SAFETY: the caller guarantees initialized values and exclusive access for this self-borrow;
        // the backing implementation creates a mutable view only of the requested subregion.
        unsafe { RegisteredMemoryRegion::as_mut_slice(self) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Copy `src` into the local (to the calling PE) data of the memory region.
    ///
    /// Equivalent to `unsafe { mem_region.as_mut_slice().copy_from_slice(src) }`, except that on
    /// backends whose RDMA `get` is not itself ordered against local stores (e.g. the shmem
    /// backend, where a "get" is just a cross-process pointer read with no NIC-enforced
    /// completion ordering) this also issues the fence needed to make the write visible to a
    /// remote PE that reads this region via RDMA. Prefer this over `as_mut_slice().copy_from_slice()`
    /// whenever the buffer may be read remotely.
    ///
    /// # Safety
    /// The selected local elements must already be initialized valid `T` values and the source must have the
    /// same length. Source and destination must not overlap. Ensure exclusive destination access during the call,
    /// including no references or remote operations through aliases. The fence does not replace completion of
    /// outstanding remote operations or later inter-PE synchronization.
    ///
    /// # One-sided Operation
    /// the result is only written on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1000).block();
    /// unsafe { mem_region.local_copy_from_slice(&[0usize; 1000]) };
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn local_copy_from_slice(&self, src: &[T]) {
        // SAFETY: the caller guarantees initialized, exclusively accessible destination disjoint from src;
        // copy_from_slice checks the lengths. The existing backend visibility fences remain unchanged.
        unsafe { self.as_mut_slice() }.copy_from_slice(src);
        if let crate::lamellae::Lamellae::ShmemDistEmu(_) = &*self.lamellae() {
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        }
        if let crate::lamellae::Lamellae::Shmem(_) = &*self.lamellae() {
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        }
    }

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
    ///
    /// The pointer does not retain ownership. Keep a region handle alive while using it, and before reading through
    /// it ensure the referenced elements are initialized and no mutable reference or remote write conflicts.
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn as_ptr(&self) -> MemResult<*const T> {
        // SAFETY: forwarding only obtains the region's existing raw address. Dereferencing it remains the
        // caller's responsibility: keep an owning handle live and honor initialization and aliasing rules.
        unsafe { RegisteredMemoryRegion::as_ptr(self) }
    }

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
    ///
    /// The pointer does not retain ownership. Keep a region handle alive while using it; dereferencing it requires
    /// valid aligned initialized elements and exclusion of conflicting references and local/remote operations.
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn as_mut_ptr(&self) -> MemResult<*mut T> {
        // SAFETY: forwarding only obtains the existing raw address, without a reference. The caller keeps an
        // owning handle live and excludes conflicting local/remote accesses before dereferencing for writes.
        unsafe { RegisteredMemoryRegion::as_mut_ptr(self) }
    }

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
    pub fn sub_region<R: std::ops::RangeBounds<usize>>(&self, range: R) -> Self {
        SubRegion::sub_region(self, range)
    }

    /// Return the length of the memory region
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1000).block();
    /// assert_eq!(mem_region.len(), 1000);
    ///```
    pub fn len(&self) -> usize {
        self.sub_region_size
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Initiates a remote write of a single element to the given `pe` at `index` in this shared memory region.
    ///
    /// Returns an [`RdmaHandle`] representing the in-flight transfer. The transfer is not
    /// guaranteed complete until the handle is driven via `.await`, `spawn()`, or `block()`.
    ///
    /// # Safety
    /// This call is always unsafe because mutual exclusivity is not enforced — other PEs
    /// may read or write overlapping locations concurrently. The fabric provider may not
    /// have copied `data` by the time this call returns.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.put(my_pe, my_pe, my_pe).block();
    /// }
    /// world.wait_all();
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn put(&self, pe: usize, index: usize, data: T) -> RdmaHandle<T> {
        // SAFETY: the unsafe caller supplies a valid target PE/range and excludes conflicting accesses. The existing
        // trait path applies the subregion offset once; source storage and completion follow the input/handle
        // contracts without constructing any new reference here.
        unsafe { RTMemoryRegionRDMA::<T>::put(self, pe, index, data) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Writes a single element to the given `pe` at `index` and **blocks** until the transfer is complete.
    ///
    /// Unlike [`put`][Self::put], this call does not return until the data has been delivered;
    /// no handle is needed for completion detection.
    ///
    /// # Safety
    /// This call is always unsafe because mutual exclusivity is not enforced — other PEs
    /// may read or write overlapping locations concurrently.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.put_blocking(my_pe, my_pe, my_pe);
    /// }
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn put_blocking(&self, pe: usize, index: usize, data: T) {
        // SAFETY: the unsafe caller supplies a valid target PE/range and excludes conflicting accesses. The existing
        // trait path applies the subregion offset once; source storage and completion follow the input/handle
        // contracts without constructing any new reference here.
        unsafe { RTMemoryRegionRDMA::<T>::put_blocking(self, pe, index, data) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Initiates a remote write of a single element to the given `pe` without returning a
    /// handle for it.
    ///
    /// The transfer cannot be tracked individually and is not counted in the runtime's request
    /// counters, but [`wait_all`][Self::wait_all] flushes the communication layer: once it
    /// returns, every earlier unmanaged put from this PE has completed. Until then the
    /// destination must not be read.
    ///
    /// # Safety
    /// This call is always unsafe because mutual exclusivity is not enforced and there is no
    /// runtime-tracked handle for completion detection.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.put_unmanaged(my_pe, my_pe, my_pe);
    /// }
    /// // caller is responsible for ensuring completion
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn put_unmanaged(&self, pe: usize, index: usize, data: T) {
        // SAFETY: the unsafe caller arranges valid source/destination ranges, exclusion of conflicting accesses and
        // completion detection/retention. Forwarding preserves the existing unmanaged provider path; no managed
        // completion or extra ownership guarantee is introduced here.
        unsafe { RTMemoryRegionRDMA::<T>::put_unmanaged(self, pe, index, data) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Initiates a remote write of a contiguous buffer to the given `pe` at `index` in this shared memory region.
    ///
    /// Accepts any type that implements `Into<MemregionRdmaInput<T>>`, including
    /// [`OneSidedMemoryRegion<T>`], [`SharedMemoryRegion<T>`], and slices thereof.
    ///
    /// Returns an [`RdmaHandle`] representing the in-flight transfer. The data buffer must
    /// not be dropped or mutated until the transfer completes.
    ///
    /// # Safety
    /// This call is always unsafe because:
    /// * Mutual exclusivity is not enforced — other PEs may concurrently access the destination.
    /// * Multi-element transfers are not collectively atomic.
    /// * The fabric provider may not have copied the source by the time this call returns.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let src: OneSidedMemoryRegion<usize> = world.alloc_one_sided_mem_region(10);
    /// let dst: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * 10).block();
    /// unsafe {
    ///     for (i, elem) in src.as_mut_slice().iter_mut().enumerate() {
    ///         *elem = my_pe * 10 + i;
    ///     }
    ///     dst.put_buffer(my_pe, my_pe * 10, src).block();
    /// }
    /// world.wait_all();
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn put_buffer<U: Into<MemregionRdmaInput<T>>>(
        &self,
        pe: usize,
        index: usize,
        data: U,
    ) -> RdmaHandle<T> {
        // SAFETY: the unsafe caller supplies a valid target PE/range and excludes conflicting accesses. The existing
        // trait path applies the subregion offset once; source storage and completion follow the input/handle
        // contracts without constructing any new reference here.
        unsafe { RTMemoryRegionRDMA::<T>::put_buffer(self, pe, index, data.into()) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Initiates a remote write of a contiguous buffer to the given `pe` without returning a
    /// handle for it.
    ///
    /// The transfer cannot be tracked individually and is not counted in the runtime's request
    /// counters, but [`wait_all`][Self::wait_all] flushes the communication layer: once it
    /// returns, every earlier unmanaged put from this PE has completed. Until then the source
    /// must stay valid and unmodified (some backends have copied it by the time this call
    /// returns, others have not) and the destination must not be read.
    ///
    /// # Safety
    /// This call is always unsafe because:
    /// * Mutual exclusivity is not enforced — other PEs may concurrently access the destination.
    /// * Multi-element transfers are not collectively atomic.
    /// * There is no runtime-tracked handle; the caller must arrange for completion detection.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let src: OneSidedMemoryRegion<usize> = world.alloc_one_sided_mem_region(10);
    /// let dst: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * 10).block();
    /// unsafe {
    ///     for (i, elem) in src.as_mut_slice().iter_mut().enumerate() {
    ///         *elem = my_pe * 10 + i;
    ///     }
    ///     dst.put_buffer_unmanaged(my_pe, my_pe * 10, src);
    /// }
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn put_buffer_unmanaged<U: Into<MemregionRdmaInput<T>>>(
        &self,
        pe: usize,
        index: usize,
        data: U,
    ) {
        // SAFETY: the unsafe caller arranges valid source/destination ranges, exclusion of conflicting accesses and
        // completion detection/retention. Forwarding preserves the existing unmanaged provider path; no managed
        // completion or extra ownership guarantee is introduced here.
        unsafe { RTMemoryRegionRDMA::<T>::put_buffer_unmanaged(self, pe, index, data.into()) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Broadcasts a single element to **all** PEs at `index` in this shared memory region.
    ///
    /// Returns an [`RdmaHandle`] representing the in-flight transfer.
    ///
    /// # Safety
    /// This call is always unsafe because mutual exclusivity is not enforced — other PEs
    /// may read or write overlapping locations concurrently.
    ///
    /// # One-sided Operation
    /// The calling PE initiates transfers to all PEs; remote PEs are not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1).block();
    /// if my_pe == 0 {
    ///     unsafe { mem_region.put_all(0, 42usize).block(); }
    /// }
    /// world.wait_all();
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn put_all(&self, index: usize, data: T) -> RdmaHandle<T> {
        // SAFETY: the unsafe caller supplies a valid target PE/range and excludes conflicting accesses. The existing
        // trait path applies the subregion offset once; source storage and completion follow the input/handle
        // contracts without constructing any new reference here.
        unsafe { RTMemoryRegionRDMA::<T>::put_all(self, index, data) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Broadcasts a single element to **all** PEs at `index` without returning a handle for the
    /// transfers.
    ///
    /// The transfers cannot be tracked individually, but [`wait_all`][Self::wait_all] flushes
    /// the communication layer: once it returns, every earlier unmanaged put from this PE has
    /// completed.
    ///
    /// # Safety
    /// This call is always unsafe because mutual exclusivity is not enforced and there is no
    /// runtime-tracked handle for completion detection.
    ///
    /// # One-sided Operation
    /// The calling PE initiates transfers to all PEs; remote PEs are not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1).block();
    /// if my_pe == 0 {
    ///     unsafe { mem_region.put_all_unmanaged(0, 42usize); }
    /// }
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn put_all_unmanaged(&self, index: usize, data: T) {
        // SAFETY: the unsafe caller arranges valid source/destination ranges, exclusion of conflicting accesses and
        // completion detection/retention. Forwarding preserves the existing unmanaged provider path; no managed
        // completion or extra ownership guarantee is introduced here.
        unsafe { RTMemoryRegionRDMA::<T>::put_all_unmanaged(self, index, data) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Broadcasts a contiguous buffer to **all** PEs at `index` in this shared memory region.
    ///
    /// Returns an [`RdmaHandle`] representing the in-flight transfers.
    ///
    /// # Safety
    /// This call is always unsafe because:
    /// * Mutual exclusivity is not enforced — other PEs may concurrently access the destination.
    /// * Multi-element transfers are not collectively atomic.
    /// * The fabric provider may not have copied the source by the time this call returns.
    ///
    /// # One-sided Operation
    /// The calling PE initiates transfers to all PEs; remote PEs are not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    ///
    /// let src: OneSidedMemoryRegion<usize> = world.alloc_one_sided_mem_region(10);
    /// let dst: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(10).block();
    /// unsafe {
    ///     for (i, elem) in src.as_mut_slice().iter_mut().enumerate() {
    ///         *elem = i;
    ///     }
    ///     if my_pe == 0 {
    ///         dst.put_all_buffer(0, src).block();
    ///     }
    /// }
    /// world.wait_all();
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn put_all_buffer<U: Into<MemregionRdmaInput<T>>>(
        &self,
        index: usize,
        data: U,
    ) -> RdmaHandle<T> {
        // SAFETY: the unsafe caller supplies a valid target PE/range and excludes conflicting accesses. The existing
        // trait path applies the subregion offset once; source storage and completion follow the input/handle
        // contracts without constructing any new reference here.
        unsafe { RTMemoryRegionRDMA::<T>::put_all_buffer(self, index, data.into()) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Broadcasts a contiguous buffer to **all** PEs at `index` without returning a handle for
    /// the transfers.
    ///
    /// The transfers cannot be tracked individually, but [`wait_all`][Self::wait_all] flushes
    /// the communication layer: once it returns, every earlier unmanaged put from this PE has
    /// completed. Until then the source must stay valid and unmodified.
    ///
    /// # Safety
    /// This call is always unsafe because:
    /// * Mutual exclusivity is not enforced — other PEs may concurrently access the destination.
    /// * Multi-element transfers are not collectively atomic.
    /// * There is no runtime-tracked handle; the caller must arrange for completion detection.
    ///
    /// # One-sided Operation
    /// The calling PE initiates transfers to all PEs; remote PEs are not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    ///
    /// let src: OneSidedMemoryRegion<usize> = world.alloc_one_sided_mem_region(10);
    /// let dst: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(10).block();
    /// unsafe {
    ///     for (i, elem) in src.as_mut_slice().iter_mut().enumerate() {
    ///         *elem = i;
    ///     }
    ///     if my_pe == 0 {
    ///         dst.put_all_buffer_unmanaged(0, src);
    ///     }
    /// }
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn put_all_buffer_unmanaged<U: Into<MemregionRdmaInput<T>>>(
        &self,
        index: usize,
        data: U,
    ) {
        // SAFETY: the unsafe caller arranges valid source/destination ranges, exclusion of conflicting accesses and
        // completion detection/retention. Forwarding preserves the existing unmanaged provider path; no managed
        // completion or extra ownership guarantee is introduced here.
        unsafe {
            RTMemoryRegionRDMA::<T>::put_all_buffer_unmanaged(self, index, data.into());
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Fetches a single element from the given `pe` at `index` in this shared memory region.
    ///
    /// Returns an `RdmaGetHandle` whose `block()` / `.await` resolves to `T`.
    ///
    /// # Safety
    /// This call is always unsafe because mutual exclusivity is not enforced — other PEs
    /// may be writing to the source location concurrently.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.put(my_pe, my_pe, my_pe).block();
    ///     world.barrier();
    ///     let val = mem_region.get(my_pe, my_pe).block();
    ///     assert_eq!(val, my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn get(&self, pe: usize, index: usize) -> RdmaGetHandle<T> {
        // SAFETY: the unsafe caller supplies initialized source elements, a valid PE/range and nonconflicting
        // destination access. The trait path applies the existing subregion offset; receive ownership and
        // completion remain the lower managed handle's responsibility.
        unsafe { RTMemoryRegionRDMA::<T>::get(self, pe, index) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Fetches a contiguous slice of `len` elements from the given `pe` at `index`.
    ///
    /// Returns an `RdmaGetBufferHandle` whose `block()` / `.await` resolves to a `Vec<T>`.
    ///
    /// # Safety
    /// This call is always unsafe because:
    /// * Mutual exclusivity is not enforced — other PEs may concurrently write to the source.
    /// * Multi-element transfers are not collectively atomic.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * 10).block();
    /// unsafe {
    ///     for (i, elem) in mem_region.as_mut_slice().iter_mut().enumerate() {
    ///         *elem = i;
    ///     }
    ///     let data: Vec<usize> = mem_region.get_buffer(my_pe, my_pe * 10, 10).block();
    ///     assert_eq!(data.len(), 10);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn get_buffer(&self, pe: usize, index: usize, len: usize) -> RdmaGetBufferHandle<T> {
        // SAFETY: the unsafe caller supplies initialized source elements, a valid PE/range and nonconflicting
        // destination access. The trait path applies the existing subregion offset; receive ownership and
        // completion remain the lower managed handle's responsibility.
        unsafe { RTMemoryRegionRDMA::<T>::get_buffer(self, pe, index, len) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Fetches data from the given `pe` at `index` into a caller-supplied [`LamellarBuffer`].
    ///
    /// Returns an `RdmaGetIntoBufferHandle` whose `block()` / `.await` resolves to `()`;
    /// the fetched data is available through the [`LamellarBuffer`] after completion.
    ///
    /// Use [`LamellarBuffer::from_vec`] to wrap a `Vec<T>` as the destination, or
    /// [`LamellarBuffer::from_one_sided_memory_region`] to use a pinned RDMA-registered buffer.
    ///
    /// # Safety
    /// This call is always unsafe because:
    /// * Mutual exclusivity is not enforced — other PEs may concurrently write to the source.
    /// * Multi-element transfers are not collectively atomic.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * 10).block();
    /// unsafe {
    ///     for (i, elem) in mem_region.as_mut_slice().iter_mut().enumerate() {
    ///         *elem = i;
    ///     }
    ///     let buf = LamellarBuffer::from_vec(&world, vec![0usize; 10]);
    ///     mem_region.get_into_buffer(my_pe, my_pe * 10, buf).block();
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        // SAFETY: the unsafe caller supplies initialized source elements, a valid PE/range and nonconflicting
        // destination access. The trait path applies the existing subregion offset; receive ownership and
        // completion remain the lower managed handle's responsibility.
        unsafe { RTMemoryRegionRDMA::<T>::get_into_buffer(self, pe, index, data) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Fetches data from the given `pe` into a caller-supplied [`LamellarBuffer`] **without**
    /// tracking the transfer in the runtime's completion bookkeeping.
    ///
    /// The caller is entirely responsible for ensuring the transfer is complete before reading
    /// the buffer.
    ///
    /// # Safety
    /// This call is always unsafe because:
    /// * Mutual exclusivity is not enforced — other PEs may concurrently write to the source.
    /// * Multi-element transfers are not collectively atomic.
    /// * There is no runtime-tracked handle; the caller must arrange for completion detection.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * 10).block();
    /// unsafe {
    ///     for (i, elem) in mem_region.as_mut_slice().iter_mut().enumerate() {
    ///         *elem = i;
    ///     }
    ///     let buf = LamellarBuffer::from_vec(&world, vec![0usize; 10]);
    ///     mem_region.get_into_buffer_unmanaged(my_pe, my_pe * 10, buf);
    /// }
    /// // caller is responsible for ensuring completion before reading the buffer
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) {
        // SAFETY: the unsafe caller arranges valid source/destination ranges, exclusion of conflicting accesses and
        // completion detection/retention. Forwarding preserves the existing unmanaged provider path; no managed
        // completion or extra ownership guarantee is introduced here.
        unsafe {
            RTMemoryRegionRDMA::<T>::get_into_buffer_unmanaged(self, pe, index, data);
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically stores `val` at `index` on the given `pe` using a network-level atomic write.
    ///
    /// Returns an [`AtomicOpHandle`] representing the in-flight operation.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds and that
    /// the surrounding memory access pattern does not violate invariants.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, my_pe).block();
    /// }
    /// world.wait_all();
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_store(&self, pe: usize, index: usize, val: T) -> AtomicOpHandle<T> {
        self.mr.atomic_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Write(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically stores `val` at `index` on the given `pe` **without** tracking the operation
    /// in the runtime's completion bookkeeping.
    ///
    /// The caller is entirely responsible for ensuring the operation is complete before
    /// reading the destination.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds and there
    /// is no runtime-tracked handle for completion detection.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store_unmanaged(my_pe, my_pe, my_pe);
    /// }
    /// world.barrier();
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_store_unmanaged(&self, pe: usize, index: usize, val: T) {
        //we need to do the offsetting here since we are going directly through the inner alloc

        self.mr.atomic_op_unmanaged(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Write(Box::pin(val)),
        );
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically loads the element at `index` on the given `pe`.
    ///
    /// Returns an [`AtomicFetchOpHandle`] whose `block()` / `.await` resolves to the fetched `T`.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, my_pe).block();
    ///     let val = mem_region.atomic_load(my_pe, my_pe).block();
    ///     assert_eq!(val, my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_load(&self, pe: usize, index: usize) -> AtomicFetchOpHandle<T> {
        self.mr
            .atomic_fetch_op(pe, self.sub_region_offset + index, AtomicOp::read())
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically swaps the element at `index` on the given `pe` with `val`, returning the
    /// previous value.
    ///
    /// Returns an [`AtomicFetchOpHandle`] whose `block()` / `.await` resolves to the old `T`.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, my_pe).block();
    ///     let old = mem_region.atomic_swap(my_pe, my_pe, 0usize).block();
    ///     assert_eq!(old, my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_swap(&self, pe: usize, index: usize, val: T) -> AtomicFetchOpHandle<T> {
        // let res = MaybeUninit::uninit().assume_init();
        self.mr.atomic_fetch_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Write(Box::pin(val)),
        )
    }
    #[doc(alias("One-sided", "onesided"))]
    /// Atomically adds `val` into the element at `index` on the given `pe`, returning the
    /// previous value.
    ///
    /// Returns an [`AtomicFetchOpHandle`] whose `block()` / `.await` resolves to the old `T`.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, my_pe).block();
    ///     let old = mem_region.atomic_fetch_add(my_pe, my_pe, my_pe + 1).block();
    ///     assert_eq!(old, my_pe);
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), my_pe + (my_pe + 1));
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_add(
        &self,
        pe: usize,
        index: usize,
        val: T,
    ) -> AtomicFetchOpHandle<T> {
        self.mr.atomic_fetch_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchSum(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically bitwise-ANDs `val` into the element at `index` on the given `pe`, returning the
    /// previous value.
    ///
    /// Returns an [`AtomicFetchOpHandle`] whose `block()` / `.await` resolves to the old `T`.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, my_pe).block();
    ///     let old = mem_region.atomic_fetch_bit_and(my_pe, my_pe, usize::MAX).block();
    ///     assert_eq!(old, my_pe);
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_bit_and(
        &self,
        pe: usize,
        index: usize,
        val: T,
    ) -> AtomicFetchOpHandle<T> {
        self.mr.atomic_fetch_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchBitAnd(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically bitwise-ORs `val` into the element at `index` on the given `pe`, returning the
    /// previous value.
    ///
    /// Returns an [`AtomicFetchOpHandle`] whose `block()` / `.await` resolves to the old `T`.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, my_pe).block();
    ///     let old = mem_region.atomic_fetch_bit_or(my_pe, my_pe, 1 << 8).block();
    ///     assert_eq!(old, my_pe);
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), my_pe | (1 << 8));
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_bit_or(
        &self,
        pe: usize,
        index: usize,
        val: T,
    ) -> AtomicFetchOpHandle<T> {
        self.mr.atomic_fetch_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchBitOr(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically bitwise-XORs `val` into the element at `index` on the given `pe`, returning the
    /// previous value.
    ///
    /// Returns an [`AtomicFetchOpHandle`] whose `block()` / `.await` resolves to the old `T`.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, my_pe).block();
    ///     let old = mem_region.atomic_fetch_bit_xor(my_pe, my_pe, usize::MAX).block();
    ///     assert_eq!(old, my_pe);
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), !my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_bit_xor(
        &self,
        pe: usize,
        index: usize,
        val: T,
    ) -> AtomicFetchOpHandle<T> {
        self.mr.atomic_fetch_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchBitXor(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_store`](Self::atomic_store): atomically stores `val` into the element at `index` on `pe`.
    ///
    /// Completes the operation before returning, without creating a handle.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store_blocking(my_pe, my_pe, my_pe);
    ///     assert_eq!(mem_region.atomic_load_blocking(my_pe, my_pe), my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_store_blocking(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Write(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_load`](Self::atomic_load): atomically loads the element at `index` on `pe`.
    ///
    /// Completes the operation before returning, without creating a handle.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store_blocking(my_pe, my_pe, my_pe);
    ///     assert_eq!(mem_region.atomic_load_blocking(my_pe, my_pe), my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_load_blocking(&self, pe: usize, index: usize) -> T {
        self.mr
            .atomic_fetch_op_blocking(pe, self.sub_region_offset + index, AtomicOp::read())
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_swap`](Self::atomic_swap): atomically swaps `val` into the element at `index` on `pe`, returning the old value.
    ///
    /// Completes the operation before returning, without creating a handle.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store_blocking(my_pe, my_pe, my_pe);
    ///     assert_eq!(mem_region.atomic_swap_blocking(my_pe, my_pe, 0), my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_swap_blocking(&self, pe: usize, index: usize, val: T) -> T {
        self.mr.atomic_fetch_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Write(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_fetch_add`](Self::atomic_fetch_add): fetch-and-add on the element at `index` on `pe`, returning the old value.
    ///
    /// Completes the operation before returning, without creating a handle.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store_blocking(my_pe, my_pe, my_pe);
    ///     assert_eq!(mem_region.atomic_fetch_add_blocking(my_pe, my_pe, 1), my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_add_blocking(&self, pe: usize, index: usize, val: T) -> T {
        self.mr.atomic_fetch_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchSum(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_fetch_bit_and`](Self::atomic_fetch_bit_and): fetch-and-and on the element at `index` on `pe`, returning the old value.
    ///
    /// Completes the operation before returning, without creating a handle.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store_blocking(my_pe, my_pe, my_pe);
    ///     assert_eq!(mem_region.atomic_fetch_bit_and_blocking(my_pe, my_pe, usize::MAX), my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_bit_and_blocking(&self, pe: usize, index: usize, val: T) -> T {
        self.mr.atomic_fetch_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchBitAnd(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_fetch_bit_or`](Self::atomic_fetch_bit_or): fetch-and-or on the element at `index` on `pe`, returning the old value.
    ///
    /// Completes the operation before returning, without creating a handle.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store_blocking(my_pe, my_pe, my_pe);
    ///     assert_eq!(mem_region.atomic_fetch_bit_or_blocking(my_pe, my_pe, 0), my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_bit_or_blocking(&self, pe: usize, index: usize, val: T) -> T {
        self.mr.atomic_fetch_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchBitOr(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_fetch_bit_xor`](Self::atomic_fetch_bit_xor): fetch-and-xor on the element at `index` on `pe`, returning the old value.
    ///
    /// Completes the operation before returning, without creating a handle.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store_blocking(my_pe, my_pe, my_pe);
    ///     assert_eq!(mem_region.atomic_fetch_bit_xor_blocking(my_pe, my_pe, 0), my_pe);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_bit_xor_blocking(&self, pe: usize, index: usize, val: T) -> T {
        self.mr.atomic_fetch_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchBitXor(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically adds `val` to the element at `index` on the given `pe`.
    ///
    /// Returns an [`AtomicOpHandle`] that must be `block()`ed, awaited or `spawn()`ed.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_add(my_pe, my_pe, 3).block();
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), 9);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_add(&self, pe: usize, index: usize, val: T) -> AtomicOpHandle<T> {
        self.mr.atomic_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Sum(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_add`](Self::atomic_add): completes before returning.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_add_blocking(my_pe, my_pe, 3);
    ///     assert_eq!(mem_region.atomic_load_blocking(my_pe, my_pe), 9);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_add_blocking(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Sum(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Unmanaged form of [`atomic_add`](Self::atomic_add): the operation is issued without a handle
    /// and is not tracked; synchronize with a barrier or `wait_all` before relying on the result.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_add_unmanaged(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_unmanaged(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Sum(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically subtracts `val` from the element at `index` on the given `pe`.
    ///
    /// Returns an [`AtomicOpHandle`] that must be `block()`ed, awaited or `spawn()`ed.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_sub(my_pe, my_pe, 3).block();
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), 3);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_sub(&self, pe: usize, index: usize, val: T) -> AtomicOpHandle<T> {
        self.mr.atomic_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Sub(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_sub`](Self::atomic_sub): completes before returning.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_sub_blocking(my_pe, my_pe, 3);
    ///     assert_eq!(mem_region.atomic_load_blocking(my_pe, my_pe), 3);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_sub_blocking(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Sub(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Unmanaged form of [`atomic_sub`](Self::atomic_sub): the operation is issued without a handle
    /// and is not tracked; synchronize with a barrier or `wait_all` before relying on the result.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_sub_unmanaged(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_unmanaged(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Sub(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically subtracts `val` from the element at `index` on the given `pe`, returning the previous value.
    ///
    /// Returns an [`AtomicFetchOpHandle`] whose `block()` / `.await` resolves to the old `T`.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     assert_eq!(mem_region.atomic_fetch_sub(my_pe, my_pe, 3).block(), 6);
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), 3);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_sub(
        &self,
        pe: usize,
        index: usize,
        val: T,
    ) -> AtomicFetchOpHandle<T> {
        self.mr.atomic_fetch_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchSub(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_fetch_sub`](Self::atomic_fetch_sub).
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     assert_eq!(mem_region.atomic_fetch_sub_blocking(my_pe, my_pe, 3), 6);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_sub_blocking(&self, pe: usize, index: usize, val: T) -> T {
        self.mr.atomic_fetch_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchSub(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically multiplies by `val` the element at `index` on the given `pe`.
    ///
    /// Returns an [`AtomicOpHandle`] that must be `block()`ed, awaited or `spawn()`ed.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_mul(my_pe, my_pe, 3).block();
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), 18);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_mul(&self, pe: usize, index: usize, val: T) -> AtomicOpHandle<T> {
        self.mr.atomic_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Prod(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_mul`](Self::atomic_mul): completes before returning.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_mul_blocking(my_pe, my_pe, 3);
    ///     assert_eq!(mem_region.atomic_load_blocking(my_pe, my_pe), 18);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_mul_blocking(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Prod(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Unmanaged form of [`atomic_mul`](Self::atomic_mul): the operation is issued without a handle
    /// and is not tracked; synchronize with a barrier or `wait_all` before relying on the result.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_mul_unmanaged(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_unmanaged(
            pe,
            self.sub_region_offset + index,
            AtomicOp::Prod(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically multiplies by `val` the element at `index` on the given `pe`, returning the previous value.
    ///
    /// Returns an [`AtomicFetchOpHandle`] whose `block()` / `.await` resolves to the old `T`.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     assert_eq!(mem_region.atomic_fetch_mul(my_pe, my_pe, 3).block(), 6);
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), 18);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_mul(
        &self,
        pe: usize,
        index: usize,
        val: T,
    ) -> AtomicFetchOpHandle<T> {
        self.mr.atomic_fetch_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchProd(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_fetch_mul`](Self::atomic_fetch_mul).
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     assert_eq!(mem_region.atomic_fetch_mul_blocking(my_pe, my_pe, 3), 6);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_fetch_mul_blocking(&self, pe: usize, index: usize, val: T) -> T {
        self.mr.atomic_fetch_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::FetchProd(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically bitwise-ANDs `val` into the element at `index` on the given `pe`.
    ///
    /// Returns an [`AtomicOpHandle`] that must be `block()`ed, awaited or `spawn()`ed.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_bit_and(my_pe, my_pe, 3).block();
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), 2);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_bit_and(&self, pe: usize, index: usize, val: T) -> AtomicOpHandle<T> {
        self.mr.atomic_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::BitAnd(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_bit_and`](Self::atomic_bit_and): completes before returning.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_bit_and_blocking(my_pe, my_pe, 3);
    ///     assert_eq!(mem_region.atomic_load_blocking(my_pe, my_pe), 2);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_bit_and_blocking(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::BitAnd(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Unmanaged form of [`atomic_bit_and`](Self::atomic_bit_and): the operation is issued without a handle
    /// and is not tracked; synchronize with a barrier or `wait_all` before relying on the result.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_bit_and_unmanaged(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_unmanaged(
            pe,
            self.sub_region_offset + index,
            AtomicOp::BitAnd(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically bitwise-ORs `val` into the element at `index` on the given `pe`.
    ///
    /// Returns an [`AtomicOpHandle`] that must be `block()`ed, awaited or `spawn()`ed.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_bit_or(my_pe, my_pe, 3).block();
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), 7);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_bit_or(&self, pe: usize, index: usize, val: T) -> AtomicOpHandle<T> {
        self.mr.atomic_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::BitOr(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_bit_or`](Self::atomic_bit_or): completes before returning.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_bit_or_blocking(my_pe, my_pe, 3);
    ///     assert_eq!(mem_region.atomic_load_blocking(my_pe, my_pe), 7);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_bit_or_blocking(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::BitOr(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Unmanaged form of [`atomic_bit_or`](Self::atomic_bit_or): the operation is issued without a handle
    /// and is not tracked; synchronize with a barrier or `wait_all` before relying on the result.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_bit_or_unmanaged(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_unmanaged(
            pe,
            self.sub_region_offset + index,
            AtomicOp::BitOr(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Atomically bitwise-XORs `val` into the element at `index` on the given `pe`.
    ///
    /// Returns an [`AtomicOpHandle`] that must be `block()`ed, awaited or `spawn()`ed.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_bit_xor(my_pe, my_pe, 3).block();
    ///     assert_eq!(mem_region.atomic_load(my_pe, my_pe).block(), 5);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_bit_xor(&self, pe: usize, index: usize, val: T) -> AtomicOpHandle<T> {
        self.mr.atomic_op(
            pe,
            self.sub_region_offset + index,
            AtomicOp::BitXor(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_bit_xor`](Self::atomic_bit_xor): completes before returning.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 6).block();
    ///     mem_region.atomic_bit_xor_blocking(my_pe, my_pe, 3);
    ///     assert_eq!(mem_region.atomic_load_blocking(my_pe, my_pe), 5);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_bit_xor_blocking(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_blocking(
            pe,
            self.sub_region_offset + index,
            AtomicOp::BitXor(Box::pin(val)),
        )
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Unmanaged form of [`atomic_bit_xor`](Self::atomic_bit_xor): the operation is issued without a handle
    /// and is not tracked; synchronize with a barrier or `wait_all` before relying on the result.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_bit_xor_unmanaged(&self, pe: usize, index: usize, val: T) {
        self.mr.atomic_op_unmanaged(
            pe,
            self.sub_region_offset + index,
            AtomicOp::BitXor(Box::pin(val)),
        )
    }

    /// Performs a collective all-reduce minimum over `len` elements starting at `index`.
    /// Returns a `CollectiveAllReduceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.min_all(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn min_all(&self, index: usize, len: usize) -> CollectiveAllReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all(
            self.sub_region_offset + index,
            len,
            ReduceOp::Min,
        )
    }
    /// Performs a collective all-reduce maximum over `len` elements starting at `index`.
    /// Returns a `CollectiveAllReduceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.max_all(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn max_all(&self, index: usize, len: usize) -> CollectiveAllReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all(
            self.sub_region_offset + index,
            len,
            ReduceOp::Max,
        )
    }
    /// Performs a collective all-reduce sum over `len` elements starting at `index`.
    /// Returns a `CollectiveAllReduceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.sum_all(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn sum_all(&self, index: usize, len: usize) -> CollectiveAllReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all(
            self.sub_region_offset + index,
            len,
            ReduceOp::Sum,
        )
    }
    /// Performs a collective all-reduce product over `len` elements starting at `index`.
    /// Returns a `CollectiveAllReduceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.prod_all(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn prod_all(&self, index: usize, len: usize) -> CollectiveAllReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all(
            self.sub_region_offset + index,
            len,
            ReduceOp::Prod,
        )
    }
    /// Performs a collective all-reduce bitwise OR over `len` elements starting at `index`.
    /// Returns a `CollectiveAllReduceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = 1 << my_pe;
    ///     mem_region.bit_or_all(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn bit_or_all(&self, index: usize, len: usize) -> CollectiveAllReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all(
            self.sub_region_offset + index,
            len,
            ReduceOp::BitOr,
        )
    }
    /// Performs a collective all-reduce bitwise XOR over `len` elements starting at `index`.
    /// Returns a `CollectiveAllReduceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = 1 << my_pe;
    ///     mem_region.bit_xor_all(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn bit_xor_all(&self, index: usize, len: usize) -> CollectiveAllReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all(
            self.sub_region_offset + index,
            len,
            ReduceOp::BitXor,
        )
    }
    /// Performs a collective all-reduce bitwise AND over `len` elements starting at `index`.
    /// Returns a `CollectiveAllReduceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = usize::MAX;
    ///     mem_region.bit_and_all(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn bit_and_all(&self, index: usize, len: usize) -> CollectiveAllReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all(
            self.sub_region_offset + index,
            len,
            ReduceOp::BitAnd,
        )
    }
    /// Performs a collective all-reduce minimum, storing results into `buffer`.
    /// Returns a `CollectiveAllReduceIntoBufferOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.min_all_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn min_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_into_buffer(
            self.sub_region_offset + index,
            len,
            ReduceOp::Min,
            buffer,
        )
    }
    /// Performs a collective all-reduce maximum, storing results into `buffer`.
    /// Returns a `CollectiveAllReduceIntoBufferOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.max_all_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn max_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_into_buffer(
            self.sub_region_offset + index,
            len,
            ReduceOp::Max,
            buffer,
        )
    }
    /// Performs a collective all-reduce sum, storing results into `buffer`.
    /// Returns a `CollectiveAllReduceIntoBufferOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.sum_all_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn sum_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_into_buffer(
            self.sub_region_offset + index,
            len,
            ReduceOp::Sum,
            buffer,
        )
    }
    /// Performs a collective all-reduce product, storing results into `buffer`.
    /// Returns a `CollectiveAllReduceIntoBufferOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.prod_all_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn prod_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_into_buffer(
            self.sub_region_offset + index,
            len,
            ReduceOp::Prod,
            buffer,
        )
    }
    /// Performs a collective all-reduce bitwise OR, storing results into `buffer`.
    /// Returns a `CollectiveAllReduceIntoBufferOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = 1 << my_pe;
    ///     mem_region.bit_or_all_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn bit_or_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_into_buffer(
            self.sub_region_offset + index,
            len,
            ReduceOp::BitOr,
            buffer,
        )
    }
    /// Performs a collective all-reduce bitwise XOR, storing results into `buffer`.
    /// Returns a `CollectiveAllReduceIntoBufferOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = 1 << my_pe;
    ///     mem_region.bit_xor_all_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn bit_xor_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_into_buffer(
            self.sub_region_offset + index,
            len,
            ReduceOp::BitXor,
            buffer,
        )
    }
    /// Performs a collective all-reduce bitwise AND, storing results into `buffer`.
    /// Returns a `CollectiveAllReduceIntoBufferOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = usize::MAX;
    ///     mem_region.bit_and_all_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn bit_and_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_into_buffer(
            self.sub_region_offset + index,
            len,
            ReduceOp::BitAnd,
            buffer,
        )
    }
    /// Performs an in-place collective all-reduce minimum using `src_and_dst` as both source and destination.
    /// Returns a `CollectiveAllReduceInPlaceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![my_pe + 1; num_pes]);
    /// unsafe {
    ///     mem_region.min_all_in_place(buf).block();
    /// }
    ///```
    pub unsafe fn min_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_in_place(src_and_dst, ReduceOp::Min)
    }
    /// Performs an in-place collective all-reduce maximum using `src_and_dst` as both source and destination.
    /// Returns a `CollectiveAllReduceInPlaceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![my_pe + 1; num_pes]);
    /// unsafe {
    ///     mem_region.max_all_in_place(buf).block();
    /// }
    ///```
    pub unsafe fn max_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_in_place(src_and_dst, ReduceOp::Max)
    }
    /// Performs an in-place collective all-reduce sum using `src_and_dst` as both source and destination.
    /// Returns a `CollectiveAllReduceInPlaceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![my_pe + 1; num_pes]);
    /// unsafe {
    ///     mem_region.sum_all_in_place(buf).block();
    /// }
    ///```
    pub unsafe fn sum_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_in_place(src_and_dst, ReduceOp::Sum)
    }
    /// Performs an in-place collective all-reduce product using `src_and_dst` as both source and destination.
    /// Returns a `CollectiveAllReduceInPlaceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![my_pe + 1; num_pes]);
    /// unsafe {
    ///     mem_region.prod_all_in_place(buf).block();
    /// }
    ///```
    pub unsafe fn prod_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_in_place(src_and_dst, ReduceOp::Prod)
    }
    /// Performs an in-place collective all-reduce bitwise OR using `src_and_dst` as both source and destination.
    /// Returns a `CollectiveAllReduceInPlaceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![1usize << my_pe; num_pes]);
    /// unsafe {
    ///     mem_region.bit_or_all_in_place(buf).block();
    /// }
    ///```
    pub unsafe fn bit_or_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_in_place(src_and_dst, ReduceOp::BitOr)
    }
    /// Performs an in-place collective all-reduce bitwise XOR using `src_and_dst` as both source and destination.
    /// Returns a `CollectiveAllReduceInPlaceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![1usize << my_pe; num_pes]);
    /// unsafe {
    ///     mem_region.bit_xor_all_in_place(buf).block();
    /// }
    ///```
    pub unsafe fn bit_xor_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_in_place(src_and_dst, ReduceOp::BitXor)
    }
    /// Performs an in-place collective all-reduce bitwise AND using `src_and_dst` as both source and destination.
    /// Returns a `CollectiveAllReduceInPlaceOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![usize::MAX; num_pes]);
    /// unsafe {
    ///     mem_region.bit_and_all_in_place(buf).block();
    /// }
    ///```
    pub unsafe fn bit_and_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_all_in_place(src_and_dst, ReduceOp::BitAnd)
    }
    /// Performs a collective reduce minimum to `root_pe`.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.min_at_pe(0, num_pes, 0).block();
    /// }
    ///```
    pub unsafe fn min_at_pe(
        &self,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce(ReduceOp::Min, index, len, root_pe)
    }
    /// Performs a collective reduce maximum to `root_pe`.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.max_at_pe(0, num_pes, 0).block();
    /// }
    ///```
    pub unsafe fn max_at_pe(
        &self,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce(ReduceOp::Max, index, len, root_pe)
    }
    /// Performs a collective reduce sum to `root_pe`.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.sum_at_pe(0, num_pes, 0).block();
    /// }
    ///```
    pub unsafe fn sum_at_pe(
        &self,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce(ReduceOp::Sum, index, len, root_pe)
    }
    /// Performs a collective reduce product to `root_pe`.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     mem_region.prod_at_pe(0, num_pes, 0).block();
    /// }
    ///```
    pub unsafe fn prod_at_pe(
        &self,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce(ReduceOp::Prod, index, len, root_pe)
    }
    /// Performs a collective reduce bitwise OR to `root_pe`.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = 1 << my_pe;
    ///     mem_region.bit_or_at_pe(0, num_pes, 0).block();
    /// }
    ///```
    pub unsafe fn bit_or_at_pe(
        &self,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce(ReduceOp::BitOr, index, len, root_pe)
    }
    /// Performs a collective reduce bitwise XOR to `root_pe`.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = 1 << my_pe;
    ///     mem_region.bit_xor_at_pe(0, num_pes, 0).block();
    /// }
    ///```
    pub unsafe fn bit_xor_at_pe(
        &self,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce(ReduceOp::BitXor, index, len, root_pe)
    }
    /// Performs a collective reduce bitwise AND to `root_pe`.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = usize::MAX;
    ///     mem_region.bit_and_at_pe(0, num_pes, 0).block();
    /// }
    ///```
    pub unsafe fn bit_and_at_pe(
        &self,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce(ReduceOp::BitAnd, index, len, root_pe)
    }
    /// Performs a collective reduce minimum to `root_pe`, storing results into `target`.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     let target = if my_pe == 0 {
    ///         lamellar::RootOrLamellarBuffer::Root(LamellarBuffer::from_vec(&world, vec![0usize; num_pes]))
    ///     } else {
    ///         lamellar::RootOrLamellarBuffer::NotRoot(0)
    ///     };
    ///     mem_region.min_at_pe_into_buffer(0, num_pes, target).block();
    /// }
    ///```
    pub unsafe fn min_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_into_buffer(ReduceOp::Min, index, len, target)
    }
    /// Performs a collective reduce maximum to `root_pe`, storing results into `target`.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     let target = if my_pe == 0 {
    ///         lamellar::RootOrLamellarBuffer::Root(LamellarBuffer::from_vec(&world, vec![0usize; num_pes]))
    ///     } else {
    ///         lamellar::RootOrLamellarBuffer::NotRoot(0)
    ///     };
    ///     mem_region.max_at_pe_into_buffer(0, num_pes, target).block();
    /// }
    ///```
    pub unsafe fn max_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_into_buffer(ReduceOp::Max, index, len, target)
    }
    /// Performs a collective reduce sum to `root_pe`, storing results into `target`.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     let target = if my_pe == 0 {
    ///         lamellar::RootOrLamellarBuffer::Root(LamellarBuffer::from_vec(&world, vec![0usize; num_pes]))
    ///     } else {
    ///         lamellar::RootOrLamellarBuffer::NotRoot(0)
    ///     };
    ///     mem_region.sum_at_pe_into_buffer(0, num_pes, target).block();
    /// }
    ///```
    pub unsafe fn sum_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_into_buffer(ReduceOp::Sum, index, len, target)
    }
    /// Performs a collective reduce product to `root_pe`, storing results into `target`.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe + 1;
    ///     let target = if my_pe == 0 {
    ///         lamellar::RootOrLamellarBuffer::Root(LamellarBuffer::from_vec(&world, vec![0usize; num_pes]))
    ///     } else {
    ///         lamellar::RootOrLamellarBuffer::NotRoot(0)
    ///     };
    ///     mem_region.prod_at_pe_into_buffer(0, num_pes, target).block();
    /// }
    ///```
    pub unsafe fn prod_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_into_buffer(ReduceOp::Prod, index, len, target)
    }
    /// Performs a collective reduce bitwise OR to `root_pe`, storing results into `target`.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = 1 << my_pe;
    ///     let target = if my_pe == 0 {
    ///         lamellar::RootOrLamellarBuffer::Root(LamellarBuffer::from_vec(&world, vec![0usize; num_pes]))
    ///     } else {
    ///         lamellar::RootOrLamellarBuffer::NotRoot(0)
    ///     };
    ///     mem_region.bit_or_at_pe_into_buffer(0, num_pes, target).block();
    /// }
    ///```
    pub unsafe fn bit_or_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_into_buffer(ReduceOp::BitOr, index, len, target)
    }
    /// Performs a collective reduce bitwise XOR to `root_pe`, storing results into `target`.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = 1 << my_pe;
    ///     let target = if my_pe == 0 {
    ///         lamellar::RootOrLamellarBuffer::Root(LamellarBuffer::from_vec(&world, vec![0usize; num_pes]))
    ///     } else {
    ///         lamellar::RootOrLamellarBuffer::NotRoot(0)
    ///     };
    ///     mem_region.bit_xor_at_pe_into_buffer(0, num_pes, target).block();
    /// }
    ///```
    pub unsafe fn bit_xor_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_into_buffer(ReduceOp::BitXor, index, len, target)
    }
    /// Performs a collective reduce bitwise AND to `root_pe`, storing results into `target`.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = usize::MAX;
    ///     let target = if my_pe == 0 {
    ///         lamellar::RootOrLamellarBuffer::Root(LamellarBuffer::from_vec(&world, vec![0usize; num_pes]))
    ///     } else {
    ///         lamellar::RootOrLamellarBuffer::NotRoot(0)
    ///     };
    ///     mem_region.bit_and_at_pe_into_buffer(0, num_pes, target).block();
    /// }
    ///```
    pub unsafe fn bit_and_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_into_buffer(ReduceOp::BitAnd, index, len, target)
    }
    // pub unsafe fn min_at_pe_in_place(&self, root_pe: usize) -> CollectiveReduceInPlaceOpHandle<T> {
    //     // let slice = self.as_slice();
    //     self.mr
    //         .as_base::<T>()
    //         .reduce_in_place(ReduceOp::Min, root_pe)
    // }
    // pub unsafe fn max_at_pe_in_place(&self, root_pe: usize) -> CollectiveReduceInPlaceOpHandle<T> {
    //     // let slice = self.as_slice();
    //     self.mr
    //     .as_base::<T>()
    //     .reduce_in_place(ReduceOp::Max, root_pe)
    // }
    // pub unsafe fn sum_at_pe_in_place(&self, root_pe: usize) -> CollectiveReduceInPlaceOpHandle<T> {
    //     // let slice = self.as_slice();
    //     self.mr
    //         .as_base::<T>()
    //         .reduce_in_place(ReduceOp::Sum, root_pe)
    // }
    // pub unsafe fn prod_at_pe_in_place(&self, root_pe: usize) -> CollectiveReduceInPlaceOpHandle<T> {
    //     // let slice = self.as_slice();
    //     self.mr
    //         .as_base::<T>()
    //         .reduce_in_place(ReduceOp::Prod, root_pe)
    // }
    // pub unsafe fn bit_or_at_pe_in_place(&self, root_pe: usize) -> CollectiveReduceInPlaceOpHandle<T> {
    //     // let slice = self.as_slice();
    //     self.mr
    //         .as_base::<T>()
    //         .reduce_in_place(ReduceOp::BitOr, root_pe)
    // }
    // pub unsafe fn bit_xor_at_pe_in_place(&self, root_pe: usize) -> CollectiveReduceInPlaceOpHandle<T> {
    //     // let slice = self.as_slice();
    //     self.mr
    //         .as_base::<T>()
    //         .reduce_in_place(ReduceOp::BitXor, root_pe)
    // }
    // pub unsafe fn bit_and_at_pe_in_place(&self, root_pe: usize) -> CollectiveReduceInPlaceOpHandle<T> {
    //     // let slice = self.as_slice();
    //     self.mr
    //         .as_base::<T>()
    //         .reduce_in_place(ReduceOp::BitAnd, root_pe)
    // }
    /// Performs a collective all-gather.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe;
    ///     let gathered: Vec<usize> = mem_region.gather_all(0, 1).block();
    ///     assert_eq!(gathered.len(), num_pes);
    /// }
    ///```
    pub unsafe fn gather_all(&self, index: usize, len: usize) -> CollectiveAllGatherOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.gather_all(self.sub_region_offset + index, len)
    }
    /// Performs a collective all-gather, storing results into `buffer`.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe;
    ///     mem_region.gather_all_into_buffer(0, 1, buf).block();
    /// }
    ///```
    pub unsafe fn gather_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.gather_all_into_buffer(
            self.sub_region_offset + index,
            len,
            buffer,
        )
    }
    /// Performs a collective gather to a single PE.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe;
    ///     if my_pe == 0 {
    ///         let gathered: Vec<usize> = mem_region.gather_at_pe(0, 1, 0).block().expect("PE is root");
    ///         assert_eq!(gathered.len(), num_pes);
    ///     } else {
    ///         mem_region.gather_at_pe(0, 1, 0).block();
    ///     }
    /// }
    ///```
    pub unsafe fn gather_at_pe(
        &self,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveGatherOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.gather(self.sub_region_offset + index, len, root_pe)
    }
    /// Performs a collective gather to a single PE, storing results into `target`.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe;
    ///     let root_or_buffer = if my_pe == 0 {
    ///         lamellar::RootOrLamellarBuffer::Root(LamellarBuffer::from_vec(&world, vec![0usize; num_pes]))
    ///     } else {
    ///         lamellar::RootOrLamellarBuffer::NotRoot(0)
    ///     };
    ///     mem_region.gather_at_pe_into_buffer(0, 1, root_or_buffer).block();
    /// }
    ///```
    pub unsafe fn gather_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.gather_into_buffer(
            self.sub_region_offset + index,
            len,
            root_or_buffer,
        )
    }
    /// Broadcasts `len` elements starting at `index` from the root PE to all PEs.
    /// Returns a `CollectiveAllToAllOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// `index + len` must not exceed the local segment length. Concurrent mutation is undefined behavior.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe;
    ///     mem_region.broadcast_all(0, 1).block();
    /// }
    ///```
    pub unsafe fn broadcast_all(&self, index: usize, len: usize) -> CollectiveAllToAllOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.alltoall(self.sub_region_offset + index, len)
    }
    /// Broadcasts `len` elements starting at `index` from the root PE to all PEs, storing results into `buffer`.
    /// Returns a `CollectiveAllToAllIntoBufferOpHandle` that must be `block()`ed or `spawn()`ed.
    ///
    /// # Safety
    /// `index + len` must not exceed the local segment length. Concurrent mutation is undefined behavior.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     mem_region.as_mut_slice()[my_pe] = my_pe;
    ///     mem_region.broadcast_all_into_buffer(0, 1, buf).block();
    /// }
    ///```
    pub unsafe fn broadcast_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.alltoall_into_buffer(
            self.sub_region_offset + index,
            len,
            buffer,
        )
    }
    /// Performs a collective broadcast from a root PE.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1).block();
    /// unsafe {
    ///     let input = if my_pe == 0 {
    ///         lamellar::BroadcastInput::root(0)
    ///     } else {
    ///         lamellar::BroadcastInput::not_root(0)
    ///     };
    ///     mem_region.broadcast_from_pe(input, 1).block();
    /// }
    ///```
    pub unsafe fn broadcast_from_pe(
        &self,
        src_or_root_pe: BroadcastInput,
        len: usize,
    ) -> CollectiveBroadcastOpHandle<T> {
        // let slice = self.as_slice();
        let src_or_root_pe = match src_or_root_pe {
            BroadcastInput::Root(index) => BroadcastInput::Root(self.sub_region_offset + index),
            BroadcastInput::NotRoot(root_pe) => BroadcastInput::NotRoot(root_pe),
        };
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.broadcast(src_or_root_pe, len)
    }
    /// Performs a collective broadcast from a root PE, storing results into `buffer`.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(1).block();
    /// unsafe {
    ///     let root_or_buffer = if my_pe == 0 {
    ///         lamellar::RootSrcOrLamellarBuffer::Root(0)
    ///     } else {
    ///         lamellar::RootSrcOrLamellarBuffer::NotRoot(LamellarBuffer::from_vec(&world, vec![0usize; 1]), 0)
    ///     };
    ///     mem_region.broadcast_from_pe_into_buffer(root_or_buffer, 1).block();
    /// }
    ///```
    pub unsafe fn broadcast_from_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        root_or_buffer: RootSrcOrLamellarBuffer<T, B>,
        len: usize,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        let root_or_buffer = match root_or_buffer {
            RootSrcOrLamellarBuffer::Root(index) => {
                RootSrcOrLamellarBuffer::Root(self.sub_region_offset + index)
            }
            RootSrcOrLamellarBuffer::NotRoot(buffer, root_pe) => {
                RootSrcOrLamellarBuffer::NotRoot(buffer, root_pe)
            }
        };
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.broadcast_into_buffer(root_or_buffer, len)
    }
    /// Performs a collective scatter from a root PE.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     if my_pe == 0 {
    ///         let slice = mem_region.as_mut_slice();
    ///         for i in 0..num_pes { slice[i] = i; }
    ///     }
    ///     let input = if my_pe == 0 {
    ///         lamellar::ScatterInput::root(0)
    ///     } else {
    ///         lamellar::ScatterInput::not_root(0)
    ///     };
    ///     mem_region.scatter_from_pe(input, 1).block();
    /// }
    ///```
    pub unsafe fn scatter_from_pe(
        &self,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.scatter(src_or_root_pe, len)
    }
    /// Performs a collective scatter from a root PE, storing results into `buffer`.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// unsafe {
    ///     if my_pe == 0 {
    ///         let slice = mem_region.as_mut_slice();
    ///         for i in 0..num_pes { slice[i] = i; }
    ///     }
    ///     let input = if my_pe == 0 {
    ///         lamellar::ScatterInput::root(0)
    ///     } else {
    ///         lamellar::ScatterInput::not_root(0)
    ///     };
    ///     mem_region.scatter_from_pe_into_buffer(buf, input, 1).block();
    /// }
    ///```
    pub unsafe fn scatter_from_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        buffer: LamellarBuffer<T, B>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.scatter_into_buffer(buffer, src_or_root_pe, len)
    }
    /// Performs a collective reduce-scatter minimum.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = my_pe + i + 1; }
    ///     mem_region.min_scatter(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn min_scatter(
        &self,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter(ReduceOp::Min, index, len)
    }
    /// Performs a collective reduce-scatter maximum.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = my_pe + i + 1; }
    ///     mem_region.max_scatter(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn max_scatter(
        &self,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter(ReduceOp::Max, index, len)
    }
    /// Performs a collective reduce-scatter sum.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = my_pe + i + 1; }
    ///     mem_region.sum_scatter(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn sum_scatter(
        &self,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter(ReduceOp::Sum, index, len)
    }
    /// Performs a collective reduce-scatter product.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = my_pe + i + 1; }
    ///     mem_region.prod_scatter(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn prod_scatter(
        &self,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter(ReduceOp::Prod, index, len)
    }
    /// Performs a collective reduce-scatter bitwise OR.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = 1 << (my_pe + i); }
    ///     mem_region.bit_or_scatter(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn bit_or_scatter(
        &self,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter(ReduceOp::BitOr, index, len)
    }
    /// Performs a collective reduce-scatter bitwise XOR.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = 1 << (my_pe + i); }
    ///     mem_region.bit_xor_scatter(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn bit_xor_scatter(
        &self,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter(ReduceOp::BitXor, index, len)
    }
    /// Performs a collective reduce-scatter bitwise AND.
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = usize::MAX; }
    ///     mem_region.bit_and_scatter(0, num_pes).block();
    /// }
    ///```
    pub unsafe fn bit_and_scatter(
        &self,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter(ReduceOp::BitAnd, index, len)
    }
    /// Performs a collective reduce-scatter minimum, storing results into `buffer`.
    ///
    /// `len` elements starting at `index` are reduced and each PE in the team receives `len / num_pes` of the result: the first
    /// `len / num_pes` elements of `buffer`, which must hold at least that many (it is the share of this PE, not the whole
    /// reduction, that its length has to cover).
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = my_pe + i + 1; }
    ///     mem_region.min_scatter_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn min_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter_into_buffer(
            ReduceOp::Min,
            index,
            len,
            buffer,
        )
    }
    /// Performs a collective reduce-scatter maximum, storing results into `buffer`.
    ///
    /// `len` elements starting at `index` are reduced and each PE in the team receives `len / num_pes` of the result: the first
    /// `len / num_pes` elements of `buffer`, which must hold at least that many (it is the share of this PE, not the whole
    /// reduction, that its length has to cover).
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = my_pe + i + 1; }
    ///     mem_region.max_scatter_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn max_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter_into_buffer(
            ReduceOp::Max,
            index,
            len,
            buffer,
        )
    }
    /// Performs a collective reduce-scatter sum, storing results into `buffer`.
    ///
    /// `len` elements starting at `index` are reduced and each PE in the team receives `len / num_pes` of the result: the first
    /// `len / num_pes` elements of `buffer`, which must hold at least that many (it is the share of this PE, not the whole
    /// reduction, that its length has to cover).
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = my_pe + i + 1; }
    ///     mem_region.sum_scatter_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn sum_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter_into_buffer(
            ReduceOp::Sum,
            index,
            len,
            buffer,
        )
    }
    /// Performs a collective reduce-scatter product, storing results into `buffer`.
    ///
    /// `len` elements starting at `index` are reduced and each PE in the team receives `len / num_pes` of the result: the first
    /// `len / num_pes` elements of `buffer`, which must hold at least that many (it is the share of this PE, not the whole
    /// reduction, that its length has to cover).
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = my_pe + i + 1; }
    ///     mem_region.prod_scatter_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn prod_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter_into_buffer(
            ReduceOp::Prod,
            index,
            len,
            buffer,
        )
    }
    /// Performs a collective reduce-scatter bitwise OR, storing results into `buffer`.
    ///
    /// `len` elements starting at `index` are reduced and each PE in the team receives `len / num_pes` of the result: the first
    /// `len / num_pes` elements of `buffer`, which must hold at least that many (it is the share of this PE, not the whole
    /// reduction, that its length has to cover).
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = 1 << (my_pe + i); }
    ///     mem_region.bit_or_scatter_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn bit_or_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter_into_buffer(
            ReduceOp::BitOr,
            index,
            len,
            buffer,
        )
    }
    /// Performs a collective reduce-scatter bitwise XOR, storing results into `buffer`.
    ///
    /// `len` elements starting at `index` are reduced and each PE in the team receives `len / num_pes` of the result: the first
    /// `len / num_pes` elements of `buffer`, which must hold at least that many (it is the share of this PE, not the whole
    /// reduction, that its length has to cover).
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = 1 << (my_pe + i); }
    ///     mem_region.bit_xor_scatter_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn bit_xor_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter_into_buffer(
            ReduceOp::BitXor,
            index,
            len,
            buffer,
        )
    }
    /// Performs a collective reduce-scatter bitwise AND, storing results into `buffer`.
    ///
    /// `len` elements starting at `index` are reduced and each PE in the team receives `len / num_pes` of the result: the first
    /// `len / num_pes` elements of `buffer`, which must hold at least that many (it is the share of this PE, not the whole
    /// reduction, that its length has to cover).
    ///
    /// # Safety
    /// All participating PEs must launch matching operations, counts and root roles in the same order.
    /// Every selected input/output range must fit its backing and contain valid, initialized values of a
    /// type supported by the selected native/manual algorithm.
    /// Exclude conflicting accesses until completion: manual algorithms may temporarily modify and restore
    /// the region's input, so even concurrent reads are not generally permitted. Keep backing and buffer
    /// ownership live; output buffers must have the operation's required capacity and not overlap inputs
    /// except for the explicitly in-place form. In-place buffers may use the beginning of this whole region
    /// as temporary storage and must fit that capacity. Respect this method's existing index/root mapping;
    /// constructing a whole-backing descriptor does not validate sub-region coordinates.
    ///
    /// # Collective Operation
    /// All PEs in the team must call this function.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes * num_pes).block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; num_pes]);
    /// unsafe {
    ///     let slice = mem_region.as_mut_slice();
    ///     for i in 0..num_pes * num_pes { slice[i] = usize::MAX; }
    ///     mem_region.bit_and_scatter_into_buffer(0, num_pes, buf).block();
    /// }
    ///```
    pub unsafe fn bit_and_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        // let slice = self.as_slice();
        // SAFETY: this operation's caller provides initialized, valid collective storage, excludes
        // conflicting accesses and coordinates matching participation through completion. Only the
        // whole-backing descriptor construction is unsafe; the existing algorithm call stays outside it.
        unsafe { self.collective_ops() }.reduce_scatter_into_buffer(
            ReduceOp::BitAnd,
            index,
            len,
            buffer,
        )
    }

    /// Blocks until all outstanding RDMA operations issued by this PE on this memory region
    /// have completed.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     let _ = mem_region.put(my_pe, my_pe, my_pe);
    /// }
    /// mem_region.wait_all();
    /// world.barrier();
    ///```
    pub fn wait_all(&self) {
        self.mr.wait_all();
    }
}

// This could be useful for if we want to transfer the actual data instead of the pointer
// impl<T: Remote + serde::Serialize> SharedMemoryRegion<T> {
//     pub(crate) fn serialize_local_data<S>(&self, s: S) -> Result<S::Ok, S::Error>
//     where
//         S: serde::Serializer,
//     {
//         unsafe { self.as_slice().unwrap().serialize(s) }
//     }
// }

impl<T: Remote> SharedMemoryRegion<T> {
    #[doc(alias("One-sided", "onesided"))]
    /// Blocking "put" of `len` elements from the local memory at `src` into this region at `index` on `pe`.
    ///
    /// `src` is ordinary caller memory (a stack array, a `Vec`, a global); it need not come from Lamellar.
    /// The runtime does not register it with the network, so a backend that needs a registered source stages
    /// it through an internal buffer (or sends it inline when small). On return `src` may be reused, but the
    /// data is not guaranteed to be visible on `pe` yet: call [`wait_all`](Self::wait_all) for that.
    ///
    /// # Safety
    /// `src` must be valid for reads of `len` elements, and `index + len` must be within this region.
    /// Mutual exclusivity with other readers and writers is not enforced.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the transfer; `pe` is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<u32> = world.alloc_shared_mem_region(num_pes).block();
    /// let local = [my_pe as u32 + 1];
    /// unsafe {
    ///     mem_region.put_ptr_blocking(my_pe, my_pe, local.as_ptr(), 1);
    ///     mem_region.wait_all();
    ///     let mut back = [0u32];
    ///     mem_region.get_into_ptr_blocking(my_pe, my_pe, back.as_mut_ptr(), 1);
    ///     assert_eq!(back, local);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn put_ptr_blocking(&self, pe: usize, index: usize, src: *const T, len: usize) {
        if len == 0 {
            return;
        }
        debug_assert!(index + len <= self.sub_region_size);
        // SAFETY: the caller guarantees `src` is valid for reads of `len` elements; it stays valid and unmodified
        // until the transfer below has consumed it, because `.block()` returns only after that (this fn's contract
        // lets the caller reuse `src` on return).
        let input = unsafe { MemregionRdmaInputInner::unregistered_raw(src, len) };
        // SAFETY: the caller guarantees `pe` is a valid PE and `index + len` lies within this sub-region, so
        // `sub_region_offset + index` stays within the parent allocation; mutual exclusion with other accesses to
        // the destination window is the caller's obligation (see # Safety). Only local source consumption is
        // awaited, remote visibility is left to `wait_all`, as documented.
        unsafe {
            self.mr
                .put_buffer(pe, self.sub_region_offset + index, input)
        }
        .block();
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Unmanaged form of [`put_ptr_blocking`](Self::put_ptr_blocking): the transfer is issued and tracked by no
    /// handle. `src` must stay valid and unmodified until [`wait_all`](Self::wait_all) (or another fence on
    /// this PE) has completed.
    ///
    /// # Safety
    /// As [`put_ptr_blocking`](Self::put_ptr_blocking), plus the lifetime requirement on `src` above.
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn put_ptr_unmanaged(&self, pe: usize, index: usize, src: *const T, len: usize) {
        if len == 0 {
            return;
        }
        debug_assert!(index + len <= self.sub_region_size);
        // SAFETY: the caller guarantees `src` is valid for reads of `len` elements and stays valid and unmodified
        // until `wait_all` (or another fence on this PE) has completed, which outlasts the unmanaged transfer.
        let input = unsafe { MemregionRdmaInputInner::unregistered_raw(src, len) };
        // SAFETY: the caller guarantees `pe` is a valid PE and `index + len` lies within this sub-region, so
        // `sub_region_offset + index` stays within the parent allocation, and excludes conflicting access to the
        // destination window. No handle tracks the transfer; completion is the caller's `wait_all`.
        unsafe {
            self.mr
                .put_buffer_unmanaged(pe, self.sub_region_offset + index, input)
        };
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking "get" of `len` elements from this region at `index` on `pe` into the local memory at `dst`.
    ///
    /// `dst` is ordinary caller memory; the runtime does not register it, so a backend that needs a registered
    /// destination stages the transfer. When this returns the data is in `dst`.
    ///
    /// # Safety
    /// `dst` must be valid for writes of `len` elements and not accessed by anything else during the call, and
    /// `index + len` must be within this region.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the transfer; `pe` is not notified. See [`put_ptr_blocking`](Self::put_ptr_blocking)
    /// for an example.
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn get_into_ptr_blocking(&self, pe: usize, index: usize, dst: *mut T, len: usize) {
        if len == 0 {
            return;
        }
        debug_assert!(index + len <= self.sub_region_size);
        // SAFETY: the caller supplies writable, suitably aligned destination storage, valid typed contents where
        // the buffer's typed access requires them, and no overlapping accesses through completion of this call.
        // The raw buffer token borrows dst; cloning the runtime does not own or extend caller storage.
        let buf = unsafe { LamellarBuffer::from_unregistered_raw(dst, len, self.mr.rdma.clone()) };
        // SAFETY: the caller validates pe and source window bounds and excludes conflicting source writes;
        // the blocking lower receive finishes before the borrowed destination may be reused.
        unsafe {
            self.mr
                .blocking_get_into_buffer(pe, self.sub_region_offset + index, buf)
        };
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Unmanaged form of [`get_into_ptr_blocking`](Self::get_into_ptr_blocking): `dst` must stay valid, and must not be
    /// read or written, until [`wait_all`](Self::wait_all) (or another fence on this PE) has completed.
    ///
    /// # Safety
    /// As [`get_into_ptr_blocking`](Self::get_into_ptr_blocking), plus the lifetime requirement on `dst` above.
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn get_into_ptr_unmanaged(&self, pe: usize, index: usize, dst: *mut T, len: usize) {
        if len == 0 {
            return;
        }
        debug_assert!(index + len <= self.sub_region_size);
        // SAFETY: the caller retains valid aligned destination storage with appropriate typed initialization
        // and excludes all other accesses until explicitly arranged completion; this descriptor does not own dst.
        let buf = unsafe { LamellarBuffer::from_unregistered_raw(dst, len, self.mr.rdma.clone()) };
        // SAFETY: the caller supplies valid pe/window bounds and stable source data and keeps dst live until
        // completion. Existing unmanaged provider dispatch/accounting and caller-managed lifetime remain unchanged.
        unsafe {
            self.mr
                .get_into_buffer_unmanaged(pe, self.sub_region_offset + index, buf)
        };
    }
}

impl<T: Remote> SharedMemoryRegion<T> {
    /// Reinterprets this region (or sub-region) as a region of `U`, returning
    /// [`MemRegionError::MemNotAlignedError`] if the view would not be valid for `U`.
    ///
    /// The result covers exactly the same bytes; indices into it count `U`s, so sub-regions and
    /// atomics on the new region address `U`-sized slots. The view is valid when, for this region
    /// or sub-region:
    /// * `size_of::<U>()` is non-zero and divides both its byte offset and its byte length, and
    /// * the start of the allocation on this PE is a multiple of `align_of::<U>()`.
    ///
    /// Symmetric allocations are placed at the same offset on every PE, so the allocation-alignment
    /// check done on the calling PE stands for all of them. The check is skipped on a PE that holds
    /// no data for the region (a sub-team allocation seen from outside the team).
    ///
    /// The alignment an allocation gets is the one requested for its element type, so a region
    /// allocated as `u8` is not guaranteed to be suitable for wider types. Allocating as the widest
    /// type needed (and casting down to `u8` where bytes are wanted) always is.
    ///
    /// # Safety
    /// This call is unsafe because the bytes of the region are reinterpreted: every bit pattern
    /// that is read through the new view must be a valid `U`, and the caller must not create
    /// overlapping typed accesses that race.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    ///
    /// // allocated as u64 so that it is aligned for u64
    /// let words: SharedMemoryRegion<u64> = world.alloc_shared_mem_region(4).block();
    /// unsafe {
    ///     let bytes: SharedMemoryRegion<u8> = words.try_cast().unwrap();
    ///     assert_eq!(bytes.len(), 32);
    ///     // a byte offset that is not a multiple of 8 cannot be viewed as u64
    ///     assert!(bytes.sub_region(1..9).try_cast::<u64>().is_err());
    ///     let back: SharedMemoryRegion<u64> = bytes.sub_region(8..24).try_cast().unwrap();
    ///     assert_eq!(back.len(), 2);
    ///     back.atomic_store(my_pe, 0, 7).block();
    ///     assert_eq!(words.atomic_load(my_pe, 1).block(), 7);
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn try_cast<U: Remote>(&self) -> Result<SharedMemoryRegion<U>, MemRegionError> {
        let (t_size, u_size) = (std::mem::size_of::<T>(), std::mem::size_of::<U>());
        if u_size == 0 {
            return Err(MemRegionError::MemNotAlignedError);
        }
        let byte_offset = self.sub_region_offset * t_size;
        let byte_len = self.sub_region_size * t_size;
        if !byte_offset.is_multiple_of(u_size) || !byte_len.is_multiple_of(u_size) {
            return Err(MemRegionError::MemNotAlignedError);
        }
        if self.mr.mode != Mode::Remote {
            let base: usize = self.mr.alloc.inner_alloc.addr().into();
            if !base.is_multiple_of(std::mem::align_of::<U>()) {
                return Err(MemRegionError::MemNotAlignedError);
            }
        }
        Ok(SharedMemoryRegion {
            mr: self.mr.clone(),
            sub_region_offset: byte_offset / u_size,
            sub_region_size: byte_len / u_size,
            phantom: PhantomData,
        })
    }

    /// Like [`try_cast`](Self::try_cast), but panics if the view would not be valid for `U`.
    ///
    /// # Safety
    /// See [`try_cast`](Self::try_cast).
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn cast<U: Remote>(&self) -> SharedMemoryRegion<U> {
        // SAFETY: the caller supplies the same target-type validity and aliasing obligations as try_cast;
        // that helper retains the backing Darc and checks the existing selected-view size/alignment policy.
        unsafe { self.try_cast::<U>() }
            .expect("memory region is not suitably sized or aligned for the requested type")
    }
}

impl<T: Remote + PartialEq> SharedMemoryRegion<T> {
    #[doc(alias("One-sided", "onesided"))]
    /// Atomically compares the element at `index` on the given `pe` with `current` and, if they
    /// are equal, replaces it with `new`.
    ///
    /// Returns an [`AtomicCompareExchangeOpHandle`] whose `block()` / `.await` resolves to
    /// `Ok(previous)` if the exchange happened and `Err(actual)` if it did not.
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    /// # One-sided Operation
    /// The calling PE initiates the atomic operation; the target PE is not notified.
    ///
    /// # Examples
    ///```
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let mem_region: SharedMemoryRegion<usize> = world.alloc_shared_mem_region(num_pes).block();
    /// unsafe {
    ///     mem_region.atomic_store(my_pe, my_pe, 5).block();
    ///     assert_eq!(mem_region.atomic_compare_exchange(my_pe, my_pe, 5, 6).block(), Ok(5));
    ///     assert_eq!(mem_region.atomic_compare_exchange(my_pe, my_pe, 5, 7).block(), Err(6));
    /// }
    ///```
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_compare_exchange(
        &self,
        pe: usize,
        index: usize,
        current: T,
        new: T,
    ) -> AtomicCompareExchangeOpHandle<T> {
        self.mr
            .atomic_compare_exchange(pe, self.sub_region_offset + index, current, new)
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Blocking form of [`atomic_compare_exchange`](Self::atomic_compare_exchange).
    ///
    /// # Safety
    /// This call is unsafe because the caller must ensure `index` is within bounds.
    ///
    /// The PE and selected element must be valid, aligned and initialized for `T`, and the backend must support
    /// this atomic operation/type. Coordinate all aliases with the backend's atomic domain; a CPU reference or
    /// incompatible local/remote access is not made safe merely by issuing an atomic operation. Keep backing
    /// ownership live and observe the operation's existing completion contract before conflicting accesses.
    #[deny(unsafe_op_in_unsafe_fn)]
    pub unsafe fn atomic_compare_exchange_blocking(
        &self,
        pe: usize,
        index: usize,
        current: T,
        new: T,
    ) -> Result<T, T> {
        self.mr
            .atomic_compare_exchange_blocking(pe, self.sub_region_offset + index, current, new)
    }
}

//account for subregion stuff
impl<T: Remote> SharedMemoryRegion<T> {
    /// The collectives of this region: native when supported for `T`, otherwise the put/get algorithms.
    /// This descriptor deliberately covers the whole backing. Each forwarder retains its existing offset
    /// expression; some rooted/scatter forwarders currently do not add the sub-region offset. Constructing
    /// the descriptor does not validate or normalize those coordinates.
    ///
    /// # Safety
    /// Callers must uphold the selected collective's valid initialized `T` ranges, exclusive access while
    /// manual algorithms temporarily modify/restore storage, matching team participation/order and root
    /// roles, and buffer/scratch capacity and lifetime through completion. Unsupported types/backings are
    /// not made valid by constructing this descriptor; `Remote` alone is not a POD/zero-validity proof.
    pub(crate) unsafe fn collective_ops(&self) -> super::collective_manual::RegionCollective<T> {
        let mut whole = self.clone();
        whole.sub_region_offset = 0;
        whole.sub_region_size = self.mr.alloc.num_bytes() / std::mem::size_of::<T>();
        // SAFETY: this is the same backing's existing `T` interpretation; as_base clones allocation,
        // registration, scheduler, counters and collective scratch ownership without reading elements.
        // The caller supplies the collective access/initialization contracts stated above.
        super::collective_manual::RegionCollective::new(unsafe { self.mr.as_base::<T>() }, whole)
    }
}

#[deny(unsafe_op_in_unsafe_fn)]
impl<T: Remote> RegisteredMemoryRegion<T> for SharedMemoryRegion<T> {
    fn len(&self) -> usize {
        self.sub_region_size
    }
    fn addr(&self) -> MemResult<CommAllocAddr> {
        let addr = self.mr.addr()?;
        Ok(addr + self.sub_region_offset * std::mem::size_of::<T>())
    }
    unsafe fn as_slice(&self) -> &[T] {
        if self.mr.mode == Mode::Remote {
            return &[];
        }
        // SAFETY: the region owns its backing allocation. Obtaining its existing raw pointer creates no memory
        // references; this inherits the allocator's existing address/provenance boundary.
        let ptr = unsafe { self.mr.alloc.as_mut_ptr::<T>() };
        let view = super::shared_local_view::LocalView::new(
            ptr,
            self.mr.alloc.num_bytes(),
            self.sub_region_offset,
            self.sub_region_size,
        );
        // SAFETY: ownership keeps the checked range live for this self-borrow; the unsafe caller guarantees valid
        // initialized T values and no writes. Only a shared reference to the selected range is constructed.
        unsafe { view.as_slice() }
    }
    unsafe fn as_mut_slice(&self) -> &mut [T] {
        if self.mr.mode == Mode::Remote {
            return &mut [];
        }
        // SAFETY: the region owns its allocation; its existing raw-pointer accessor creates no references.
        let ptr = unsafe { self.mr.alloc.as_mut_ptr::<T>() };
        let view = super::shared_local_view::LocalView::new(
            ptr,
            self.mr.alloc.num_bytes(),
            self.sub_region_offset,
            self.sub_region_size,
        );
        // SAFETY: ownership bounds the lifetime to self; the caller guarantees initialized T values and exclusive
        // access to this requested range. No mutable reference to unrelated backing elements is constructed.
        unsafe { view.as_mut_slice() }
    }
    unsafe fn as_ptr(&self) -> MemResult<*const T> {
        self.addr().map(|addr| addr.as_ptr())
    }
    unsafe fn as_mut_ptr(&self) -> MemResult<*mut T> {
        self.addr().map(|addr| addr.as_mut_ptr())
    }
}

impl<T: Remote> MemRegionId for SharedMemoryRegion<T> {
    fn id(&self) -> usize {
        self.mr.id()
    }
}

impl<T: Remote> SubRegion<T> for SharedMemoryRegion<T> {
    fn sub_region<R: std::ops::RangeBounds<usize>>(&self, range: R) -> Self {
        let (start, len) =
            crate::utils::range_to_start_len(range, self.sub_region_size, "memory region");
        SharedMemoryRegion {
            mr: self.mr.clone(),
            sub_region_offset: self.sub_region_offset + start,
            sub_region_size: len,
            phantom: PhantomData,
        }
    }
}

#[deny(unsafe_op_in_unsafe_fn)]
impl<T: Remote> RTMemoryRegionRDMA<T> for SharedMemoryRegion<T> {
    unsafe fn put(&self, pe: usize, index: usize, data: T) -> RdmaHandle<T> {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the
        // typed operation retains the original arguments and adds the same subregion offset exactly once.
        unsafe { self.mr.put(pe, self.sub_region_offset + index, data) }
    }
    unsafe fn put_blocking(&self, pe: usize, index: usize, data: T) {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the
        // typed operation retains the original arguments and adds the same subregion offset exactly once.
        unsafe {
            self.mr
                .put_blocking(pe, self.sub_region_offset + index, data)
        }
    }
    unsafe fn put_unmanaged(&self, pe: usize, index: usize, data: T) {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the sub-region
        // offset is added exactly once, so the range stays the caller's.
        unsafe {
            self.mr
                .alloc
                .inner_alloc
                .put_unmanaged(data, pe, self.sub_region_offset + index)
        };
    }
    unsafe fn put_buffer(
        &self,
        pe: usize,
        index: usize,
        data: impl Into<MemregionRdmaInputInner<T>>,
    ) -> RdmaHandle<T> {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the
        // typed operation retains the original arguments and adds the same subregion offset exactly once.
        unsafe { self.mr.put_buffer(pe, self.sub_region_offset + index, data) }
    }
    unsafe fn put_buffer_unmanaged(
        &self,
        pe: usize,
        index: usize,
        data: impl Into<MemregionRdmaInputInner<T>>,
    ) {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the sub-region
        // offset is added exactly once, so the range stays the caller's.
        unsafe {
            self.mr
                .alloc
                .inner_alloc
                .put_buffer_unmanaged(data, pe, self.sub_region_offset + index)
        };
    }
    unsafe fn put_all(&self, index: usize, data: T) -> RdmaHandle<T> {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the
        // typed operation retains the original arguments and adds the same subregion offset exactly once.
        unsafe { self.mr.put_all(self.sub_region_offset + index, data) }
    }
    unsafe fn put_all_unmanaged(&self, index: usize, data: T) {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the sub-region
        // offset is added exactly once, so the range stays the caller's.
        unsafe {
            self.mr
                .alloc
                .inner_alloc
                .put_all_unmanaged(data, self.sub_region_offset + index)
        };
    }
    unsafe fn put_all_buffer(
        &self,
        index: usize,
        data: impl Into<MemregionRdmaInputInner<T>>,
    ) -> RdmaHandle<T> {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the
        // typed operation retains the original arguments and adds the same subregion offset exactly once.
        unsafe { self.mr.put_all_buffer(self.sub_region_offset + index, data) }
    }
    unsafe fn put_all_buffer_unmanaged(
        &self,
        index: usize,
        data: impl Into<MemregionRdmaInputInner<T>>,
    ) {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the sub-region
        // offset is added exactly once, so the range stays the caller's.
        unsafe {
            self.mr
                .alloc
                .inner_alloc
                .put_all_buffer_unmanaged(data, self.sub_region_offset + index)
        };
    }

    unsafe fn get(&self, pe: usize, index: usize) -> RdmaGetHandle<T> {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the
        // typed operation retains the original arguments and adds the same subregion offset exactly once.
        unsafe { self.mr.get(pe, self.sub_region_offset + index) }
    }
    unsafe fn get_buffer(&self, pe: usize, index: usize, len: usize) -> RdmaGetBufferHandle<T> {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the
        // typed operation retains the original arguments and adds the same subregion offset exactly once.
        unsafe { self.mr.get_buffer(pe, self.sub_region_offset + index, len) }
    }
    unsafe fn get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        // SAFETY: the trait caller establishes valid ranges, initialization and nonconflicting access; the
        // typed operation retains the original arguments and adds the same subregion offset exactly once.
        unsafe {
            self.mr
                .get_into_buffer(pe, self.sub_region_offset + index, data)
        }
    }
    unsafe fn get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) {
        // SAFETY: the trait caller arranges range/access validity and unmanaged completion/retention.
        // This is the original unmanaged route, with the same offset and no new completion guarantee.
        unsafe {
            self.mr
                .get_into_buffer_unmanaged(pe, self.sub_region_offset + index, data);
        }
    }
    // unsafe fn put_comm_slice(&self, pe: usize, index: usize, data: CommSlice<T>) -> RdmaHandle<T> {
    //     self.mr
    //         .put_comm_slice(pe, self.sub_region_offset + index, data)
    // }
    // unsafe fn get_comm_slice(&self, pe: usize, index: usize, data: CommSlice<T>) -> RdmaHandle<T> {
    //     // println!("iget_slice {:?} {:?}",pe,self.sub_region_offset + index);
    //     self.mr
    //         .get_comm_slice(pe, self.sub_region_offset + index, data)
    // }
}

impl<T: Remote> std::fmt::Debug for SharedMemoryRegion<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{:?}] shared mem region:  {:?} ", self.mr.pe, self.mr,)
    }
}

impl<T: Remote> LamellarWrite for SharedMemoryRegion<T> {}
impl<T: Remote> LamellarRead for SharedMemoryRegion<T> {}

impl<T: Remote> From<&SharedMemoryRegion<T>> for LamellarMemoryRegion<T> {
    fn from(smr: &SharedMemoryRegion<T>) -> Self {
        LamellarMemoryRegion::Shared(smr.clone())
    }
}

impl<T: Dist> From<&SharedMemoryRegion<T>> for LamellarArrayRdmaOutput<T> {
    fn from(smr: &SharedMemoryRegion<T>) -> Self {
        // println!("from");
        LamellarArrayRdmaOutput::SharedMemRegion(smr.clone())
    }
}

impl<T: Dist> TeamFrom<&SharedMemoryRegion<T>> for LamellarArrayRdmaOutput<T> {
    fn team_from(smr: &SharedMemoryRegion<T>, _team: &Arc<LamellarTeam>) -> Self {
        LamellarArrayRdmaOutput::SharedMemRegion(smr.clone())
    }
}

impl<T: Dist> From<&SharedMemoryRegion<T>> for LamellarArrayRdmaInput<T> {
    fn from(smr: &SharedMemoryRegion<T>) -> Self {
        // println!("from");
        LamellarArrayRdmaInput::SharedMemRegion(smr.clone())
    }
}

impl<T: Dist> TeamFrom<&SharedMemoryRegion<T>> for LamellarArrayRdmaInput<T> {
    fn team_from(smr: &SharedMemoryRegion<T>, _team: &Arc<LamellarTeam>) -> Self {
        LamellarArrayRdmaInput::SharedMemRegion(smr.clone())
    }
}

impl<T: Dist> TeamTryFrom<&SharedMemoryRegion<T>> for LamellarArrayRdmaOutput<T> {
    fn team_try_from(
        smr: &SharedMemoryRegion<T>,
        _team: &Arc<LamellarTeam>,
    ) -> Result<Self, anyhow::Error> {
        Ok(LamellarArrayRdmaOutput::SharedMemRegion(smr.clone()))
    }
}

impl<T: Dist> TeamTryFrom<&SharedMemoryRegion<T>> for LamellarArrayRdmaInput<T> {
    fn team_try_from(
        smr: &SharedMemoryRegion<T>,
        _team: &Arc<LamellarTeam>,
    ) -> Result<Self, anyhow::Error> {
        Ok(LamellarArrayRdmaInput::SharedMemRegion(smr.clone()))
    }
}

impl<T: Remote> Drop for SharedMemoryRegion<T> {
    fn drop(&mut self) {
        trace!(target: "drop", "drop SharedMemoryRegion");
    }
}

/// AUDIT-ATOMSUB1 regression test (multi-PE).
///
/// The network backends negated a `Sub` operand in place each time they issued the op, and `atomic_op_all` issues the
/// same op to every PE, so the sign alternated: PE 0 was subtracted from, PE 1 added to, PE 2 subtracted from, and so
/// on (on the backends with an on-node CPU path the pattern also depends on which PEs share a node). The public API
/// only sends `Write` through `atomic_op_all` (`put_all`), so this calls it directly: every PE subtracts its own
/// `pe + 1` from its own slot on all PEs, with the managed and the unmanaged form, then checks every slot. The public
/// single-PE paths (`atomic_sub`, `atomic_fetch_sub`, also for `f64` when the backend has float atomics, which the old
/// byte-wise negation got wrong) are checked as well.
///
/// It needs a world of 2 or more PEs (3 or more show the alternation), so it is ignored in `cargo test`; run the lib
/// test binary under the launcher, for example
/// `prterun --np 4 --map-by ppr:2:node <lib test binary> memregion::shared::audit_atomsub1 --ignored --nocapture`
/// with `LAMELLAR_BACKEND` set to the backend under test. On one PE it passes trivially.
#[cfg(test)]
mod audit_atomsub1 {
    use super::SharedMemoryRegion;
    use crate::lamellae::comm::CommInfo;
    use crate::lamellae::comm::atomic::{AtomicOp, AtomicOpType};
    use crate::{ActiveMessaging, LamellarWorldBuilder, RemoteMemoryRegion};

    #[test]
    #[ignore = "multi-PE: run the lib test binary under a launcher with 2 or more PEs (see the module doc)"]
    fn sub_reaches_every_pe_negated_once() {
        let world = LamellarWorldBuilder::new().build();
        let (my_pe, num_pes) = (world.my_pe(), world.num_pes());
        const BASE: i64 = 1_000_000;
        // slots [0, n): managed sub-all; [n, 2n): unmanaged sub-all; [2n, 3n): atomic_sub to each PE;
        // [3n, 4n): atomic_fetch_sub to each PE. Slot k*n + q belongs to PE q, which subtracts q + 1 from it.
        let mr: SharedMemoryRegion<i64> = world.alloc_shared_mem_region(4 * num_pes).block();
        // SAFETY: no RDMA targets the region yet (the barrier below orders these writes before any remote op).
        unsafe { mr.as_mut_slice().iter_mut().for_each(|x| *x = BASE) };
        let fmr = world
            .team_rt
            .lamellae
            .comm()
            .atomic_op_avail::<f64>(AtomicOpType::Sum)
            .then(|| {
                let fmr: SharedMemoryRegion<f64> = world.alloc_shared_mem_region(num_pes).block();
                // SAFETY: as above.
                unsafe { fmr.as_mut_slice().iter_mut().for_each(|x| *x = 100.0) };
                fmr
            });
        world.barrier();
        let v = my_pe as i64 + 1;
        let off = mr.sub_region_offset;
        mr.mr
            .atomic_op_all(off + my_pe, AtomicOp::Sub(Box::pin(v)))
            .block();
        mr.mr
            .atomic_op_all_unmanaged(off + num_pes + my_pe, AtomicOp::Sub(Box::pin(v)));
        let mut fetch_errors = Vec::new();
        for pe in 0..num_pes {
            // SAFETY: the index is inside the region on every PE, and the region is only accessed atomically until
            // the barrier below.
            unsafe {
                mr.atomic_sub(pe, 2 * num_pes + my_pe, v).block();
                let old = mr.atomic_fetch_sub(pe, 3 * num_pes + my_pe, v).block();
                if old != BASE {
                    fetch_errors.push(format!(
                        "atomic_fetch_sub on PE {pe} returned {old}, expected {BASE}"
                    ));
                }
                if let Some(fmr) = &fmr {
                    fmr.atomic_sub(pe, my_pe, 2.5).block();
                }
            }
        }
        world.wait_all();
        world.barrier();
        let mut errors = fetch_errors;
        // SAFETY: every op on the region completed (wait_all + barrier on every PE) and no PE writes it again.
        let got = unsafe { mr.as_slice() };
        for (k, what) in [
            "atomic_op_all(Sub)",
            "atomic_op_all_unmanaged(Sub)",
            "atomic_sub",
            "atomic_fetch_sub",
        ]
        .iter()
        .enumerate()
        {
            for q in 0..num_pes {
                let want = BASE - (q as i64 + 1);
                let have = got[k * num_pes + q];
                if have != want {
                    errors.push(format!(
                        "PE {my_pe}: {what} from PE {q}: {have}, expected {want}"
                    ));
                }
            }
        }
        if let Some(fmr) = &fmr {
            // SAFETY: as above.
            let fgot = unsafe { fmr.as_slice() };
            for (q, &have) in fgot.iter().enumerate() {
                if have != 97.5 {
                    errors.push(format!(
                        "PE {my_pe}: f64 atomic_sub from PE {q}: {have}, expected 97.5"
                    ));
                }
            }
        }
        println!(
            "AUDIT-ATOMSUB1 PE {my_pe}/{num_pes}: {} mismatch(es){}",
            errors.len(),
            if fmr.is_some() {
                ", f64 checked"
            } else {
                ", no f64 atomics"
            }
        );
        for e in &errors {
            println!("AUDIT-ATOMSUB1 MISMATCH {e}");
        }
        world.barrier();
        assert!(
            errors.is_empty(),
            "{} mismatch(es) on PE {my_pe}",
            errors.len()
        );
    }
}
