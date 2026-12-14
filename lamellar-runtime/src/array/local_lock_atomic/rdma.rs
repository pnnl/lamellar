//! Lock-based RDMA facade. Array accesses retain the existing per-PE lock discipline.
//!
//! Transfers still use raw object bytes of `T`, including padding. `Dist`/`Copy` alone does not
//! establish that those bytes are initialized or that this representation is portable. This
//! cleanup does not resolve that pre-existing transfer-layer limitation or change its wire format.
#![deny(unsafe_op_in_unsafe_fn)]

use futures_util::future::join_all;
use parking_lot::Mutex;

use crate::array::local_lock_atomic::*;
use crate::array::rdma::private::{LamellarRdmaGet, LamellarRdmaPut, Sealed};

use crate::array::private::{ArrayExecAm, LamellarArrayPrivate};

use crate::array::*;
use crate::lamellae::CommSlice;
use crate::memregion::{
    AsLamellarBuffer, Dist, LamellarBuffer, MemregionRdmaInput, MemregionRdmaInputInner,
    RTMemoryRegionRDMA,
};

impl<T: Dist> LocalLockArray<T> {
    #[doc(alias("One-sided", "onesided"))]
    /// Performs a put of a single element into the array at the given global `index`.
    ///
    /// Acquires a write lock on the affected element's PE before transferring data, ensuring
    /// mutual exclusion with any concurrent reads or writes on that PE.
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes, Distribution::Block).block();
    ///
    /// if my_pe == 0 {
    ///     for i in 0..array.len() {
    ///         array.put(i, my_pe).block();
    ///     }
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    pub fn put(&self, index: usize, data: T) -> ArrayRdmaPutHandle<T> {
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaPut<T>>::put(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget put of a single element at the given global `index`.
    ///
    /// No completion handle is returned; use [`LocalLockArray::wait_all`] or a barrier to
    /// ensure the transfer is complete before accessing the destination.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes, Distribution::Block).block();
    ///
    /// if my_pe == 0 {
    ///     for i in 0..array.len() {
    ///         array.put_unmanaged(i, my_pe);
    ///     }
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    pub fn put_unmanaged(&self, index: usize, data: T) {
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaPut<T>>::put_unmanaged(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a put of a buffer into the array starting at global `index`.
    ///
    /// A write lock is acquired on each target PE before writing to its local segment. The
    /// runtime distributes writes across PEs according to the array's [`Distribution`].
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfers.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(10);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// if my_pe == 0 {
    ///     array.put_buffer(0, &src).block();
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    pub fn put_buffer<U: Into<MemregionRdmaInput<T>>>(
        &self,
        index: usize,
        buf: U,
    ) -> ArrayRdmaPutHandle<T> {
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaPut<T>>::put_buffer(self, index, buf.into(), Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget put of a buffer starting at global `index`.
    ///
    /// No completion handle is returned; use [`LocalLockArray::wait_all`] or a barrier to
    /// ensure all transfers complete.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfers.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(10);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// if my_pe == 0 {
    ///     array.put_buffer_unmanaged(0, &src);
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    pub fn put_buffer_unmanaged<U: Into<MemregionRdmaInput<T>>>(&self, index: usize, buf: U) {
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe {
            <Self as LamellarRdmaPut<T>>::put_buffer_unmanaged(self, index, buf.into(), Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a put of a single element directly to PE `pe` at `offset` within that PE's
    /// local segment of the array.
    ///
    /// Acquires a write lock on PE `pe` before the transfer.
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    ///
    /// if my_pe == 0 && num_pes > 1 {
    ///     array.put_pe(1, 0, 42).block();
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_pe(&self, pe: usize, offset: usize, data: T) -> ArrayRdmaPutHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::put_pe");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget put of a single element directly to PE `pe` at `offset`.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    ///
    /// if my_pe == 0 && num_pes > 1 {
    ///     array.put_pe_unmanaged(1, 0, 42);
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_pe_unmanaged(&self, pe: usize, offset: usize, data: T) {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::put_pe_unmanaged");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe_unmanaged(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a put of a buffer directly to PE `pe` starting at `offset` within that PE's
    /// local segment of the array.
    ///
    /// Acquires a write lock on PE `pe` for the duration of the transfer.
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(5);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// if my_pe == 0 && num_pes > 1 {
    ///     array.put_pe_buffer(1, 0, &src).block();
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_pe_buffer<U: Into<MemregionRdmaInput<T>>>(
        &self,
        pe: usize,
        offset: usize,
        buf: U,
    ) -> ArrayRdmaPutHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::put_pe_buffer");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe_buffer(self, pe, offset, buf.into(), Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget put of a buffer directly to PE `pe` at `offset`.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(5);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// if my_pe == 0 && num_pes > 1 {
    ///     array.put_pe_buffer_unmanaged(1, 0, &src);
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_pe_buffer_unmanaged<U: Into<MemregionRdmaInput<T>>>(
        &self,
        pe: usize,
        offset: usize,
        buf: U,
    ) {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::put_pe_buffer_unmanaged");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe {
            <Self as LamellarRdmaPut<T>>::put_pe_buffer_unmanaged(
                self,
                pe,
                offset,
                buf.into(),
                Sealed,
            )
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Broadcasts a put of a single element to all PEs at `offset` within each PE's local
    /// segment of the array.
    ///
    /// Acquires a write lock on each target PE before writing.
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfers.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    ///
    /// if my_pe == 0 {
    ///     array.put_all(0, 42).block();
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_all(&self, offset: usize, data: T) -> ArrayRdmaPutHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::put_all");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaPut<T>>::put_all(self, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Fire-and-forget broadcast of a single element to all PEs at `offset`.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfers.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    ///
    /// if my_pe == 0 {
    ///     array.put_all_unmanaged(0, 42);
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_all_unmanaged(&self, offset: usize, data: T) {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::put_all_unmanaged");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaPut<T>>::put_all_unmanaged(self, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Broadcasts a buffer to all PEs starting at `offset` within each PE's local segment of
    /// the array.
    ///
    /// Acquires a write lock on each target PE before writing.
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfers.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(5);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// if my_pe == 0 {
    ///     array.put_all_buffer(0, &src).block();
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_all_buffer<U: Into<MemregionRdmaInput<T>>>(
        &self,
        offset: usize,
        buf: U,
    ) -> ArrayRdmaPutHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::put_all_buffer");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaPut<T>>::put_all_buffer(self, offset, buf.into(), Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Fire-and-forget broadcast of a buffer to all PEs starting at `offset`.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfers.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(5);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// if my_pe == 0 {
    ///     array.put_all_buffer_unmanaged(0, &src);
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_all_buffer_unmanaged<U: Into<MemregionRdmaInput<T>>>(&self, offset: usize, buf: U) {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::put_all_buffer_unmanaged");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe {
            <Self as LamellarRdmaPut<T>>::put_all_buffer_unmanaged(self, offset, buf.into(), Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of a single element at the given global `index`.
    ///
    /// Acquires a read lock on the affected element's PE, allowing concurrent reads but
    /// excluding writes for the duration of the transfer. Returns an [`ArrayRdmaGetHandle`]
    /// that resolves to `T` when `spawn()`ed or `block()`ed.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let val = array.get(0).block();
    /// println!("PE{my_pe} got array[0] = {val}");
    ///```
    pub fn get(&self, index: usize) -> ArrayRdmaGetHandle<T> {
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaGet<T>>::get(self, index, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of a single element at the given global `index`, blocking
    /// the calling thread until the transfer completes.
    ///
    /// Acquires a read lock on the affected element's PE, allowing concurrent reads but excluding
    /// writes for the duration of the transfer.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let val = array.blocking_get(0);
    /// println!("PE{my_pe} got array[0] = {val}");
    ///```
    pub fn blocking_get(&self, index: usize) -> T {
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get(self, index, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of `num_elems` elements starting at global `index`.
    ///
    /// Acquires a read lock on each target PE for its portion of the transfer. Returns an
    /// [`ArrayRdmaGetBufferHandle`] that resolves to `Vec<T>` when `spawn()`ed or `block()`ed.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfers.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let data = array.get_buffer(0, 10).block();
    /// println!("PE{my_pe} first 10 elements: {:?}", data);
    ///```
    pub fn get_buffer(&self, index: usize, num_elems: usize) -> ArrayRdmaGetBufferHandle<T> {
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer(self, index, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of `num_elems` elements starting at global `index`, blocking
    /// the calling thread until the transfer completes.
    ///
    /// Acquires a read lock on each target PE for its portion of the transfer.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfers.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let data = array.blocking_get_buffer(0, 10);
    /// println!("PE{my_pe} first 10 elements: {:?}", data);
    ///```
    pub fn blocking_get_buffer(&self, index: usize, num_elems: usize) -> Vec<T> {
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get_buffer(self, index, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of elements starting at global `index` into the provided pre-allocated
    /// [`LamellarBuffer`].
    ///
    /// The number of elements transferred equals `data.len()`. Returns an
    /// [`ArrayRdmaGetIntoBufferHandle`] that must be `spawn()`ed or `block()`ed.
    /// Use [`LamellarBuffer::from_vec`] to wrap an owned `Vec` as the destination buffer.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfers.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let dst: Vec<usize> = vec![0usize; 10];
    /// let mut buf = LamellarBuffer::from_vec(&world, dst);
    /// let handle = buf.split_off(0);
    /// array.get_into_buffer(0, handle).block();
    /// let result = buf.try_unwrap().expect("no other references exist");
    /// println!("PE{my_pe} first 10 elements: {:?}", result);
    ///```
    pub fn get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) -> ArrayRdmaGetIntoBufferHandle<T, B> {
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of elements starting at global `index` into the provided
    /// pre-allocated [`LamellarBuffer`], blocking the calling thread until the transfer completes.
    ///
    /// The number of elements transferred equals `data.len()`.
    /// Use [`LamellarBuffer::from_vec`] to wrap an owned `Vec` as the destination buffer.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfers.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let dst: Vec<usize> = vec![0usize; 10];
    /// let buf = LamellarBuffer::from_vec(&world, dst);
    /// array.blocking_get_into_buffer(0, buf);
    ///```
    pub fn blocking_get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) {
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get_into_buffer(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget get into the provided [`LamellarBuffer`].
    ///
    /// No completion handle is returned; use [`LocalLockArray::wait_all`] or a barrier to
    /// determine when the transfer is complete before reading from `data`.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfers.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let dst: Vec<usize> = vec![0usize; 10];
    /// let buf = LamellarBuffer::from_vec(&world, dst);
    /// array.get_into_buffer_unmanaged(0, buf);
    /// world.wait_all();
    /// world.barrier();
    ///```
    pub fn get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) {
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe {
            <Self as LamellarRdmaGet<T>>::get_into_buffer_unmanaged(self, index, data, Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of a single element directly from PE `pe` at `offset` within that PE's
    /// local segment of the array.
    ///
    /// Acquires a read lock on PE `pe` for the duration of the transfer.
    /// Returns an [`ArrayRdmaGetHandle`] that resolves to `T` when `spawn()`ed or `block()`ed.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let val = array.get_pe(0, 0).block();
    /// println!("PE{my_pe} read PE0[0] = {val}");
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn get_pe(&self, pe: usize, offset: usize) -> ArrayRdmaGetHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::get_pe");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaGet<T>>::get_pe(self, pe, offset, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of a single element directly from PE `pe` at `offset`,
    /// blocking the calling thread until the transfer completes.
    ///
    /// Acquires a read lock on PE `pe` for the duration of the transfer.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let val = array.blocking_get_pe(0, 0);
    /// println!("PE{my_pe} read PE0[0] = {val}");
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn blocking_get_pe(&self, pe: usize, offset: usize) -> T {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::blocking_get_pe");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get_pe(self, pe, offset, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of `num_elems` elements from PE `pe` starting at `offset`.
    ///
    /// Acquires a read lock on PE `pe` for the duration of the transfer. Returns an
    /// [`ArrayRdmaGetBufferHandle`] that resolves to `Vec<T>` when `spawn()`ed or `block()`ed.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let data = array.get_buffer_pe(0, 0, 5).block();
    /// println!("PE{my_pe} PE0 data[0..5]: {:?}", data);
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn get_buffer_pe(
        &self,
        pe: usize,
        offset: usize,
        num_elems: usize,
    ) -> ArrayRdmaGetBufferHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::get_buffer_pe");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer_pe(self, pe, offset, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of `num_elems` elements from PE `pe` starting at `offset`,
    /// blocking the calling thread until the transfer completes.
    ///
    /// Acquires a read lock on PE `pe` for the duration of the transfer.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let data = array.blocking_get_buffer_pe(0, 0, 5);
    /// println!("PE{my_pe} PE0 data[0..5]: {:?}", data);
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn blocking_get_buffer_pe(&self, pe: usize, offset: usize, num_elems: usize) -> Vec<T> {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::blocking_get_buffer_pe");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe {
            <Self as LamellarRdmaGet<T>>::blocking_get_buffer_pe(
                self, pe, offset, num_elems, Sealed,
            )
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get from PE `pe` at `offset` into the provided pre-allocated [`LamellarBuffer`].
    ///
    /// Acquires a read lock on PE `pe` for the duration of the transfer. The number of elements
    /// transferred equals `data.len()`. Returns an [`ArrayRdmaGetIntoBufferHandle`] that must be
    /// `spawn()`ed or `block()`ed.
    /// Use [`LamellarBuffer::from_one_sided_memory_region`] or [`LamellarBuffer::from_vec`] to
    /// construct the destination buffer.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let dst = world.alloc_one_sided_mem_region::<usize>(5);
    /// let buf = unsafe { LamellarBuffer::from_one_sided_memory_region(dst.clone()) };
    /// array.get_into_buffer_pe(0, 0, buf).block();
    /// println!("PE{my_pe} PE0 data[0..5]: {:?}", unsafe { dst.as_slice() });
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn get_into_buffer_pe<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        data: LamellarBuffer<T, B>,
    ) -> ArrayRdmaGetIntoBufferHandle<T, B> {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::get_into_buffer_pe");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer_pe(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get from PE `pe` at `offset` into the provided pre-allocated
    /// [`LamellarBuffer`], blocking the calling thread until the transfer completes.
    ///
    /// Acquires a read lock on PE `pe` for the duration of the transfer. The number of elements
    /// transferred equals `data.len()`.
    /// Use [`LamellarBuffer::from_one_sided_memory_region`] or [`LamellarBuffer::from_vec`] to
    /// construct the destination buffer.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let dst = world.alloc_one_sided_mem_region::<usize>(5);
    /// let buf = unsafe { LamellarBuffer::from_one_sided_memory_region(dst.clone()) };
    /// array.blocking_get_into_buffer_pe(0, 0, buf);
    /// println!("PE{my_pe} PE0 data[0..5]: {:?}", unsafe { dst.as_slice() });
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn blocking_get_into_buffer_pe<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        data: LamellarBuffer<T, B>,
    ) {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::blocking_get_into_buffer_pe");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe {
            <Self as LamellarRdmaGet<T>>::blocking_get_into_buffer_pe(
                self, pe, offset, data, Sealed,
            )
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget get from PE `pe` at `offset` into the provided [`LamellarBuffer`].
    ///
    /// No completion handle is returned; use [`LocalLockArray::wait_all`] or a barrier to
    /// determine when the transfer is complete before reading from `data`.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Examples
    ///```
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let num_pes = world.num_pes();
    ///
    /// let array: LocalLockArray<usize> = LocalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let dst: Vec<usize> = vec![0usize; 5];
    /// let buf = LamellarBuffer::from_vec(&world, dst);
    /// array.get_into_buffer_unmanaged_pe(0, 0, buf);
    /// world.wait_all();
    /// world.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn get_into_buffer_unmanaged_pe<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        data: LamellarBuffer<T, B>,
    ) {
        self.array
            .reject_per_pe_call_on_sub_array("LocalLockArray::get_into_buffer_unmanaged_pe");
        // SAFETY: dispatches to the LocalLock implementation: remote array accesses use its
        // per-PE locks and checked ranges; owned inputs/destinations stay with the operation.
        unsafe {
            <Self as LamellarRdmaGet<T>>::get_into_buffer_unmanaged_pe(
                self, pe, offset, data, Sealed,
            )
        }
    }
}
impl<T: Dist> LamellarRdmaPut<T> for LocalLockArray<T> {
    unsafe fn put(&self, index: usize, data: T, _: Sealed) -> ArrayRdmaPutHandle<T> {
        let am = self.store(index, data);
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::StoreOp(am),
            spawned: false,
        }
    }
    unsafe fn put_unmanaged(&self, index: usize, data: T, _: Sealed) {
        drop(self.store(index, data).spawn());
    }
    unsafe fn put_buffer<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        index: usize,
        buf: U,
        _: Sealed,
    ) -> ArrayRdmaPutHandle<T> {
        let buf = buf.into();
        // ARR-6b / ARR-12c: check the transfer against the (sub-)array's length when it is issued, as the UnsafeArray
        // helpers do; the handler AMs never compared it with the length. An empty transfer completes at once.
        if crate::utils::checked_transfer_range(index, buf.len(), self.len(), "array put")
            .is_empty()
        {
            return ArrayRdmaPutHandle::empty(self.as_lamellar_byte_array());
        }
        let req = self.exec_am_local(InitPutBufferAm {
            array: self.clone(),
            index,
            buf,
        });
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::LocalAmPut(req),
            spawned: false,
        }
    }
    unsafe fn put_buffer_unmanaged<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        index: usize,
        buf: U,
        _: Sealed,
    ) {
        let buf = buf.into();
        // ARR-6b / ARR-12c: check the transfer against the (sub-)array's length when it is issued, as the UnsafeArray
        // helpers do; the handler AMs never compared it with the length. An empty transfer completes at once.
        if crate::utils::checked_transfer_range(index, buf.len(), self.len(), "array put")
            .is_empty()
        {
            return;
        }
        drop(self.spawn_am_local_tg(InitPutBufferAm {
            array: self.clone(),
            index,
            buf,
        }));
    }
    unsafe fn put_pe(&self, pe: usize, offset: usize, data: T, _: Sealed) -> ArrayRdmaPutHandle<T> {
        let req = self.exec_am_pe_tg(
            pe,
            LocalLockRemotePePutAm {
                array: self.clone().into(), //inner of the indices we need to place data into
                byte_start_index: offset * std::mem::size_of::<T>(),
                // SAFETY: borrows the live scalar for exactly its size while copying it.
                // Requires initialized object bytes, including padding; Dist alone does not prove this.
                data: unsafe {
                    std::slice::from_raw_parts(
                        (&raw const data).cast::<u8>(),
                        std::mem::size_of::<T>(),
                    )
                    .to_vec()
                },
            },
        );
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::RemoteAmPut(req),
            spawned: false,
        }
    }
    unsafe fn put_pe_unmanaged(&self, pe: usize, offset: usize, data: T, _: Sealed) {
        drop(self.spawn_am_pe_tg(
            pe,
            LocalLockRemotePePutAm {
                array: self.clone().into(), //inner of the indices we need to place data into
                byte_start_index: offset * std::mem::size_of::<T>(),
                // SAFETY: borrows the live scalar for exactly its size while copying it.
                // Requires initialized object bytes, including padding; Dist alone does not prove this.
                data: unsafe {
                    std::slice::from_raw_parts(
                        (&raw const data).cast::<u8>(),
                        std::mem::size_of::<T>(),
                    )
                    .to_vec()
                },
            },
        ));
    }
    unsafe fn put_pe_buffer<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        pe: usize,
        offset: usize,
        buf: U,
        _: Sealed,
    ) -> ArrayRdmaPutHandle<T> {
        let req = self.exec_am_pe_tg(
            pe,
            LocalLockRemotePePutAm {
                array: self.clone().into(), //inner of the indices we need to place data into
                byte_start_index: offset * std::mem::size_of::<T>(),
                // SAFETY: nothing writes the buffer input during this copy: a memregion input is written only through unsafe
                // memregion APIs whose contracts exclude concurrent readers such as this put, Owned/ArcVec inputs belong to the
                // operation, and the unsafe `put_*_buffer` entry points also require it (buffer inputs exclude conflicting aliases).
                // NOT fully justified: the safe `From<memregion> for LamellarBuffer` lets a safe get write a cloned region (BE-BUF2).
                data: unsafe { buf.into().to_bytes() },
            },
        );
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::RemoteAmPut(req),
            spawned: false,
        }
    }
    unsafe fn put_pe_buffer_unmanaged<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        pe: usize,
        offset: usize,
        buf: U,
        _: Sealed,
    ) {
        drop(self.spawn_am_pe_tg(
            pe,
            LocalLockRemotePePutAm {
                array: self.clone().into(), //inner of the indices we need to place data into
                byte_start_index: offset * std::mem::size_of::<T>(),
                // SAFETY: nothing writes the buffer input during this copy: a memregion input is written only through unsafe
                // memregion APIs whose contracts exclude concurrent readers such as this put, Owned/ArcVec inputs belong to the
                // operation, and the unsafe `put_*_buffer` entry points also require it (buffer inputs exclude conflicting aliases).
                // NOT fully justified: the safe `From<memregion> for LamellarBuffer` lets a safe get write a cloned region (BE-BUF2).
                data: unsafe { buf.into().to_bytes() },
            },
        ));
    }
    unsafe fn put_all(&self, offset: usize, data: T, _: Sealed) -> ArrayRdmaPutHandle<T> {
        let req = self.exec_am_all_tg(LocalLockRemotePePutAm {
            array: self.clone().into(), //inner of the indices we need to place data into
            byte_start_index: offset * std::mem::size_of::<T>(),
            // SAFETY: borrows the live scalar for exactly its size while copying it.
            // Requires initialized object bytes, including padding; Dist alone does not prove this.
            data: unsafe {
                std::slice::from_raw_parts((&raw const data).cast::<u8>(), std::mem::size_of::<T>())
                    .to_vec()
            },
        });
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::RemoteAmPutAll(req),
            spawned: false,
        }
    }
    unsafe fn put_all_unmanaged(&self, offset: usize, data: T, _: Sealed) {
        drop(self.spawn_am_all_tg(LocalLockRemotePePutAm {
            array: self.clone().into(), //inner of the indices we need to place data into
            byte_start_index: offset * std::mem::size_of::<T>(),
            // SAFETY: borrows the live scalar for exactly its size while copying it.
            // Requires initialized object bytes, including padding; Dist alone does not prove this.
            data: unsafe {
                std::slice::from_raw_parts((&raw const data).cast::<u8>(), std::mem::size_of::<T>())
                    .to_vec()
            },
        }));
    }
    unsafe fn put_all_buffer<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        offset: usize,
        buf: U,
        _: Sealed,
    ) -> ArrayRdmaPutHandle<T> {
        let req = self.exec_am_all_tg(LocalLockRemotePePutAm {
            array: self.clone().into(), //inner of the indices we need to place data into
            byte_start_index: offset * std::mem::size_of::<T>(),
            // SAFETY: nothing writes the buffer input during this copy: a memregion input is written only through unsafe
            // memregion APIs whose contracts exclude concurrent readers such as this put, Owned/ArcVec inputs belong to the
            // operation, and the unsafe `put_*_buffer` entry points also require it (buffer inputs exclude conflicting aliases).
            // NOT fully justified: the safe `From<memregion> for LamellarBuffer` lets a safe get write a cloned region (BE-BUF2).
            data: unsafe { buf.into().to_bytes() },
        });
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::RemoteAmPutAll(req),
            spawned: false,
        }
    }
    unsafe fn put_all_buffer_unmanaged<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        offset: usize,
        buf: U,
        _: Sealed,
    ) {
        drop(self.spawn_am_all_tg(LocalLockRemotePePutAm {
            array: self.clone().into(), //inner of the indices we need to place data into
            byte_start_index: offset * std::mem::size_of::<T>(),
            // SAFETY: nothing writes the buffer input during this copy: a memregion input is written only through unsafe
            // memregion APIs whose contracts exclude concurrent readers such as this put, Owned/ArcVec inputs belong to the
            // operation, and the unsafe `put_*_buffer` entry points also require it (buffer inputs exclude conflicting aliases).
            // NOT fully justified: the safe `From<memregion> for LamellarBuffer` lets a safe get write a cloned region (BE-BUF2).
            data: unsafe { buf.into().to_bytes() },
        }));
    }
}

impl<T: Dist> LamellarRdmaGet<T> for LocalLockArray<T> {
    unsafe fn get(&self, index: usize, _: Sealed) -> ArrayRdmaGetHandle<T> {
        if let Some((pe, offset)) = self.pe_and_offset_for_global_index(index) {
            let req = self.exec_am_pe_tg(
                pe,
                LocalLockGetPeAm {
                    array: self.clone().into(),
                    local_index: offset,
                },
            );
            ArrayRdmaGetHandle {
                array: self.as_lamellar_byte_array(),
                state: ArrayRdmaGetState::RemoteAmGet(req),
                spawned: false,
            }
        } else {
            panic!("index out of bounds in LamellarArray get");
        }
    }
    unsafe fn blocking_get(&self, index: usize, _: Sealed) -> T {
        // SAFETY: forwards unchanged arguments to the sibling LocalLock operation, retaining its
        // checked-range, lock, ownership and completion handling.
        unsafe { <Self as LamellarRdmaGet<T>>::get(self, index, Sealed) }.block()
    }
    unsafe fn get_buffer(
        &self,
        index: usize,
        num_elems: usize,
        _: Sealed,
    ) -> ArrayRdmaGetBufferHandle<T> {
        // ARR-6b / ARR-12c: check the transfer against the (sub-)array's length when it is issued, as the UnsafeArray
        // helpers do; the handler AMs never compared it with the length. An empty transfer completes at once.
        if crate::utils::checked_transfer_range(index, num_elems, self.len(), "array get")
            .is_empty()
        {
            return ArrayRdmaGetBufferHandle::empty(self.as_lamellar_byte_array());
        }
        let req = self.exec_am_local(LocalLockInitGetBufferAm {
            array: self.sub_array(index..index + num_elems).clone(),
            // index: index,
            // len: num_elems,
        });
        ArrayRdmaGetBufferHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetBufferState::LocalAmGet(req),
            spawned: false,
        }
    }

    unsafe fn blocking_get_buffer(&self, index: usize, num_elems: usize, _: Sealed) -> Vec<T> {
        // SAFETY: forwards unchanged arguments to the sibling LocalLock operation, retaining its
        // checked-range, lock, ownership and completion handling.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer(self, index, num_elems, Sealed) }.block()
    }
    unsafe fn get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) -> ArrayRdmaGetIntoBufferHandle<T, B> {
        // ARR-6b / ARR-12c: check the transfer against the (sub-)array's length when it is issued, as the UnsafeArray
        // helpers do; the handler AMs never compared it with the length. An empty transfer completes at once.
        if crate::utils::checked_transfer_range(index, data.len(), self.len(), "array get")
            .is_empty()
        {
            return ArrayRdmaGetIntoBufferHandle::empty(self.as_lamellar_byte_array());
        }
        let req = self.exec_am_local(LocalLockInitGetIntoBufferAm {
            array: self.sub_array(index..index + data.len()).clone(),
            // index: index,
            buf: Mutex::new(data),
        });
        ArrayRdmaGetIntoBufferHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetIntoBufferState::LocalAmGet(req),
            spawned: false,
        }
    }

    unsafe fn blocking_get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) {
        // SAFETY: forwards unchanged arguments to the sibling LocalLock operation, retaining its
        // checked-range, lock, ownership and completion handling.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed) }.block()
    }
    unsafe fn get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) {
        // SAFETY: forwards unchanged arguments to the sibling LocalLock operation, retaining its
        // checked-range, lock, ownership and completion handling.
        drop(
            unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed) }
                .spawn(),
        );
    }

    unsafe fn get_pe(&self, pe: usize, offset: usize, _: Sealed) -> ArrayRdmaGetHandle<T> {
        let req = self.exec_am_pe_tg(
            pe,
            LocalLockGetPeAm {
                array: self.clone().into(), //inner of the indices we need to place data into
                local_index: offset,
            },
        );
        ArrayRdmaGetHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetState::RemoteAmGet(req),
            spawned: false,
        }
    }
    unsafe fn blocking_get_pe(&self, pe: usize, offset: usize, _: Sealed) -> T {
        // SAFETY: forwards unchanged arguments to the sibling LocalLock operation, retaining its
        // checked-range, lock, ownership and completion handling.
        unsafe { <Self as LamellarRdmaGet<T>>::get_pe(self, pe, offset, Sealed) }.block()
    }

    unsafe fn get_buffer_pe(
        &self,
        pe: usize,
        offset: usize,
        num_elems: usize,
        _: Sealed,
    ) -> ArrayRdmaGetBufferHandle<T> {
        // SAFETY: private receive allocation; only the byte view is sent. The handle retains it
        // and waits for the remote AM to initialize all requested elements before reading it.
        let buf = unsafe {
            self.array
                .team_rt()
                .alloc_one_sided_mem_region_uninit(num_elems)
        };
        let req = self.exec_am_pe_tg(
            pe,
            LocalLockRemoteGetBufferPeAm {
                array: self.clone().into(),
                offset,
                num_elems,
                // SAFETY: byte view covers the same receive allocation without reading uninitialized T.
                buf: unsafe { buf.clone().to_base::<u8>() },
            },
        );
        ArrayRdmaGetBufferHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetBufferState::RemoteAmGet(req, buf),
            spawned: false,
        }
    }
    unsafe fn blocking_get_buffer_pe(
        &self,
        pe: usize,
        offset: usize,
        num_elems: usize,
        _: Sealed,
    ) -> Vec<T> {
        // SAFETY: forwards unchanged arguments to the sibling LocalLock operation, retaining its
        // checked-range, lock, ownership and completion handling.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer_pe(self, pe, offset, num_elems, Sealed) }
            .block()
    }

    unsafe fn get_into_buffer_pe<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) -> ArrayRdmaGetIntoBufferHandle<T, B> {
        let req = self.exec_am_pe_tg(
            pe,
            LocalLockRemoteGetIntoBufferPeAm {
                array: self.clone().into(),
                offset,
                num_elems: data.len(),
            },
        );
        ArrayRdmaGetIntoBufferHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetIntoBufferState::RemoteAmGet(data, req),
            spawned: false,
        }
    }
    unsafe fn blocking_get_into_buffer_pe<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) {
        // SAFETY: forwards unchanged arguments to the sibling LocalLock operation, retaining its
        // checked-range, lock, ownership and completion handling.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer_pe(self, pe, offset, data, Sealed) }
            .block()
    }
    unsafe fn get_into_buffer_unmanaged_pe<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) {
        // SAFETY: forwards unchanged arguments to the sibling LocalLock operation, retaining its
        // checked-range, lock, ownership and completion handling.
        drop(
            unsafe {
                <Self as LamellarRdmaGet<T>>::get_into_buffer_pe(self, pe, offset, data, Sealed)
            }
            .spawn(),
        );
    }
}

