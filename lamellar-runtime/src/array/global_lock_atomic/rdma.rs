#![deny(unsafe_op_in_unsafe_fn)]

// Public safe operations delegate to owned local AMs; those AMs acquire the shared GlobalRwDarc
// read/write guard before using the UnsafeArray and retain it across lower-transfer completion.
// A wrapper call alone does not hold a lock. Subarray index mapping, per-PE region coordinates,
// buffer ownership and existing unmanaged contracts remain unchanged. The raw-byte/padding and
// allocation-provenance assumptions below UnsafeArray are inherited, not proved by this lint.
// The known partial-subarray collective offset issue is outside this RDMA forwarding cleanup.
use parking_lot::Mutex;

use crate::{
    ActiveMessaging,
    array::{
        ArrayRdmaGetBufferHandle, ArrayRdmaGetBufferState, ArrayRdmaGetHandle,
        ArrayRdmaGetIntoBufferHandle, ArrayRdmaGetIntoBufferState, ArrayRdmaGetState,
        ArrayRdmaPutHandle, ArrayRdmaPutState,
        global_lock_atomic::GlobalLockArray,
        private::{ArrayExecAm, LamellarArrayPrivate},
        rdma::private::{LamellarRdmaGet, LamellarRdmaPut, Sealed},
    },
    memregion::{
        AsLamellarBuffer, Dist, LamellarBuffer, MemregionRdmaInput, MemregionRdmaInputInner,
    },
};
impl<T: Dist> GlobalLockArray<T> {
    #[doc(alias("One-sided", "onesided"))]
    /// Performs a put of a single element into the array at the given global `index`.
    ///
    /// Acquires the global write lock on the affected PE before transferring data, ensuring
    /// exclusive access to the entire PE's local segment for the duration of the write.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes, Distribution::Block).block();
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
        // SAFETY: the owned local AM acquires the global write guard and retains its input and
        // backing across the existing awaited transfer; this wrapper does not access memory directly.
        unsafe { <Self as LamellarRdmaPut<T>>::put(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget put of a single element at the given global `index`.
    ///
    /// No completion handle is returned; use [`GlobalLockArray::wait_all`] or a barrier to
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes, Distribution::Block).block();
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
        // SAFETY: the existing spawned local AM owns the value/array and holds its global write
        // guard across the lower transfer; unmanaged launch and completion semantics are unchanged.
        unsafe { <Self as LamellarRdmaPut<T>>::put_unmanaged(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a put of a buffer into the array starting at global `index`.
    ///
    /// Acquires the global write lock on each target PE before writing to its local segment.
    /// The runtime distributes writes across PEs according to the array's [`Distribution`][crate::array::Distribution].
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
        // SAFETY: the local AM retains the input and acquires the global write guard before the
        // existing index-mapped write, awaiting completion before releasing the guard.
        unsafe { <Self as LamellarRdmaPut<T>>::put_buffer(self, index, buf.into(), Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget put of a buffer starting at global `index`.
    ///
    /// No completion handle is returned; use [`GlobalLockArray::wait_all`] or a barrier to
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
        // SAFETY: the existing local task owns its input/array and acquires the global write
        // guard around the awaited transfer; no unmanaged behavior is changed here.
        unsafe {
            <Self as LamellarRdmaPut<T>>::put_buffer_unmanaged(self, index, buf.into(), Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a put of a single element directly to PE `pe` at `offset` within that PE's
    /// local segment of the array.
    ///
    /// Acquires the global write lock on PE `pe` before the transfer.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::put_pe");
        // SAFETY: the guard above preserves whole-array coordinates; the owned local AM then
        // holds the global write guard across the lower per-PE write.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::put_pe_unmanaged");
        // SAFETY: whole-array per-PE coordinates pass unchanged to the existing owned task,
        // which acquires the write guard and waits its lower transfer before releasing it.
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe_unmanaged(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a put of a buffer directly to PE `pe` starting at `offset` within that PE's
    /// local segment of the array.
    ///
    /// Acquires the global write lock on PE `pe` for the duration of the transfer.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::put_pe_buffer");
        // SAFETY: after the public whole-array check, the local AM owns the input and retains
        // its global write guard while the existing per-PE buffer transfer completes.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::put_pe_buffer_unmanaged");
        // SAFETY: the existing spawned task owns the input and takes the global write guard
        // before transferring; public coordinates and unmanaged completion semantics are preserved.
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
    /// Acquires the global write lock on each target PE before writing.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::put_all");
        // SAFETY: only whole-array handles pass the guard; the local AM holds the global write
        // guard and owns the value while awaiting the existing lower put-all operation.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::put_all_unmanaged");
        // SAFETY: the existing owned local task takes the global write guard before put-all
        // and retains it through lower completion; the guard and unmanaged behavior are unchanged.
        unsafe { <Self as LamellarRdmaPut<T>>::put_all_unmanaged(self, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Broadcasts a buffer to all PEs starting at `offset` within each PE's local segment of
    /// the array.
    ///
    /// Acquires the global write lock on each target PE before writing.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::put_all_buffer");
        // SAFETY: the guarded whole-array call creates an input-owning AM, which holds the
        // global write guard while all existing buffer writes complete.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::put_all_buffer_unmanaged");
        // SAFETY: the existing local task retains the input and awaits lower writes while
        // holding its global write guard; this only documents the unchanged delegation.
        unsafe {
            <Self as LamellarRdmaPut<T>>::put_all_buffer_unmanaged(self, offset, buf.into(), Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of a single element at the given global `index`.
    ///
    /// Acquires the global read lock on the affected PE, allowing concurrent reads but excluding
    /// writes for the duration of the transfer. Returns an [`ArrayRdmaGetHandle`] that resolves
    /// to `T` when `spawn()`ed or `block()`ed.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let val = array.get(0).block();
    /// println!("PE{my_pe} got array[0] = {val}");
    ///```
    pub fn get(&self, index: usize) -> ArrayRdmaGetHandle<T> {
        // SAFETY: the local AM retains the array and acquires its global read guard across the
        // lower mapped receive; the returned handle owns the AM/result, not an unguarded reference.
        unsafe { <Self as LamellarRdmaGet<T>>::get(self, index, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of a single element at the given global `index`, blocking
    /// the calling thread until the transfer completes.
    ///
    /// Acquires the global read lock on the affected PE, allowing concurrent reads but excluding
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let val = array.blocking_get(0);
    /// println!("PE{my_pe} got array[0] = {val}");
    ///```
    pub fn blocking_get(&self, index: usize) -> T {
        // SAFETY: the same owned local read AM holds the global read guard until its lower
        // receive finishes; this wrapper waits that existing completion path.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get(self, index, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of `num_elems` elements starting at global `index`.
    ///
    /// Acquires the global read lock on each target PE for its portion of the transfer. Returns
    /// an [`ArrayRdmaGetBufferHandle`] that resolves to `Vec<T>` when `spawn()`ed or `block()`ed.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let data = array.get_buffer(0, 10).block();
    /// println!("PE{my_pe} first 10 elements: {:?}", data);
    ///```
    pub fn get_buffer(&self, index: usize, num_elems: usize) -> ArrayRdmaGetBufferHandle<T> {
        // SAFETY: the AM keeps a global read guard and the source alive across all lower
        // receives; existing Block/Cyclic window mapping and owned result assembly are delegated.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer(self, index, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of `num_elems` elements starting at global `index`, blocking
    /// the calling thread until the transfer completes.
    ///
    /// Acquires the global read lock on each target PE for its portion of the transfer.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// array.dist_iter_mut().enumerate().for_each(|(i, elem)| *elem = i).block();
    /// array.barrier();
    ///
    /// let data = array.blocking_get_buffer(0, 10);
    /// println!("PE{my_pe} first 10 elements: {:?}", data);
    ///```
    pub fn blocking_get_buffer(&self, index: usize, num_elems: usize) -> Vec<T> {
        // SAFETY: the owned local AM holds the global read guard while the lower receive
        // request completes, and returns an owned Vec rather than borrowing unprotected backing.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
        // SAFETY: the consumed destination token moves into the local AM; that AM holds the
        // global read guard until the existing lower receive completes, with buffer contracts intact.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
        // SAFETY: the local read AM owns the destination token and holds its global guard
        // through the lower receive; this blocks on that existing guarded completion.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get_into_buffer(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget get into the provided [`LamellarBuffer`].
    ///
    /// No completion handle is returned; use [`GlobalLockArray::wait_all`] or a barrier to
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
        // SAFETY: preserve the existing owned, globally guarded local-AM delegation and
        // caller-managed destination completion/access semantics; no unmanaged behavior changes.
        unsafe {
            <Self as LamellarRdmaGet<T>>::get_into_buffer_unmanaged(self, index, data, Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of a single element directly from PE `pe` at `offset` within that PE's
    /// local segment of the array.
    ///
    /// Acquires the global read lock on PE `pe` for the duration of the transfer.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::get_pe");
        // SAFETY: after the whole-array guard, the owned local AM holds a global read guard
        // across the existing region-relative scalar read and retains the result/backing.
        unsafe { <Self as LamellarRdmaGet<T>>::get_pe(self, pe, offset, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of a single element directly from PE `pe` at `offset`,
    /// blocking the calling thread until the transfer completes.
    ///
    /// Acquires the global read lock on PE `pe` for the duration of the transfer.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::blocking_get_pe");
        // SAFETY: the whole-array guard precedes the existing read AM; its global read guard
        // and source ownership remain live until the lower scalar receive completes.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get_pe(self, pe, offset, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of `num_elems` elements from PE `pe` starting at `offset`.
    ///
    /// Acquires the global read lock on PE `pe` for the duration of the transfer. Returns an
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::get_buffer_pe");
        // SAFETY: the public guard preserves whole-array coordinates; the local AM holds its
        // global read guard through the lower owned receive, with existing bounds handling.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer_pe(self, pe, offset, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of `num_elems` elements from PE `pe` starting at `offset`,
    /// blocking the calling thread until the transfer completes.
    ///
    /// Acquires the global read lock on PE `pe` for the duration of the transfer.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::blocking_get_buffer_pe");
        // SAFETY: the owned local read AM retains the global guard while waiting for the
        // lower per-PE receive; the public guard has already checked whole-array capability.
        unsafe {
            <Self as LamellarRdmaGet<T>>::blocking_get_buffer_pe(
                self, pe, offset, num_elems, Sealed,
            )
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get from PE `pe` at `offset` into the provided pre-allocated [`LamellarBuffer`].
    ///
    /// Acquires the global read lock on PE `pe` for the duration of the transfer. The number of
    /// elements transferred equals `data.len()`. Returns an [`ArrayRdmaGetIntoBufferHandle`] that
    /// must be `spawn()`ed or `block()`ed.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::get_into_buffer_pe");
        // SAFETY: the whole-array call moves the destination token into a local AM, which
        // retains it and a global read guard across the existing lower receive.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer_pe(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get from PE `pe` at `offset` into the provided pre-allocated
    /// [`LamellarBuffer`], blocking the calling thread until the transfer completes.
    ///
    /// Acquires the global read lock on PE `pe` for the duration of the transfer. The number of
    /// elements transferred equals `data.len()`.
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::blocking_get_into_buffer_pe");
        // SAFETY: the local AM retains destination/source ownership and its global read
        // guard until lower completion; this waits the unchanged whole-array per-PE path.
        unsafe {
            <Self as LamellarRdmaGet<T>>::blocking_get_into_buffer_pe(
                self, pe, offset, data, Sealed,
            )
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget get from PE `pe` at `offset` into the provided [`LamellarBuffer`].
    ///
    /// No completion handle is returned; use [`GlobalLockArray::wait_all`] or a barrier to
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
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, num_pes * 10, Distribution::Block).block();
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
            .reject_per_pe_call_on_sub_array("GlobalLockArray::get_into_buffer_unmanaged_pe");
        // SAFETY: preserve the existing globally guarded local-AM path, whole-array check
        // and caller-managed completion/access contracts without altering unmanaged behavior.
        unsafe {
            <Self as LamellarRdmaGet<T>>::get_into_buffer_unmanaged_pe(
                self, pe, offset, data, Sealed,
            )
        }
    }
}
impl<T: Dist> LamellarRdmaPut<T> for GlobalLockArray<T> {
    unsafe fn put(&self, index: usize, data: T, _: Sealed) -> ArrayRdmaPutHandle<T> {
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            // SAFETY: preserve the existing checked index mapping and pass its region offset
            // to the sibling sealed operation, whose owned local AM takes the global write guard.
            unsafe {
                <Self as crate::array::rdma::private::LamellarRdmaPut<T>>::put_pe(
                    self,
                    pe,
                    offset,
                    data,
                    crate::array::rdma::private::Sealed,
                )
            }
        } else {
            panic!("index out of bounds");
        }
    }
    unsafe fn put_unmanaged(&self, index: usize, data: T, _: Sealed) {
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            // SAFETY: the existing index mapping supplies the same region offset and value
            // to the owned write-locked AM; its existing spawned completion is unchanged.
            drop(
                unsafe {
                    <Self as crate::array::rdma::private::LamellarRdmaPut<T>>::put_pe(
                        self,
                        pe,
                        offset,
                        data,
                        crate::array::rdma::private::Sealed,
                    )
                }
                .spawn(),
            );
        } else {
            panic!("index out of bounds");
        }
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
        if crate::utils::checked_transfer_range(
            index,
            buf.len(),
            crate::array::LamellarArray::len(self),
            "array put",
        )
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
        if crate::utils::checked_transfer_range(
            index,
            buf.len(),
            crate::array::LamellarArray::len(self),
            "array put",
        )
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
        let req = self.exec_am_local_tg(InitPePutAm {
            array: self.clone(),
            offset,
            pe,
            val: data,
        });
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::LocalAmPut(req),
            spawned: false,
        }
    }
    unsafe fn put_pe_unmanaged(&self, pe: usize, offset: usize, data: T, _: Sealed) {
        drop(self.spawn_am_local_tg(InitPePutAm {
            array: self.clone(),
            offset,
            pe,
            val: data,
        }));
    }
    unsafe fn put_pe_buffer<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        pe: usize,
        offset: usize,
        buf: U,
        _: Sealed,
    ) -> ArrayRdmaPutHandle<T> {
        let req = self.exec_am_local_tg(InitPePutBufferAm {
            array: self.clone(),
            offset,
            pe,
            buf: buf.into(),
        });
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::LocalAmPut(req),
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
        drop(self.spawn_am_local_tg(InitPePutBufferAm {
            array: self.clone(),
            offset,
            pe,
            buf: buf.into(),
        }));
    }
    unsafe fn put_all(&self, offset: usize, data: T, _: Sealed) -> ArrayRdmaPutHandle<T> {
        let req = self.exec_am_local_tg(InitPutAllAm {
            array: self.clone(),
            offset,
            val: data,
        });
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::LocalAmPut(req),
            spawned: false,
        }
    }
    unsafe fn put_all_unmanaged(&self, offset: usize, data: T, _: Sealed) {
        drop(self.spawn_am_local_tg(InitPutAllAm {
            array: self.clone(),
            offset,
            val: data,
        }));
    }
    unsafe fn put_all_buffer<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        offset: usize,
        buf: U,
        _: Sealed,
    ) -> ArrayRdmaPutHandle<T> {
        let req = self.exec_am_local_tg(InitPutAllBufferAm {
            array: self.clone(),
            offset,
            buf: buf.into(),
        });
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::LocalAmPut(req),
            spawned: false,
        }
    }
    unsafe fn put_all_buffer_unmanaged<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        offset: usize,
        buf: U,
        _: Sealed,
    ) {
        drop(self.spawn_am_local_tg(InitPutAllBufferAm {
            array: self.clone(),
            offset,
            buf: buf.into(),
        }));
    }
}

impl<T: Dist> LamellarRdmaGet<T> for GlobalLockArray<T> {
    unsafe fn get(&self, index: usize, _: Sealed) -> ArrayRdmaGetHandle<T> {
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let req = self.exec_am_local_tg(InitGetPeAm {
                array: self.clone(),
                offset,
                pe,
            });
            ArrayRdmaGetHandle {
                array: self.as_lamellar_byte_array(),
                state: ArrayRdmaGetState::LocalAmGet(req),
                spawned: false,
            }
        } else {
            panic!("index out of bounds");
        }
    }
    unsafe fn blocking_get(&self, index: usize, _: Sealed) -> T {
        // SAFETY: the sibling creates the same owned read-locked AM; only that unsafe
        // delegation is enclosed, with blocking completion and all scopes unchanged.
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
        if crate::utils::checked_transfer_range(
            index,
            num_elems,
            crate::array::LamellarArray::len(self),
            "array get",
        )
        .is_empty()
        {
            return ArrayRdmaGetBufferHandle::empty(self.as_lamellar_byte_array());
        }
        let req = self.exec_am_local_tg(InitGetBufferAm {
            array: self.clone(),
            index,
            len: num_elems,
        });
        ArrayRdmaGetBufferHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetBufferState::LocalAmGet(req),
            spawned: false,
        }
    }

    unsafe fn blocking_get_buffer(&self, index: usize, num_elems: usize, _: Sealed) -> Vec<T> {
        // SAFETY: the sibling owns its AM/result and holds the global read guard across
        // the lower receives; this preserves its existing index mapping and completion.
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
        if crate::utils::checked_transfer_range(
            index,
            data.len(),
            crate::array::LamellarArray::len(self),
            "array get",
        )
        .is_empty()
        {
            return ArrayRdmaGetIntoBufferHandle::empty(self.as_lamellar_byte_array());
        }
        let req = self.exec_am_local_tg(InitGetIntoBufferAm {
            array: self.clone(),
            index,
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
        // SAFETY: ownership of the destination token passes to the same guarded local AM;
        // the lower receive completes before its global read guard and this blocking call end.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed) }.block()
    }
    unsafe fn get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) {
        // SAFETY: the existing owned local AM carries the destination and global read guard;
        // keep its existing spawned unmanaged completion/access behavior unchanged.
        drop(
            unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed) }
                .spawn(),
        );
    }

    unsafe fn get_pe(&self, pe: usize, offset: usize, _: Sealed) -> ArrayRdmaGetHandle<T> {
        let req = self.exec_am_local_tg(InitGetPeAm {
            array: self.clone(),
            offset,
            pe,
        });
        ArrayRdmaGetHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetState::LocalAmGet(req),
            spawned: false,
        }
    }

    unsafe fn blocking_get_pe(&self, pe: usize, offset: usize, _: Sealed) -> T {
        // SAFETY: forward original region-relative coordinates to the sibling's owned AM;
        // it holds the global read guard until this blocking scalar receive completes.
        unsafe { <Self as LamellarRdmaGet<T>>::get_pe(self, pe, offset, Sealed) }.block()
    }
    unsafe fn get_buffer_pe(
        &self,
        pe: usize,
        offset: usize,
        num_elems: usize,
        _: Sealed,
    ) -> ArrayRdmaGetBufferHandle<T> {
        let req = self.exec_am_local_tg(InitGetBufferPeAm {
            array: self.clone(),
            offset,
            pe,
            len: num_elems,
        });
        ArrayRdmaGetBufferHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetBufferState::LocalAmGet(req),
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
        // SAFETY: the sibling retains source/result ownership under the global read guard;
        // the region-relative coordinates and blocking completion are unchanged.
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
        let req = self.exec_am_local_tg(InitGetIntoBufferPeAm {
            array: self.clone(),
            offset,
            pe,
            buf: Mutex::new(data),
        });
        ArrayRdmaGetIntoBufferHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetIntoBufferState::LocalAmGet(req),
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
        // SAFETY: the sibling consumes the buffer token and its local AM holds the global
        // read guard through the existing receive; no addressing/completion scope changes.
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
        // SAFETY: preserve the existing local-AM launch carrying the buffer and global read
        // guard, including its unmanaged caller-completion contract and region-relative offset.
        drop(
            unsafe {
                <Self as LamellarRdmaGet<T>>::get_into_buffer_pe(self, pe, offset, data, Sealed)
            }
            .spawn(),
        );
    }
}

#[lamellar_impl::AmLocalDataRT]
struct InitGetPeAm<T: Dist> {
    array: GlobalLockArray<T>,
    offset: usize,
    pe: usize,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for InitGetPeAm<T> {
    async fn exec(self) -> T {
        let _global_lock = self.array.read_lock().await;
        // SAFETY: the global read guard remains live across this awaited region-relative
        // read; the AM retains backing ownership while the lower request owns the scalar result.
        unsafe {
            <crate::UnsafeArray<T> as crate::array::rdma::private::LamellarRdmaGet<T>>::get_pe(
                &self.array.array,
                self.pe,
                self.offset,
                crate::array::rdma::private::Sealed,
            )
            .await
        }
    }
}

#[lamellar_impl::AmLocalDataRT]
struct InitGetBufferAm<T: Dist> {
    array: GlobalLockArray<T>,
    index: usize,
    len: usize,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for InitGetBufferAm<T> {
    async fn exec(self) -> Vec<T> {
        let _global_lock = self.array.read_lock().await;
        // SAFETY: the global read guard protects the immutable source until every lower
        // receive completes; the existing index mapping and owned Vec result path are unchanged.
        unsafe { self.array.array.get_buffer(self.index, self.len).await }
    }
}

#[lamellar_impl::AmLocalDataRT]
struct InitGetBufferPeAm<T: Dist> {
    array: GlobalLockArray<T>,
    offset: usize,
    pe: usize,
    len: usize,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for InitGetBufferPeAm<T> {
    async fn exec(self) -> Vec<T> {
        let _global_lock = self.array.read_lock().await;
        // SAFETY: the global read guard spans the awaited receive; backing ownership and
        // the original region-relative offset remain live and unchanged throughout.
        unsafe {
            <crate::UnsafeArray<T> as crate::array::rdma::private::LamellarRdmaGet<T>>::get_buffer_pe(&self.array.array, self.pe, self.offset, self.len, crate::array::rdma::private::Sealed)
                .await
        }
    }
}

#[lamellar_impl::AmLocalDataRT]
struct InitGetIntoBufferAm<T: Dist, B: AsLamellarBuffer<T>> {
    array: GlobalLockArray<T>,
    index: usize,
    buf: Mutex<LamellarBuffer<T, B>>,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static, B: AsLamellarBuffer<T>> LamellarAm for InitGetIntoBufferAm<T, B> {
    async fn exec(self) {
        let _global_lock = self.array.read_lock().await;
        let buf = self.buf.lock().split_off(0);
        // SAFETY: the temporary buffer mutex guard has dropped; its disjoint token is moved
        // into the lower receive while the global read guard and source AM remain live.
        unsafe {
            self.array.array.get_into_buffer(self.index, buf).await;
        }
    }
}

#[lamellar_impl::AmLocalDataRT]
struct InitGetIntoBufferPeAm<T: Dist, B: AsLamellarBuffer<T>> {
    array: GlobalLockArray<T>,
    offset: usize,
    pe: usize,
    buf: Mutex<LamellarBuffer<T, B>>,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static, B: AsLamellarBuffer<T>> LamellarAm for InitGetIntoBufferPeAm<T, B> {
    async fn exec(self) {
        let _global_lock = self.array.read_lock().await;
        let buf = self.buf.lock().split_off(0);
        // SAFETY: the destination token is transferred after releasing its buffer mutex;
        // the global read guard spans lower completion with the same region-relative offset.
        unsafe {
            <crate::UnsafeArray<T> as crate::array::rdma::private::LamellarRdmaGet<T>>::get_into_buffer_pe(&self.array.array, self.pe, self.offset, buf, crate::array::rdma::private::Sealed)
                .await;
        }
    }
}

#[lamellar_impl::AmLocalDataRT]
struct InitPutBufferAm<T: Dist> {
    array: GlobalLockArray<T>,
    index: usize,
    buf: MemregionRdmaInputInner<T>,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for InitPutBufferAm<T> {
    async fn exec(self) {
        let _global_lock = self.array.write_lock().await;
        // SAFETY: the AM retains its input and the global write guard across the awaited
        // transfer, excluding array readers/writers while existing distribution mapping is used.
        unsafe {
            <crate::UnsafeArray<T> as LamellarRdmaPut<T>>::put_buffer(
                &self.array.array,
                self.index,
                self.buf.clone(),
                Sealed,
            )
            .await;
        }
    }
}

#[lamellar_impl::AmLocalDataRT]
struct InitPePutAm<T: Dist> {
    array: GlobalLockArray<T>,
    offset: usize,
    pe: usize,
    val: T,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for InitPePutAm<T> {
    async fn exec(self) {
        let _global_lock = self.array.write_lock().await;
        // SAFETY: the global write guard is held until the scalar write completes, with
        // the AM owning its value/array and the original region-relative coordinates unchanged.
        unsafe {
            <crate::UnsafeArray<T> as crate::array::rdma::private::LamellarRdmaPut<T>>::put_pe(
                &self.array.array,
                self.pe,
                self.offset,
                self.val,
                crate::array::rdma::private::Sealed,
            )
            .await;
        }
    }
}

#[lamellar_impl::AmLocalDataRT]
struct InitPutAllAm<T: Dist> {
    array: GlobalLockArray<T>,
    offset: usize,
    val: T,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for InitPutAllAm<T> {
    async fn exec(self) {
        let _global_lock = self.array.write_lock().await;
        // SAFETY: the global write guard and AM-owned scalar/backing are live until the
        // existing lower put-all completes; no unguarded references are exposed here.
        unsafe {
            <crate::UnsafeArray<T> as crate::array::rdma::private::LamellarRdmaPut<T>>::put_all(
                &self.array.array,
                self.offset,
                self.val,
                crate::array::rdma::private::Sealed,
            )
            .await;
        }
    }
}

#[lamellar_impl::AmLocalDataRT]
struct InitPePutBufferAm<T: Dist> {
    array: GlobalLockArray<T>,
    offset: usize,
    pe: usize,
    buf: MemregionRdmaInputInner<T>,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for InitPePutBufferAm<T> {
    async fn exec(self) {
        let _global_lock = self.array.write_lock().await;
        // SAFETY: the AM-owned source buffer and global write guard outlive the awaited
        // lower transfer; cloning/input layout and original per-PE coordinates are preserved.
        unsafe {
            <crate::UnsafeArray<T> as LamellarRdmaPut<T>>::put_pe_buffer(
                &self.array.array,
                self.pe,
                self.offset,
                self.buf.clone(),
                Sealed,
            )
            .await;
        }
    }
}

#[lamellar_impl::AmLocalDataRT]
struct InitPutAllBufferAm<T: Dist> {
    array: GlobalLockArray<T>,
    offset: usize,
    buf: MemregionRdmaInputInner<T>,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for InitPutAllBufferAm<T> {
    async fn exec(self) {
        let _global_lock = self.array.write_lock().await;
        // SAFETY: the global write guard and retained input buffer span completion of every
        // lower put-all request; this preserves the existing serialization/access contracts.
        unsafe {
            <crate::UnsafeArray<T> as LamellarRdmaPut<T>>::put_all_buffer(
                &self.array.array,
                self.offset,
                self.buf.clone(),
                Sealed,
            )
            .await;
        }
    }
}
