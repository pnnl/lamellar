#![deny(unsafe_op_in_unsafe_fn)]

use crate::array::generic_atomic::*;
use crate::array::private::{ArrayExecAm, LamellarArrayPrivate};
use crate::array::rdma::private::{LamellarRdmaGet, LamellarRdmaPut, Sealed};
use crate::array::*;
use crate::memregion::{
    AsLamellarBuffer, Dist, LamellarBuffer, MemregionRdmaInput, MemregionRdmaInputInner,
};
use futures_util::future::join_all;
use parking_lot::Mutex;

impl<T: Dist> GenericAtomicArray<T> {
    #[doc(alias("One-sided", "onesided"))]
    /// Performs an atomic put of a single element into the array at the given global `index`.
    ///
    /// Uses an Active Message to the target PE to atomically store the element under a
    /// per-element lock. The element is written to whichever PE owns that index according to
    /// the array's [`Distribution`].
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///
    ///     // PE 0 atomically writes its PE index into every element
    ///     if my_pe == 0 {
    ///         for i in 0..array.len() {
    ///             array.put(i, my_pe).block();
    ///         }
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    pub fn put(&self, index: usize, data: T) -> ArrayRdmaPutHandle<T> {
        // SAFETY: no caller obligation is needed: the value is passed by value, the sealed implementation maps the
        // global index through the array's distribution and panics if it is out of bounds, and the element is
        // accessed with this variant's atomic discipline.
        unsafe { <Self as LamellarRdmaPut<T>>::put(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget atomic put of a single element at the given global `index`.
    ///
    /// No completion handle is returned; use [`GenericAtomicArray::wait_all`] or a barrier to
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///
    ///     if my_pe == 0 {
    ///         for i in 0..array.len() {
    ///             array.put_unmanaged(i, my_pe);
    ///         }
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    pub fn put_unmanaged(&self, index: usize, data: T) {
        // SAFETY: no caller obligation is needed: the value is passed by value, the sealed implementation maps the
        // global index through the array's distribution and panics if it is out of bounds, and the element is
        // accessed with this variant's atomic discipline.
        unsafe { <Self as LamellarRdmaPut<T>>::put_unmanaged(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a put of a buffer into the array starting at global `index`.
    ///
    /// Each element is written atomically under a per-element lock on the target PE, but the
    /// buffer as a whole is not written atomically. The runtime distributes writes across PEs
    /// according to the array's [`Distribution`].
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic — concurrent readers may observe
    /// a partially-written state. The index range `index..index+buf.len()` must be within bounds
    /// of the global array.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     let src = world.alloc_one_sided_mem_region::<usize>(10);
    ///     unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    ///     if my_pe == 0 {
    ///         unsafe { array.put_buffer(0, &src).block(); }
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    pub unsafe fn put_buffer<U: Into<MemregionRdmaInput<T>>>(
        &self,
        index: usize,
        buf: U,
    ) -> ArrayRdmaPutHandle<T> {
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe { <Self as LamellarRdmaPut<T>>::put_buffer(self, index, buf.into(), Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget put of a buffer starting at global `index`.
    ///
    /// No completion handle is returned; use [`GenericAtomicArray::wait_all`] or a barrier to
    /// ensure all transfers complete.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. The index range
    /// `index..index+buf.len()` must be within bounds of the global array.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     let src = world.alloc_one_sided_mem_region::<usize>(10);
    ///     unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    ///     if my_pe == 0 {
    ///         unsafe { array.put_buffer_unmanaged(0, &src); }
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    pub unsafe fn put_buffer_unmanaged<U: Into<MemregionRdmaInput<T>>>(
        &self,
        index: usize,
        buf: U,
    ) {
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe {
            <Self as LamellarRdmaPut<T>>::put_buffer_unmanaged(self, index, buf.into(), Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs an atomic put of a single element directly to PE `pe` at `offset` within that
    /// PE's local segment of the array.
    ///
    /// Uses an Active Message to atomically store the element under a per-element lock on the
    /// target PE. Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///
    ///     // PE 0 atomically writes 42 into PE 1's local offset 0
    ///     if my_pe == 0 && num_pes > 1 {
    ///         array.put_pe(1, 0, 42).block();
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_pe(&self, pe: usize, offset: usize, data: T) -> ArrayRdmaPutHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::put_pe");
        // SAFETY: no caller obligation is needed: the value is passed by value and the remote handler stores it under the
        // per-element lock through bounds-checked indexing of that PE's local data (an out-of-range offset panics there).
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget atomic put of a single element directly to PE `pe` at `offset`.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///
    ///     if my_pe == 0 && num_pes > 1 {
    ///         array.put_pe_unmanaged(1, 0, 42);
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_pe_unmanaged(&self, pe: usize, offset: usize, data: T) {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::put_pe_unmanaged");
        // SAFETY: no caller obligation is needed: the value is passed by value and the remote handler stores it under the
        // per-element lock through bounds-checked indexing of that PE's local data (an out-of-range offset panics there).
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe_unmanaged(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a put of a buffer directly to PE `pe` starting at `offset` within that PE's
    /// local segment of the array.
    ///
    /// Each element is written atomically, but the buffer as a whole is not collectively atomic.
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. `pe` must be a valid PE index
    /// and `offset..offset+buf.len()` must be within bounds of that PE's local memory region.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     let src = world.alloc_one_sided_mem_region::<usize>(5);
    ///     unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    ///     if my_pe == 0 && num_pes > 1 {
    ///         unsafe { array.put_pe_buffer(1, 0, &src).block(); }
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn put_pe_buffer<U: Into<MemregionRdmaInput<T>>>(
        &self,
        pe: usize,
        offset: usize,
        buf: U,
    ) -> ArrayRdmaPutHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::put_pe_buffer");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe_buffer(self, pe, offset, buf.into(), Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget put of a buffer directly to PE `pe` at `offset`.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. `pe` must be a valid PE index
    /// and `offset..offset+buf.len()` must be within bounds of that PE's local memory region.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     let src = world.alloc_one_sided_mem_region::<usize>(5);
    ///     unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    ///     if my_pe == 0 && num_pes > 1 {
    ///         unsafe { array.put_pe_buffer_unmanaged(1, 0, &src); }
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn put_pe_buffer_unmanaged<U: Into<MemregionRdmaInput<T>>>(
        &self,
        pe: usize,
        offset: usize,
        buf: U,
    ) {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::put_pe_buffer_unmanaged");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe {
            <Self as LamellarRdmaPut<T>>::put_pe_buffer_unmanaged(
                self,
                pe,
                offset,
                buf.into(),
                Sealed,
            )
        };
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Broadcasts an atomic put of a single element to all PEs at `offset` within each PE's
    /// local segment of the array.
    ///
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///
    ///     // PE 0 atomically writes 42 into offset 0 on every PE's local segment
    ///     if my_pe == 0 {
    ///         array.put_all(0, 42).block();
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_all(&self, offset: usize, data: T) -> ArrayRdmaPutHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::put_all");
        // SAFETY: no caller obligation is needed: the value is passed by value and the remote handler stores it under the
        // per-element lock through bounds-checked indexing of that PE's local data (an out-of-range offset panics there).
        unsafe { <Self as LamellarRdmaPut<T>>::put_all(self, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Fire-and-forget broadcast of an atomic put of a single element to all PEs at `offset`.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///
    ///     if my_pe == 0 {
    ///         array.put_all_unmanaged(0, 42);
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_all_unmanaged(&self, offset: usize, data: T) {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::put_all_unmanaged");
        // SAFETY: no caller obligation is needed: the value is passed by value and the remote handler stores it under the
        // per-element lock through bounds-checked indexing of that PE's local data (an out-of-range offset panics there).
        unsafe { <Self as LamellarRdmaPut<T>>::put_all_unmanaged(self, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Broadcasts a buffer to all PEs starting at `offset` within each PE's local segment of the array.
    ///
    /// Each element is written atomically, but the buffer as a whole is not collectively atomic.
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. `offset..offset+buf.len()` must
    /// be within bounds of every PE's local memory region.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     let src = world.alloc_one_sided_mem_region::<usize>(5);
    ///     unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    ///     if my_pe == 0 {
    ///         unsafe { array.put_all_buffer(0, &src).block(); }
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn put_all_buffer<U: Into<MemregionRdmaInput<T>>>(
        &self,
        offset: usize,
        buf: U,
    ) -> ArrayRdmaPutHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::put_all_buffer");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe { <Self as LamellarRdmaPut<T>>::put_all_buffer(self, offset, buf.into(), Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Fire-and-forget broadcast of a buffer to all PEs starting at `offset`.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. `offset..offset+buf.len()` must
    /// be within bounds of every PE's local memory region.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     let src = world.alloc_one_sided_mem_region::<usize>(5);
    ///     unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    ///     if my_pe == 0 {
    ///         unsafe { array.put_all_buffer_unmanaged(0, &src); }
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn put_all_buffer_unmanaged<U: Into<MemregionRdmaInput<T>>>(
        &self,
        offset: usize,
        buf: U,
    ) {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::put_all_buffer_unmanaged");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe {
            <Self as LamellarRdmaPut<T>>::put_all_buffer_unmanaged(self, offset, buf.into(), Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs an atomic get of a single element at the given global `index`.
    ///
    /// Uses an Active Message to atomically read the element under a per-element lock on the
    /// target PE. Returns an [`ArrayRdmaGetHandle`] that resolves to `T` when `spawn()`ed or
    /// `block()`ed.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     // Every PE atomically reads the element owned by PE 0
    ///     let val = array.get(0).block();
    ///     println!("PE{my_pe} got array[0] = {val}");
    /// }
    ///```
    pub fn get(&self, index: usize) -> ArrayRdmaGetHandle<T> {
        // SAFETY: no caller obligation is needed: the value is passed by value, the sealed implementation maps the
        // global index through the array's distribution and panics if it is out of bounds, and the element is
        // accessed with this variant's atomic discipline.
        unsafe { <Self as LamellarRdmaGet<T>>::get(self, index, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs an atomic get of a single element at the given global `index`,
    /// blocking the calling thread until the transfer completes.
    ///
    /// Uses an Active Message to atomically read the element under a per-element lock on the
    /// target PE.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     let val = array.blocking_get(0);
    ///     println!("PE{my_pe} got array[0] = {val}");
    /// }
    ///```
    pub fn blocking_get(&self, index: usize) -> T {
        // SAFETY: no caller obligation is needed: the value is passed by value, the sealed implementation maps the
        // global index through the array's distribution and panics if it is out of bounds, and the element is
        // accessed with this variant's atomic discipline.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get(self, index, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of `num_elems` elements starting at global `index`.
    ///
    /// Each element is read atomically, but the snapshot as a whole is not collectively atomic.
    /// The runtime handles cross-PE distribution automatically. Returns an
    /// [`ArrayRdmaGetBufferHandle`] that resolves to `Vec<T>` when `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic — the snapshot may contain
    /// elements read at different points in time. The range `index..index+num_elems` must be
    /// within bounds of the global array.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     let data = unsafe { array.get_buffer(0, 10).block() };
    ///     println!("PE{my_pe} first 10 elements: {:?}", data);
    /// }
    ///```
    pub unsafe fn get_buffer(&self, index: usize, num_elems: usize) -> ArrayRdmaGetBufferHandle<T> {
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer(self, index, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of `num_elems` elements starting at global `index`, blocking
    /// the calling thread until the transfer completes.
    ///
    /// Each element is read atomically, but the snapshot as a whole is not collectively atomic.
    /// The runtime handles cross-PE distribution automatically.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic — the snapshot may contain
    /// elements read at different points in time. The range `index..index+num_elems` must be
    /// within bounds of the global array.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     let data = unsafe { array.blocking_get_buffer(0, 10) };
    ///     println!("PE{my_pe} first 10 elements: {:?}", data);
    /// }
    ///```
    pub unsafe fn blocking_get_buffer(&self, index: usize, num_elems: usize) -> Vec<T> {
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get_buffer(self, index, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of elements starting at global `index` into the provided pre-allocated
    /// [`LamellarBuffer`].
    ///
    /// Each element is read atomically, but the snapshot as a whole is not collectively atomic.
    /// The number of elements transferred equals `data.len()`. Returns an
    /// [`ArrayRdmaGetIntoBufferHandle`] that must be `spawn()`ed or `block()`ed.
    /// Use [`LamellarBuffer::from_vec`] to wrap an owned `Vec` as the destination buffer.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. The range
    /// `index..index+data.len()` must be within bounds of the global array and `data` must be
    /// large enough to hold all results.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     let dst: Vec<usize> = vec![0usize; 10];
    ///     let mut buf = LamellarBuffer::from_vec(&world, dst);
    ///     let handle = buf.split_off(0);
    ///     unsafe { array.get_into_buffer(0, handle).block() };
    ///     let result = buf.try_unwrap().expect("no other references exist");
    ///     println!("PE{my_pe} first 10 elements: {:?}", result);
    /// }
    ///```
    pub unsafe fn get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) -> ArrayRdmaGetIntoBufferHandle<T, B> {
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of elements starting at global `index` into the provided
    /// pre-allocated [`LamellarBuffer`], blocking the calling thread until the transfer completes.
    ///
    /// Each element is read atomically, but the snapshot as a whole is not collectively atomic.
    /// The number of elements transferred equals `data.len()`.
    /// Use [`LamellarBuffer::from_vec`] to wrap an owned `Vec` as the destination buffer.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. The range
    /// `index..index+data.len()` must be within bounds of the global array and `data` must be
    /// large enough to hold all results.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     let dst: Vec<usize> = vec![0usize; 10];
    ///     let buf = LamellarBuffer::from_vec(&world, dst);
    ///     unsafe { array.blocking_get_into_buffer(0, buf); }
    /// }
    ///```
    pub unsafe fn blocking_get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) {
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get_into_buffer(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget get into the provided [`LamellarBuffer`].
    ///
    /// No completion handle is returned; use [`GenericAtomicArray::wait_all`] or a barrier to
    /// determine when the transfer is complete before reading from `data`.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. The range
    /// `index..index+data.len()` must be within bounds of the global array. `data` must remain
    /// valid until the transfer completes.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     let dst: Vec<usize> = vec![0usize; 10];
    ///     let buf = LamellarBuffer::from_vec(&world, dst);
    ///     unsafe { array.get_into_buffer_unmanaged(0, buf); }
    ///     world.wait_all();
    ///     world.barrier();
    /// }
    ///```
    pub unsafe fn get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) {
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe {
            <Self as LamellarRdmaGet<T>>::get_into_buffer_unmanaged(self, index, data, Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs an atomic get of a single element directly from PE `pe` at `offset` within that
    /// PE's local segment of the array.
    ///
    /// Uses an Active Message to atomically read the element under a per-element lock on the
    /// target PE. Returns an [`ArrayRdmaGetHandle`] that resolves to `T` when `spawn()`ed or
    /// `block()`ed.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     // Atomically read PE 0's first local element directly
    ///     let val = array.get_pe(0, 0).block();
    ///     println!("PE{my_pe} read PE0[0] = {val}");
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn get_pe(&self, pe: usize, offset: usize) -> ArrayRdmaGetHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::get_pe");
        // SAFETY: no caller obligation is needed: the remote handler reads the element under its per-element lock through
        // bounds-checked indexing of that PE's local data (an out-of-range offset panics there).
        unsafe { <Self as LamellarRdmaGet<T>>::get_pe(self, pe, offset, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs an atomic get of a single element directly from PE `pe` at
    /// `offset`, blocking the calling thread until the transfer completes.
    ///
    /// Uses an Active Message to atomically read the element under a per-element lock on the
    /// target PE.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     let val = array.blocking_get_pe(0, 0);
    ///     println!("PE{my_pe} read PE0[0] = {val}");
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn blocking_get_pe(&self, pe: usize, offset: usize) -> T {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::blocking_get_pe");
        // SAFETY: no caller obligation is needed: the remote handler reads the element under its per-element lock through
        // bounds-checked indexing of that PE's local data (an out-of-range offset panics there).
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get_pe(self, pe, offset, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of `num_elems` elements from PE `pe` starting at `offset`.
    ///
    /// Each element is read atomically under a per-element lock. Returns an
    /// [`ArrayRdmaGetBufferHandle`] that resolves to `Vec<T>` when `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. `pe` must be a valid PE index
    /// and `offset..offset+num_elems` must be within bounds of that PE's local memory region.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     // Fetch 5 elements starting at PE 0's local offset 0
    ///     let data = unsafe { array.get_buffer_pe(0, 0, 5).block() };
    ///     println!("PE{my_pe} PE0 data[0..5]: {:?}", data);
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn get_buffer_pe(
        &self,
        pe: usize,
        offset: usize,
        num_elems: usize,
    ) -> ArrayRdmaGetBufferHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::get_buffer_pe");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer_pe(self, pe, offset, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of `num_elems` elements from PE `pe` starting at `offset`,
    /// blocking the calling thread until the transfer completes.
    ///
    /// Each element is read atomically under a per-element lock.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. `pe` must be a valid PE index
    /// and `offset..offset+num_elems` must be within bounds of that PE's local memory region.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     let data = unsafe { array.blocking_get_buffer_pe(0, 0, 5) };
    ///     println!("PE{my_pe} PE0 data[0..5]: {:?}", data);
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn blocking_get_buffer_pe(
        &self,
        pe: usize,
        offset: usize,
        num_elems: usize,
    ) -> Vec<T> {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::blocking_get_buffer_pe");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe {
            <Self as LamellarRdmaGet<T>>::blocking_get_buffer_pe(
                self, pe, offset, num_elems, Sealed,
            )
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get from PE `pe` at `offset` into the provided pre-allocated [`LamellarBuffer`].
    ///
    /// Each element is read atomically, but the snapshot as a whole is not collectively atomic.
    /// The number of elements transferred equals `data.len()`. Returns an
    /// [`ArrayRdmaGetIntoBufferHandle`] that must be `spawn()`ed or `block()`ed.
    /// Use [`LamellarBuffer::from_one_sided_memory_region`] or [`LamellarBuffer::from_vec`] to
    /// construct the destination buffer.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. `pe` must be a valid PE index
    /// and `offset..offset+data.len()` must be within bounds of that PE's local memory region.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     let dst = world.alloc_one_sided_mem_region::<usize>(5);
    ///     let buf = unsafe { LamellarBuffer::from_one_sided_memory_region(dst.clone()) };
    ///     unsafe { array.get_into_buffer_pe(0, 0, buf).block(); }
    ///     println!("PE{my_pe} PE0 data[0..5]: {:?}", unsafe { dst.as_slice() });
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn get_into_buffer_pe<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        data: LamellarBuffer<T, B>,
    ) -> ArrayRdmaGetIntoBufferHandle<T, B> {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::get_into_buffer_pe");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer_pe(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get from PE `pe` at `offset` into the provided pre-allocated
    /// [`LamellarBuffer`], blocking the calling thread until the transfer completes.
    ///
    /// Each element is read atomically, but the snapshot as a whole is not collectively atomic.
    /// The number of elements transferred equals `data.len()`.
    /// Use [`LamellarBuffer::from_one_sided_memory_region`] or [`LamellarBuffer::from_vec`] to
    /// construct the destination buffer.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. `pe` must be a valid PE index
    /// and `offset..offset+data.len()` must be within bounds of that PE's local memory region.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     let dst = world.alloc_one_sided_mem_region::<usize>(5);
    ///     let buf = unsafe { LamellarBuffer::from_one_sided_memory_region(dst.clone()) };
    ///     unsafe { array.blocking_get_into_buffer_pe(0, 0, buf); }
    ///     println!("PE{my_pe} PE0 data[0..5]: {:?}", unsafe { dst.as_slice() });
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn blocking_get_into_buffer_pe<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        data: LamellarBuffer<T, B>,
    ) {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::blocking_get_into_buffer_pe");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe {
            <Self as LamellarRdmaGet<T>>::blocking_get_into_buffer_pe(
                self, pe, offset, data, Sealed,
            )
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget get from PE `pe` at `offset` into the provided [`LamellarBuffer`].
    ///
    /// No completion handle is returned; use [`GenericAtomicArray::wait_all`] or a barrier to
    /// determine when the transfer is complete before reading from `data`.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. `pe` must be a valid PE index
    /// and `offset..offset+data.len()` must be within bounds of that PE's local memory region.
    /// `data` must remain valid until the transfer completes.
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::GenericAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
    ///     let dst: Vec<usize> = vec![0usize; 5];
    ///     let buf = LamellarBuffer::from_vec(&world, dst);
    ///     unsafe { array.get_into_buffer_unmanaged_pe(0, 0, buf); }
    ///     world.wait_all();
    ///     world.barrier();
    /// }
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn get_into_buffer_unmanaged_pe<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        data: LamellarBuffer<T, B>,
    ) {
        self.array
            .reject_per_pe_call_on_sub_array("GenericAtomicArray::get_into_buffer_unmanaged_pe");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe {
            <Self as LamellarRdmaGet<T>>::get_into_buffer_unmanaged_pe(
                self, pe, offset, data, Sealed,
            )
        }
    }
}

// The RDMA trait impls and the active messages are shared with NativeAtomicArray and NetworkAtomicArray; see
// array/rdma/atomic_rdma.rs. The element access, under the per-element locks, is below.
crate::array::rdma::atomic_rdma::atomic_array_rdma_traits!(
    GenericAtomicArray,
    init_put: InitPutBufferAm,
    remote_pe_put: GenericAtomicRemotePePutAm,
    get_pe: GenericAtomicGetPeAm,
    init_get: GenericAtomicInitGetBufferAm,
    init_get_into: GenericAtomicInitGetIntoBufferAm,
    remote_get_pe: GenericAtomicRemoteGetBufferPeAm,
    remote_get_into_pe: GenericAtomicRemoteGetIntoBufferPeAm,
);
crate::array::rdma::atomic_rdma::atomic_array_rdma_remote_ams!(
    __GenericAtomicByteArray,
    get_pe: GenericAtomicGetPeAm,
    remote_put: GenericAtomicRemotePutAm,
    remote_pe_put: GenericAtomicRemotePePutAm,
);
crate::array::rdma::atomic_rdma::atomic_array_rdma_get_ams!(
    GenericAtomicArray,
    __GenericAtomicByteArray,
    init_get: GenericAtomicInitGetBufferAm,
    remote_get: GenericAtomicRemoteGetBufferAm,
    remote_get_pe: GenericAtomicRemoteGetBufferPeAm,
    init_get_into: GenericAtomicInitGetIntoBufferAm,
    remote_get_into: GenericAtomicRemoteGetIntoBufferAm,
    remote_get_into_pe: GenericAtomicRemoteGetIntoBufferPeAm,
);
crate::array::rdma::atomic_rdma::atomic_array_rdma_init_put_am!(
    GenericAtomicArray,
    init_put: InitPutBufferAm,
    remote_put: GenericAtomicRemotePutAm,
);

/// The element access the shared RDMA active messages use (see array/rdma/atomic_rdma.rs): each element is read or
/// written as plain bytes while its per-element lock is held. The locks are blocking mutexes, so every method
/// releases them before it returns: a task suspended while holding one would block every other task that wants the
/// element, and with few workers there would be none left to resume the holder.
impl __GenericAtomicByteArray {
    /// Takes the per-element locks of these local indices (`local_elements_for_range`'s `indices`).
    fn lock_local_indices(
        &self,
        indices: impl IntoIterator<Item = usize>,
    ) -> Vec<parking_lot::MutexGuard<'_, ()>> {
        let mut locks = Vec::new();
        for i in indices {
            //for simplicity lets lock all the indicies we are concerned about
            let full_i = self
                .array
                .inner
                .pe_full_offset_for_local_index(self.array.inner.data.my_pe, i)
                .expect("invalid local index");
            locks.push(self.locks[full_i].lock());
        }
        locks
    }

    pub(crate) fn rdma_load_one(&self, local_index: usize) -> Vec<u8> {
        let _lock = self.lock_index(local_index);
        let elem_size = self.array.inner.elem_size;
        // Only this element's bytes: other handlers may be writing other elements under their own locks, so no
        // reference to the rest of the local data is formed (`local_bytes_ptr` bounds-checks the range).
        let elem = self
            .array
            .local_bytes_ptr(local_index * elem_size, elem_size);
        // SAFETY: `elem` points to `elem_size` bytes inside this PE's local data, and the element's lock is held.
        unsafe { std::slice::from_raw_parts(elem, elem_size) }.to_vec()
    }

    pub(crate) fn rdma_load_range(&self, start_index: usize, len: usize) -> Vec<u8> {
        // SAFETY: `local_elements_for_range` panics if the requested range is outside the array, so the returned bytes
        // are this PE's elements of that range. Other tasks may access the same elements concurrently; they are only
        // read or written under the per-element locks taken below.
        match unsafe { self.array.local_elements_for_range(start_index, len) } {
            Some((elems, indices)) => {
                let _locks = self.lock_local_indices(indices);
                elems.to_vec() //copy the data
            } //locks dropped
            None => vec![],
        }
    }

    pub(crate) fn rdma_load_pe(&self, offset: usize, num_elems: usize) -> Vec<u8> {
        // The requester-supplied range is relative to this (sub)array's local elements on this PE; bound it by
        // that extent, not by the parent array's local segment, before taking any element lock.
        crate::array::rdma::pe_bounds::assert_local_range(
            offset,
            num_elems,
            self.array.inner.num_elems_local(),
        );
        let mut locks = Vec::new();
        let full_offset = self
            .array
            .inner
            .pe_full_offset_for_local_index(self.array.inner.data.my_pe, offset)
            .expect("invalid local index");
        for i in full_offset..full_offset + num_elems {
            locks.push(self.locks[i].lock());
        }
        // SAFETY: the assert above guarantees `offset..offset + num_elems` lies inside this (sub)array's local
        // elements, so this is a pointer to the first requested element inside the local data.
        let local_ptr = unsafe { self.array.ptr_for_local_index(offset) };
        // SAFETY: the range was asserted to lie inside this (sub)array's local elements and the per-element locks
        // for exactly those elements are held, so the bytes read here are the requested elements' storage.
        unsafe {
            std::slice::from_raw_parts(
                local_ptr.cast_const(),
                num_elems * self.array.inner.elem_size,
            )
        }
        .to_vec()
    } //locks dropped

    pub(crate) fn rdma_store_range(&self, start_index: usize, len: usize, data: &[u8]) {
        // SAFETY: `local_elements_for_range` panics if the requested range is outside the array, so the returned bytes
        // are this PE's elements of that range. Other tasks may access the same elements concurrently; they are only
        // read or written under the per-element locks taken below.
        let local = unsafe { self.array.local_elements_for_range(start_index, len) };
        if let Some((elems, indices)) = local {
            let _locks = self.lock_local_indices(indices);
            // The requester stages exactly this PE's share of the range; a mismatch means a bug on the sending
            // side (or a corrupt message) and must not become a read past the end of `data` (review finding ARR-13).
            assert_eq!(
                data.len(),
                elems.len(),
                "put handler received {} bytes for {} destination bytes (start {}, len {})",
                data.len(),
                elems.len(),
                start_index,
                len
            );
            // SAFETY: the per-element locks for the destination elements are held; `elems` is this PE's part of the
            // range and `data` is the same number of bytes (asserted above), so the copy stays within both buffers.
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), elems.as_mut_ptr(), elems.len()) }
        }
    }

    pub(crate) fn rdma_store_pe(&self, start_index: usize, data: &[u8]) {
        let elem_size = self.array.inner.elem_size;
        let byte_start_index = start_index * elem_size;
        let dst_ptr = self.array.local_bytes_ptr(byte_start_index, data.len());
        let src_ptr = data.as_ptr();
        let mut locks = Vec::new();
        for i in self.pe_lock_range(start_index, data.len() / elem_size) {
            locks.push(self.locks[i].lock());
        }
        // SAFETY: the per-element locks are held, and `dst_ptr` is bounds-checked by `local_bytes_ptr` for exactly
        // `data.len()` bytes of the local data; source and destination are distinct allocations.
        unsafe { std::ptr::copy_nonoverlapping(src_ptr, dst_ptr, data.len()) };
    }

    /// Lock-table indices for `num_elems` local elements starting at `offset`, where `offset` is relative to
    /// this (sub)array's local elements on this PE.
    ///
    /// The lock table has one entry per local element of the full array, so the start is mapped with
    /// `pe_full_offset_for_local_index`, the same mapping the per-PE get handlers and `lock_index` use; a
    /// (sub)array's local elements are contiguous, so the range follows from the mapped start.
    pub(crate) fn pe_lock_range(&self, offset: usize, num_elems: usize) -> std::ops::Range<usize> {
        if num_elems == 0 {
            return 0..0;
        }
        let start = self
            .array
            .inner
            .pe_full_offset_for_local_index(self.array.inner.data.my_pe, offset)
            .expect("invalid local index");
        start..(start + num_elems)
    }
}