#[lamellar_impl::AmDataRT(Debug)]
struct LocalLockGetPeAm {
    array: __LocalLockByteArray, //inner of the indices we need to place data into
    local_index: usize,          //local index
}

#[lamellar_impl::rt_am]
impl LamellarAm for LocalLockGetPeAm<T> {
    async fn exec(self) -> Vec<u8> {
        let _lock = self.array.lock.read().await;
        // SAFETY: the read guard excludes writers, but permits other readers: obtain only a raw
        // pointer and a shared byte view, never a mutable slice.
        // The view covers this sub-array's local allocation; the element selection is bounds checked.
        // Object-byte validity (including padding) remains the existing transfer-layer requirement.
        let bytes = {
            // SAFETY: index 0 is in this sub-array's local allocation, as `ptr_for_local_index` requires.
            let base = unsafe { self.array.array.ptr_for_local_index(0) };
            // SAFETY: as described above this block.
            unsafe {
                std::slice::from_raw_parts(
                    base,
                    self.array.array.inner.num_elems_local() * self.array.array.inner.elem_size,
                )
            }
        };
        let elem_size = self.array.array.inner.elem_size;
        bytes[self.local_index * elem_size..(self.local_index + 1) * elem_size].to_vec()
    }
}
#[lamellar_impl::AmLocalDataRT]
pub(crate) struct LocalLockInitGetBufferAm<T: Dist> {
    array: LocalLockArray<T>, //sub array specific to the elements we need to get
                              // index: usize,             //relative to inner
                              // len: usize,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for LocalLockInitGetBufferAm<T> {
    async fn exec(self) -> Vec<T> {
        let mut reqs = vec![];
        let mut cur_index = 0;
        // SAFETY: private receive storage partitioned into disjoint per-PE shards below. Each
        // AM fills its whole shard; join_all completes every write before a typed view is read.
        let buf =
            unsafe { lamellar::team.alloc_one_sided_mem_region_uninit::<T>(self.array.len()) };
        let mut bufs = vec![];
        for pe in self.array.array.pes_for_range(0, self.array.len()) {
            let len = self.array.array.inner.num_elems_pe(pe);
            let temp_buf = buf.sub_region(cur_index..cur_index + len);

            let remote_am = LocalLockRemoteGetBufferAm {
                array: self.array.clone().into(),
                // start_index: self.index,
                // len: self.len,
                // SAFETY: same allocation and byte extent; the remote AM only writes this shard.
                buf: unsafe { temp_buf.clone().to_base::<u8>() },
            };
            bufs.push(temp_buf.clone());
            reqs.push(self.array.spawn_am_pe_tg(pe, remote_am));
            cur_index += len;
        }
        join_all(reqs).await;
        match self.array.array.inner.distribution {
            // SAFETY: join_all completed all disjoint shard writes; buf keeps the initialized
            // allocation alive and no remote writer remains.
            Distribution::Block => unsafe { buf.as_slice().to_vec() },
            Distribution::Cyclic => {
                let shards: Vec<&[T]> = bufs
                    .iter()
                    .map(|buf| {
                        // SAFETY: all shard writes completed above. Derive only a shared view of
                        // this live shard: as_slice() would first borrow the whole backing allocation
                        // mutably, conflicting with the other shard views retained in this Vec.
                        let ptr = unsafe { buf.as_ptr() }.unwrap();
                        // SAFETY: as above; `ptr..ptr + buf.len()` is this shard's live local data.
                        unsafe { std::slice::from_raw_parts(ptr, buf.len()) }
                    })
                    .collect();
                crate::array::rdma::cyclic_get::interleave(&shards, self.array.len())
            }
        }
    }
}
#[lamellar_impl::AmDataRT(Debug)]
struct LocalLockRemoteGetBufferAm {
    array: __LocalLockByteArray, //sub array specific to the elements we need to get
    // start_index: usize,
    // len: usize,
    buf: OneSidedMemoryRegion<u8>,
}

#[lamellar_impl::rt_am]
impl LamellarAm for LocalLockRemoteGetBufferAm {
    //we cant directly do a put from the array in to the data buf
    //because we need to guarantee the put operation is atomic (maybe iput would work?)
    async fn exec(self) {
        // println!("in LocalLock remotegetam {:?} {:?}",self.start_index,self.len);
        let _lock = self.array.lock.read().await;
        // let data = match self
        //     .array
        //     .array
        //     .local_elements_for_range(self.start_index, self.len)
        // {
        //     Some((elems, _indices)) => {
        //         elems.to_vec() //copy the data
        //     } //locks dropped
        //     None => vec![],
        // };
        // SAFETY: the read guard excludes writers while allowing concurrent shared reads.
        // Use a raw pointer, not local_data(), whose implementation first creates a mutable slice.
        // The length is this sub-array's local byte extent; raw object-byte validity is unchanged.
        let data = {
            // SAFETY: index 0 is in this sub-array's local allocation, as `ptr_for_local_index` requires.
            let base = unsafe { self.array.array.ptr_for_local_index(0) };
            // SAFETY: as described above this block.
            unsafe {
                std::slice::from_raw_parts(
                    base,
                    self.array.array.inner.num_elems_local() * self.array.array.inner.elem_size,
                )
            }
        };

        // SAFETY: non-owning source stays alive under the read guard until the awaited put completes.
        let data_comm_slice = unsafe { CommSlice::<u8>::from_raw_parts(data.as_ptr(), data.len()) };
        // SAFETY: requester retains the exact-size destination shard until this AM completes;
        // source bytes and the array read guard remain live across completion.
        unsafe {
            RTMemoryRegionRDMA::put_buffer(&self.buf, self.buf.orig_pe(), 0, data_comm_slice)
        }
        .await;
    }
}

#[lamellar_impl::AmLocalDataRT]
struct LocalLockInitGetIntoBufferAm<T: Dist, B: AsLamellarBuffer<T>> {
    array: LocalLockArray<T>, //sub array specific to the elements we need to get
    // index: usize,             //relative to inner
    buf: Mutex<LamellarBuffer<T, B>>,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static, B: AsLamellarBuffer<T>> LamellarAm for LocalLockInitGetIntoBufferAm<T, B> {
    async fn exec(self) {
        let mut reqs = vec![];
        let mut buf = self.buf.lock().split_off(0);
        for pe in self.array.array.pes_for_range(0, buf.len()) {
            // println!("pe {:?}",pe);
            let remote_am = LocalLockRemoteGetIntoBufferAm {
                array: self.array.clone().into(),
                // start_index: self.index,
                // len: buf.len(),
            };
            reqs.push(self.array.spawn_am_pe_tg(pe, remote_am));
        }

        match self.array.array.inner.distribution {
            Distribution::Block => {
                let mut cur_index = 0;

                let buf_slice = buf.as_mut_slice();
                // SAFETY: buf owns this destination range; the byte view covers exactly its
                // initialized elements, with no other access until the AM completes. Object-byte
                // validity, including padding, remains a transfer-layer requirement.
                let buf_u8_slice = unsafe {
                    std::slice::from_raw_parts_mut(
                        buf_slice.as_mut_ptr().cast::<u8>(),
                        std::mem::size_of_val(buf_slice),
                    )
                };
                for req in reqs.drain(..) {
                    let data = req.await;
                    buf_u8_slice[cur_index..(cur_index + data.len())].copy_from_slice(&data);
                    cur_index += data.len();
                }
            }
            Distribution::Cyclic => {
                let buf_slice = buf.as_mut_slice();
                let num_pes = reqs.len();
                for (start_index, req) in reqs.drain(..).enumerate() {
                    let data = req.await;
                    let data_aligned =
                        (data.as_ptr() as usize).is_multiple_of(std::mem::align_of::<T>());
                    if data_aligned {
                        // SAFETY: alignment was checked above; the completed AM returned whole
                        // T object representations from its read-locked local segment. data keeps
                        // the bytes live. This relies on the existing raw-byte representation contract.
                        let data_t_slice = unsafe {
                            std::slice::from_raw_parts(
                                data.as_ptr().cast::<T>(),
                                data.len() / std::mem::size_of::<T>(),
                            )
                        };
                        for (i, val) in data_t_slice.iter().enumerate() {
                            buf_slice[start_index + i * num_pes] = *val;
                        }
                    } else {
                        let data_t_ptr = data.as_ptr().cast::<T>().cast_mut();
                        for i in 0..(data.len() / std::mem::size_of::<T>()) {
                            // SAFETY: `i` is below the number of whole `T` elements in `data`, so the offset stays inside the reply.
                            let src = unsafe { data_t_ptr.add(i) };
                            buf_slice[start_index + i * num_pes] =
                                // SAFETY: `src` is inside the reply (above), and its bytes are object bytes of a `T` element read on
                                // the remote PE; the read is unaligned because the reply is a byte buffer.
                                unsafe { std::ptr::read_unaligned(src) };
                        }
                    }
                }
            }
        }
    }
}

#[lamellar_impl::AmDataRT(Debug)]
struct LocalLockRemoteGetIntoBufferAm {
    array: __LocalLockByteArray, //sub array specific to the elements we need to get
                                 // start_index: usize,
                                 // len: usize,
}

#[lamellar_impl::rt_am]
impl LamellarAm for LocalLockRemoteGetIntoBufferAm {
    //we cant directly do a put from the array in to the data buf
    //because we need to guarantee the put operation is atomic (maybe iput would work?)
    async fn exec(self) -> Vec<u8> {
        // println!("in LocalLock remotegetam {:?} {:?}",self.start_index,self.len);
        let _lock = self.array.lock.read().await;
        // unsafe {
        //     match self
        //         .array
        //         .array
        //         .local_elements_for_range(self.start_index, self.len)
        //     {
        //         Some((elems, indices)) => {
        //             elems.to_vec() //copy the data
        //         } //locks dropped
        //         None => vec![],
        //     }
        // }
        // SAFETY: only a shared view is formed under the read guard, which excludes writers.
        // local_data() would manufacture an overlapping mutable slice for concurrent readers.
        // The view is bounded to this sub-array; object-byte/padding validity is not changed here.
        let base = unsafe { self.array.array.ptr_for_local_index(0) };
        // SAFETY: as above; `base` is the start of this sub-array's local bytes.
        unsafe {
            std::slice::from_raw_parts(
                base,
                self.array.array.inner.num_elems_local() * self.array.array.inner.elem_size,
            )
        }
        .to_vec()
    }
}

#[lamellar_impl::AmDataRT(Debug)]
struct LocalLockRemoteGetBufferPeAm {
    array: __LocalLockByteArray, //Not a sub array specific to the elements we need to get
    offset: usize,
    num_elems: usize,
    buf: OneSidedMemoryRegion<u8>,
}

#[lamellar_impl::rt_am]
impl LamellarAm for LocalLockRemoteGetBufferPeAm {
    async fn exec(self) {
        crate::array::rdma::pe_bounds::assert_local_range(
            self.offset,
            self.num_elems,
            self.array.array.inner.num_elems_local(),
        );
        let _lock = self.array.lock.read().await;
        // SAFETY: assert_local_range checked this sub-array-local extent before any pointer
        // arithmetic; the read guard excludes writers until the response/transfer is complete.
        let local_ptr = unsafe { self.array.array.ptr_for_local_index(self.offset) };
        // SAFETY: the checked element range lies within the live local allocation and the
        // read guard permits shared reads. Object-byte validity is the existing requirement.
        let data = unsafe {
            std::slice::from_raw_parts(
                local_ptr.cast_const(),
                self.num_elems * self.array.array.inner.elem_size,
            )
            // .to_vec()
        };

        // SAFETY: non-owning view of the checked source; source and read guard outlive the put.
        let data_comm_slice = unsafe { CommSlice::<u8>::from_raw_parts(data.as_ptr(), data.len()) };
        // SAFETY: the requester retains its exact-size receive buffer until this AM returns;
        // awaiting completion keeps the source protected by the read guard throughout.
        unsafe {
            RTMemoryRegionRDMA::put_buffer(&self.buf, self.buf.orig_pe(), 0, data_comm_slice)
        }
        .await;
    }
}
#[lamellar_impl::AmDataRT(Debug)]
struct LocalLockRemoteGetIntoBufferPeAm {
    array: __LocalLockByteArray, //Not a sub array specific to the elements we need to get
    offset: usize,
    num_elems: usize,
}

#[lamellar_impl::rt_am]
impl LamellarAm for LocalLockRemoteGetIntoBufferPeAm {
    async fn exec(self) -> Vec<u8> {
        crate::array::rdma::pe_bounds::assert_local_range(
            self.offset,
            self.num_elems,
            self.array.array.inner.num_elems_local(),
        );
        let _lock = self.array.lock.read().await;
        // SAFETY: assert_local_range checked this sub-array-local extent before any pointer
        // arithmetic; the read guard excludes writers until the response/transfer is complete.
        let local_ptr = unsafe { self.array.array.ptr_for_local_index(self.offset) };
        // SAFETY: the checked range is within the live allocation; copying completes while
        // the read guard is held. Raw object-byte/padding validity is still required.
        unsafe {
            std::slice::from_raw_parts(
                local_ptr.cast_const(),
                self.num_elems * self.array.array.inner.elem_size,
            )
            .to_vec()
        }
    }
}
#[lamellar_impl::AmLocalDataRT]
struct InitPutBufferAm<T: Dist> {
    array: LocalLockArray<T>, //inner of the indices we need to place data into
    index: usize,             //relative to inner
    buf: MemregionRdmaInputInner<T>,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for InitPutBufferAm<T> {
    async fn exec(self) {
        // let u8_buf = self.buf.clone().to_base::<u8>();
        let mut reqs = vec![];
        match self.array.array.inner.distribution {
            Distribution::Block => {
                let mut cur_index = 0;
                for pe in self.array.array.pes_for_range(self.index, self.buf.len()) {
                    if let Some(len) = self.array.array.num_elements_on_pe_for_range(
                        pe,
                        self.index,
                        self.buf.len(),
                    ) {
                        // let u8_buf_len = len * std::mem::size_of::<T>();
                        // println!("pe {:?} index: {:?} len {:?} buflen {:?} putting {:?}",pe,self.index,len, self.buf.len(),&u8_buf.as_slice().unwrap()[cur_index..(cur_index+u8_buf_len)]);
                        let remote_am = LocalLockRemotePutAm {
                            array: self.array.clone().into(), //inner of the indices we need to place data into
                            start_index: self.index,
                            len: self.buf.len(),
                            // SAFETY: `self.buf` is the input of the `put_buffer*` that launched this AM, and nothing writes it before that
                            // put completes (handle or `wait_all`), which this copy precedes: memregion inputs are written only through unsafe
                            // APIs that exclude concurrent readers, Owned/ArcVec inputs belong to the put, and the unsafe entry points require it.
                            // NOT fully justified: the safe `From<memregion> for LamellarBuffer` lets a safe get write a cloned region (BE-BUF2).
                            data: unsafe {
                                self.buf.sub_region(cur_index..(cur_index + len)).to_bytes()
                            },
                        };
                        reqs.push(self.array.spawn_am_pe_tg(pe, remote_am));
                        cur_index += len;
                    } else {
                        panic!("this should not be possible");
                    }
                }
            }
            Distribution::Cyclic => {
                let num_pes = ArrayExecAm::team_rt(&self.array).num_pes();
                let mut pe_u8_vecs: HashMap<usize, Vec<u8>> = HashMap::new();
                // SAFETY: as for the Block copy above, `self.buf` is not written until the launching put completes, which
                // outlasts this AM and so `buf_slice`.
                let buf_slice = unsafe { self.buf.as_slice() };
                for pe in self.array.array.pes_for_range(self.index, self.buf.len()) {
                    if let Some(len) = self.array.array.num_elements_on_pe_for_range(
                        pe,
                        self.index,
                        self.buf.len(),
                    ) {
                        // println!("len {:?} buf len {:?} ",len,self.buf.len());
                        let u8_vec = vec![0u8; len * std::mem::size_of::<T>()];
                        pe_u8_vecs.insert(pe, u8_vec);
                    }
                }
                for (buf_index, index) in (self.index..(self.index + self.buf.len())).enumerate() {
                    let pe = match self.array.array.pe_for_dist_index(index) {
                        Some(pe) => pe % num_pes,
                        None => panic!(
                            "Index: {index} is out of bounds for array of length: {:?}",
                            self.array.array.inner.size
                        ),
                    };
                    // println!("pe {:?} tslice index {:?} buf_index {:?}",pe,buf_index/num_pes,buf_index);
                    // the staging buffers are bytes: never form a `T` reference over them
                    crate::array::rdma::cyclic_put::write_slot(
                        pe_u8_vecs.get_mut(&pe).unwrap(),
                        buf_index / num_pes,
                        buf_slice[buf_index],
                    );
                }
                for (pe, vec) in pe_u8_vecs.drain() {
                    // println!("pe {:?} vec {:?}",pe,vec);
                    let remote_am = LocalLockRemotePutAm {
                        array: self.array.clone().into(), //inner of the indices we need to place data into
                        start_index: self.index,
                        len: self.buf.len(),
                        data: vec,
                    };
                    reqs.push(self.array.spawn_am_pe_tg(pe, remote_am));
                }
            }
        }
        for req in reqs.drain(..) {
            req.await;
        }
        // println!("done local put");
    }
}

#[lamellar_impl::AmDataRT(Debug)]
struct LocalLockRemotePutAm {
    array: __LocalLockByteArray, //inner of the indices we need to place data into
    start_index: usize,
    len: usize,
    #[serde(with = "serde_bytes")]
    data: Vec<u8>,
}

#[lamellar_impl::rt_am]
impl LamellarAm for LocalLockRemotePutAm {
    async fn exec(self) {
        let _lock = self.array.lock.write().await;
        // println!("got write lock");
        // SAFETY: the helper checks the global range and returns this PE's portion;
        // the write guard excludes all competing array accesses for the full copy.
        match unsafe {
            self.array
                .array
                .local_elements_for_range(self.start_index, self.len)
        } {
            Some((elems, _)) => {
                // println!("elems: {:?}",elems);
                // The requester stages exactly this PE's share of the range; a mismatch means a bug on the sending
                // side (or a corrupt message) and must not become a read past the end of `data` (review finding ARR-13).
                assert_eq!(
                    self.data.len(),
                    elems.len(),
                    "put handler received {} bytes for {} destination bytes (start {}, len {})",
                    self.data.len(),
                    elems.len(),
                    self.start_index,
                    self.len
                );
                // SAFETY: the private request carries this PE's portion of the range in its own Vec, disjoint from
                // elems, and of the same length (asserted above). Both stay live under the write guard. The existing
                // object-byte/padding representation requirement is unchanged.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self.data.as_ptr(),
                        elems.as_mut_ptr(),
                        elems.len(),
                    )
                }
            }
            None => {}
        }

        // println!("done remote put dropping write lock");
    }
}

#[lamellar_impl::AmDataRT(Debug)]
struct LocalLockRemotePePutAm {
    array: __LocalLockByteArray, //inner of the indices we need to place data into
    byte_start_index: usize,
    #[serde(with = "serde_bytes")]
    data: Vec<u8>,
}

#[lamellar_impl::rt_am]
impl LamellarAm for LocalLockRemotePePutAm {
    async fn exec(self) {
        let _lock = self.array.lock.write().await;
        let dst_ptr = self
            .array
            .array
            .local_bytes_ptr(self.byte_start_index, self.data.len());
        // SAFETY: the write lock is held, so nothing else on this PE accesses the local data; `dst_ptr` is
        // bounds-checked by `local_bytes_ptr` for `self.data.len()` bytes; source and destination are distinct.
        unsafe { std::ptr::copy_nonoverlapping(self.data.as_ptr(), dst_ptr, self.data.len()) };
    }
}
