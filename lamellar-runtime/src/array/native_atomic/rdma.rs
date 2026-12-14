#![deny(unsafe_op_in_unsafe_fn)]

use futures_util::future::join_all;
use parking_lot::Mutex;

use crate::array::native_atomic::*;
use crate::array::private::{ArrayExecAm, LamellarArrayPrivate};
use crate::array::rdma::private::{LamellarRdmaGet, LamellarRdmaPut, Sealed};
use crate::array::*;
use crate::memregion::{
    AsLamellarBuffer, Dist, LamellarBuffer, MemregionRdmaInput, MemregionRdmaInputInner,
};

impl<T: Dist> NativeAtomicArray<T> {
    #[doc(alias("One-sided", "onesided"))]
    /// Performs an atomic put of a single element into the array at the given global `index`.
    ///
    /// Uses a native hardware atomic store on the target PE. The element is written to whichever
    /// PE owns that index according to the array's [`Distribution`].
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
    ///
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
    /// No completion handle is returned; use [`NativeAtomicArray::wait_all`] or a barrier to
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
    /// Each element is written using a native hardware atomic store on the target PE, but the
    /// buffer as a whole is not collectively atomic. The runtime distributes writes across PEs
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
    /// No completion handle is returned; use [`NativeAtomicArray::wait_all`] or a barrier to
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
    /// Uses a native hardware atomic store on the target PE.
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Panics
    /// Panics on the remote PE if this is a sub-array and `pe` owns no elements within the
    /// sub-array's range (e.g. `offset` falls outside `pe`'s local segment of the sub-array).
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
    ///
    ///     if my_pe == 0 && num_pes > 1 {
    ///         array.put_pe(1, 0, 42).block();
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    ///
    /// # Panics on sub-arrays
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_pe(&self, pe: usize, offset: usize, data: T) -> ArrayRdmaPutHandle<T> {
        self.array
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::put_pe");
        // SAFETY: no caller obligation is needed: the value is passed by value and the remote handler stores it through
        // bounds-checked slice indexing of that PE's local data (an out-of-range offset panics there).
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget atomic put of a single element directly to PE `pe` at `offset`.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Panics
    /// Panics on the remote PE if this is a sub-array and `pe` owns no elements within the
    /// sub-array's range (e.g. `offset` falls outside `pe`'s local segment of the sub-array).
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
    ///
    ///     if my_pe == 0 && num_pes > 1 {
    ///         array.put_pe_unmanaged(1, 0, 42);
    ///     }
    ///     array.wait_all();
    ///     array.barrier();
    /// }
    ///```
    ///
    /// # Panics on sub-arrays
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub fn put_pe_unmanaged(&self, pe: usize, offset: usize, data: T) {
        self.array
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::put_pe_unmanaged");
        // SAFETY: no caller obligation is needed: the value is passed by value and the remote handler stores it through
        // bounds-checked slice indexing of that PE's local data (an out-of-range offset panics there).
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe_unmanaged(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a put of a buffer directly to PE `pe` starting at `offset` within that PE's
    /// local segment of the array.
    ///
    /// Each element is written using a native hardware atomic store, but the buffer as a whole
    /// is not collectively atomic.
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. `pe` must be a valid PE index
    /// and `offset..offset+buf.len()` must be within bounds of that PE's local memory region.
    ///
    /// # One-sided Operation
    /// The calling PE initiates the remote transfer.
    ///
    /// # Panics
    /// Panics on the remote PE if this is a sub-array and `pe` owns no elements within the
    /// sub-array's range (e.g. `offset..offset+buf.len()` falls outside `pe`'s local segment of
    /// the sub-array).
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
    /// # Panics on sub-arrays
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::put_pe_buffer");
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
    /// # Panics
    /// Panics on the remote PE if this is a sub-array and `pe` owns no elements within the
    /// sub-array's range (e.g. `offset..offset+buf.len()` falls outside `pe`'s local segment of
    /// the sub-array).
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
    /// # Panics on sub-arrays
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::put_pe_buffer_unmanaged");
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
        }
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
    ///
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::put_all");
        // SAFETY: no caller obligation is needed: the value is passed by value and the remote handler stores it through
        // bounds-checked slice indexing of that PE's local data (an out-of-range offset panics there).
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::put_all_unmanaged");
        // SAFETY: no caller obligation is needed: the value is passed by value and the remote handler stores it through
        // bounds-checked slice indexing of that PE's local data (an out-of-range offset panics there).
        unsafe { <Self as LamellarRdmaPut<T>>::put_all_unmanaged(self, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Broadcasts a buffer to all PEs starting at `offset` within each PE's local segment of
    /// the array.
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::put_all_buffer");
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::put_all_buffer_unmanaged");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe {
            <Self as LamellarRdmaPut<T>>::put_all_buffer_unmanaged(self, offset, buf.into(), Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs an atomic get of a single element at the given global `index`.
    ///
    /// Uses a native hardware atomic load on the target PE. Returns an [`ArrayRdmaGetHandle`]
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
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
    /// Uses a native hardware atomic load on the target PE.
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
    /// Each element is read using a native hardware atomic load. The snapshot as a whole is not
    /// collectively atomic. Returns an [`ArrayRdmaGetBufferHandle`] that resolves to `Vec<T>`
    /// when `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. The range
    /// `index..index+num_elems` must be within bounds of the global array.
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
    /// Each element is read using a native hardware atomic load. The snapshot as a whole is not
    /// collectively atomic.
    ///
    /// # Safety
    /// Multi-element buffer transfers are not collectively atomic. The range
    /// `index..index+num_elems` must be within bounds of the global array.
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
    /// Each element is read atomically; the snapshot as a whole is not collectively atomic.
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
    /// Each element is read atomically; the snapshot as a whole is not collectively atomic.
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
    /// No completion handle is returned; use [`NativeAtomicArray::wait_all`] or a barrier to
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
    /// Uses a native hardware atomic load on the target PE. Returns an [`ArrayRdmaGetHandle`]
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
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::get_pe");
        // SAFETY: no caller obligation is needed: the sealed implementation owns the request and reply, and the
        // remote handler asserts that `offset` is one of that PE's local elements (an out-of-range offset panics there).
        unsafe { <Self as LamellarRdmaGet<T>>::get_pe(self, pe, offset, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs an atomic get of a single element directly from PE `pe` at
    /// `offset`, blocking the calling thread until the transfer completes.
    ///
    /// Uses a native hardware atomic load on the target PE.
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::blocking_get_pe");
        // SAFETY: no caller obligation is needed: the sealed implementation owns the request and reply, and the
        // remote handler asserts that `offset` is one of that PE's local elements (an out-of-range offset panics there).
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get_pe(self, pe, offset, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a get of `num_elems` elements from PE `pe` starting at `offset`.
    ///
    /// Each element is read using a native hardware atomic load. Returns an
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
    ///     array.dist_iter_mut().enumerate().for_each(|(i, elem)| elem.store(i)).block();
    ///     array.barrier();
    ///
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::get_buffer_pe");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer_pe(self, pe, offset, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get of `num_elems` elements from PE `pe` starting at `offset`,
    /// blocking the calling thread until the transfer completes.
    ///
    /// Each element is read using a native hardware atomic load.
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::blocking_get_buffer_pe");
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
    /// Each element is read atomically; the snapshot as a whole is not collectively atomic.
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::get_into_buffer_pe");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer_pe(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously performs a get from PE `pe` at `offset` into the provided pre-allocated
    /// [`LamellarBuffer`], blocking the calling thread until the transfer completes.
    ///
    /// Each element is read atomically; the snapshot as a whole is not collectively atomic.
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::blocking_get_into_buffer_pe");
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
    /// No completion handle is returned; use [`NativeAtomicArray::wait_all`] or a barrier to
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
    /// if let AtomicArray::NativeAtomicArray(array) = array {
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
            .reject_per_pe_call_on_sub_array("NativeAtomicArray::get_into_buffer_unmanaged_pe");
        // SAFETY: the caller upholds this method's documented range/buffer/completion contract; the
        // arguments are forwarded unchanged to the sealed implementation, which adds no further requirement.
        unsafe {
            <Self as LamellarRdmaGet<T>>::get_into_buffer_unmanaged_pe(
                self, pe, offset, data, Sealed,
            )
        }
    }
}
impl<T: Dist> LamellarRdmaPut<T> for NativeAtomicArray<T> {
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
        let req = self.exec_am_local(NativeAtomicInitPutBufferAm {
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
        drop(self.spawn_am_local_tg(NativeAtomicInitPutBufferAm {
            array: self.clone(),
            index,
            buf,
        }));
    }
    unsafe fn put_pe(&self, pe: usize, offset: usize, data: T, _: Sealed) -> ArrayRdmaPutHandle<T> {
        let req = self.exec_am_pe_tg(
            pe,
            NativeAtomicRemotePePutAm {
                array: self.clone().into(), //inner of the indices we need to place data into
                start_index: offset,
                // SAFETY: views the by-value `data: T` (alive for this call) as its `size_of::<T>()` object bytes, copied at once
                // into an owned Vec. Padding bytes of `T`, if any, are copied as raw bytes like every Block/PE transfer here.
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
            NativeAtomicRemotePePutAm {
                array: self.clone().into(), //inner of the indices we need to place data into
                start_index: offset,
                // SAFETY: views the by-value `data: T` (alive for this call) as its `size_of::<T>()` object bytes, copied at once
                // into an owned Vec. Padding bytes of `T`, if any, are copied as raw bytes like every Block/PE transfer here.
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
            NativeAtomicRemotePePutAm {
                array: self.clone().into(),
                start_index: offset,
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
            NativeAtomicRemotePePutAm {
                array: self.clone().into(),
                start_index: offset,
                // SAFETY: nothing writes the buffer input during this copy: a memregion input is written only through unsafe
                // memregion APIs whose contracts exclude concurrent readers such as this put, Owned/ArcVec inputs belong to the
                // operation, and the unsafe `put_*_buffer` entry points also require it (buffer inputs exclude conflicting aliases).
                // NOT fully justified: the safe `From<memregion> for LamellarBuffer` lets a safe get write a cloned region (BE-BUF2).
                data: unsafe { buf.into().to_bytes() },
            },
        ));
    }
    unsafe fn put_all(&self, offset: usize, data: T, _: Sealed) -> ArrayRdmaPutHandle<T> {
        let req = self.exec_am_all_tg(NativeAtomicRemotePePutAm {
            array: self.clone().into(), //inner of the indices we need to place data into
            start_index: offset,
            // SAFETY: views the by-value `data: T` (alive for this call) as its `size_of::<T>()` object bytes, copied at once
            // into an owned Vec. Padding bytes of `T`, if any, are copied as raw bytes like every Block/PE transfer here.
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
        drop(self.spawn_am_all_tg(NativeAtomicRemotePePutAm {
            array: self.clone().into(), //inner of the indices we need to place data into
            start_index: offset,
            // SAFETY: views the by-value `data: T` (alive for this call) as its `size_of::<T>()` object bytes, copied at once
            // into an owned Vec. Padding bytes of `T`, if any, are copied as raw bytes like every Block/PE transfer here.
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
        let req = self.exec_am_all_tg(NativeAtomicRemotePePutAm {
            array: self.clone().into(),
            start_index: offset,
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
        drop(self.spawn_am_all_tg(NativeAtomicRemotePePutAm {
            array: self.clone().into(),
            start_index: offset,
            // SAFETY: nothing writes the buffer input during this copy: a memregion input is written only through unsafe
            // memregion APIs whose contracts exclude concurrent readers such as this put, Owned/ArcVec inputs belong to the
            // operation, and the unsafe `put_*_buffer` entry points also require it (buffer inputs exclude conflicting aliases).
            // NOT fully justified: the safe `From<memregion> for LamellarBuffer` lets a safe get write a cloned region (BE-BUF2).
            data: unsafe { buf.into().to_bytes() },
        }));
    }
}

impl<T: Dist> LamellarRdmaGet<T> for NativeAtomicArray<T> {
    unsafe fn get(&self, index: usize, _: Sealed) -> ArrayRdmaGetHandle<T> {
        if let Some((pe, offset)) = self.pe_and_offset_for_global_index(index) {
            let req = self.exec_am_pe_tg(
                pe,
                NativeAtomicGetPeAm {
                    array: self.clone().into(), //inner of the indices we need to place data into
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
        // SAFETY: same contract as this sealed method, which only the array wrappers can call (`Sealed`);
        // the arguments are forwarded unchanged to the sibling sealed operation.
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
        let req = self.exec_am_local(NativeAtomicInitGetBufferAm {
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
        // SAFETY: same contract as this sealed method, which only the array wrappers can call (`Sealed`);
        // the arguments are forwarded unchanged to the sibling sealed operation.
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
        let req = self.exec_am_local(NativeAtomicInitGetIntoBufferAm {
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
        // SAFETY: same contract as this sealed method, which only the array wrappers can call (`Sealed`);
        // the arguments are forwarded unchanged to the sibling sealed operation.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed) }.block()
    }
    unsafe fn get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) {
        // SAFETY: same contract as this sealed method, which only the array wrappers can call (`Sealed`);
        // the arguments are forwarded unchanged to the sibling sealed operation.
        drop(
            unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed) }
                .spawn(),
        );
    }

    unsafe fn get_pe(&self, pe: usize, offset: usize, _: Sealed) -> ArrayRdmaGetHandle<T> {
        let req = self.exec_am_pe_tg(
            pe,
            NativeAtomicGetPeAm {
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
        // SAFETY: same contract as this sealed method, which only the array wrappers can call (`Sealed`);
        // the arguments are forwarded unchanged to the sibling sealed operation.
        unsafe { <Self as LamellarRdmaGet<T>>::get_pe(self, pe, offset, Sealed) }.block()
    }

    unsafe fn get_buffer_pe(
        &self,
        pe: usize,
        offset: usize,
        num_elems: usize,
        _: Sealed,
    ) -> ArrayRdmaGetBufferHandle<T> {
        // filled by the remote get-buffer AM before the handle returns it
        // SAFETY: the region is only read after the remote get AM(s) awaited by the returned handle / below have
        // written every element of it; it is not exposed before that.
        let buf = unsafe {
            self.array
                .team_rt()
                .alloc_one_sided_mem_region_uninit(num_elems)
        };
        let req = self.exec_am_pe_tg(
            pe,
            NativeAtomicRemoteGetBufferPeAm {
                array: self.clone().into(),
                offset,
                num_elems,
                // SAFETY: reinterprets the element region as bytes covering exactly the same memory; the remote side only
                // writes object bytes of `T` elements into it.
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
        // SAFETY: same contract as this sealed method, which only the array wrappers can call (`Sealed`);
        // the arguments are forwarded unchanged to the sibling sealed operation.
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
            NativeAtomicRemoteGetIntoBufferPeAm {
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
        // SAFETY: same contract as this sealed method, which only the array wrappers can call (`Sealed`);
        // the arguments are forwarded unchanged to the sibling sealed operation.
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
        // SAFETY: same contract as this sealed method, which only the array wrappers can call (`Sealed`);
        // the arguments are forwarded unchanged to the sibling sealed operation.
        drop(
            unsafe {
                <Self as LamellarRdmaGet<T>>::get_into_buffer_pe(self, pe, offset, data, Sealed)
            }
            .spawn(),
        );
    }
}

#[lamellar_impl::AmDataRT(Debug)]
struct NativeAtomicGetPeAm {
    array: __NativeAtomicByteArray, //inner of the indices we need to place data into
    local_index: usize,             //local index
}

#[lamellar_impl::rt_am]
impl LamellarAm for NativeAtomicGetPeAm<T> {
    async fn exec(self) -> Vec<u8> {
        crate::array::rdma::pe_bounds::assert_local_range(
            self.local_index,
            1,
            self.array.array.inner.num_elems_local(),
        );
        // SAFETY: the assert above guarantees `local_index` is one of this PE's local elements, so the pointer
        // addresses that element inside the local data.
        let elem_ptr = unsafe { self.array.array.ptr_for_local_index(self.local_index) };
        let mut result = vec![0u8; self.array.orig_t.size()];
        // SAFETY: `elem_ptr` is this PE's element `local_index` (above), aligned and only accessed atomically; `result`
        // holds exactly one element's bytes.
        unsafe { self.array.orig_t.load(elem_ptr, result.as_mut_ptr()) };
        result
    }
}

#[lamellar_impl::AmLocalDataRT]
pub(crate) struct NativeAtomicInitGetBufferAm<T: Dist> {
    array: NativeAtomicArray<T>, //inner of the indices we need to place data into
    index: usize,                //relative to inner
    len: usize,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for NativeAtomicInitGetBufferAm<T> {
    async fn exec(self) -> Vec<T> {
        let mut reqs = vec![];
        let mut cur_index = 0;
        // every sub-region is filled by a remote get-buffer AM before it is read
        // SAFETY: the region is only read after the remote get AM(s) awaited by the returned handle / below have
        // written every element of it; it is not exposed before that.
        let buf = unsafe { lamellar::team.alloc_one_sided_mem_region_uninit::<T>(self.len) };
        let mut bufs = vec![];
        for pe in self.array.array.pes_for_range(self.index, self.len) {
            if let Some(len) = self
                .array
                .array
                .num_elements_on_pe_for_range(pe, self.index, self.len)
            {
                let temp_buf = buf.sub_region(cur_index..cur_index + len);

                let remote_am = NativeAtomicRemoteGetBufferAm {
                    array: self.array.clone().into(),
                    start_index: self.index,
                    len: self.len,
                    // SAFETY: reinterprets the element region as bytes covering exactly the same memory; the remote side only
                    // writes object bytes of `T` elements into it.
                    buf: unsafe { temp_buf.clone().to_base::<u8>() },
                };
                bufs.push(temp_buf.clone());
                reqs.push(self.array.spawn_am_pe_tg(pe, remote_am));
                cur_index += len;
            }
        }
        join_all(reqs).await;
        match self.array.array.inner.distribution {
            // SAFETY: every remote get AM was awaited above and each wrote its whole sub-region, so all `self.len`
            // elements are initialized; no other handle to this region is still in use.
            Distribution::Block => unsafe { buf.as_slice().to_vec() },
            Distribution::Cyclic => {
                let shards: Vec<&[T]> = bufs
                    .iter()
                    .map(|buf| {
                        // SAFETY: all get-buffer AMs completed above; these disjoint received shards are initialized
                        // and kept live by bufs while the safe interleaver copies them into global cyclic order.
                        unsafe { buf.as_slice() }
                    })
                    .collect();
                crate::array::rdma::cyclic_get::interleave(&shards, self.len)
            }
        }
    }
}
#[lamellar_impl::AmDataRT(Debug)]
struct NativeAtomicRemoteGetBufferAm {
    array: __NativeAtomicByteArray, //inner of the indices we need to place data into
    start_index: usize,
    len: usize,
    buf: OneSidedMemoryRegion<u8>,
}

#[lamellar_impl::rt_am]
impl LamellarAm for NativeAtomicRemoteGetBufferAm {
    //we cant directly do a put from the array in to the data buf
    //because we need to guarantee the put operation is atomic (maybe iput would work?)
    async fn exec(self) {
        // SAFETY: `local_elements_for_range` panics if the requested range is outside the array, so the returned bytes
        // are this PE's elements of that range. Other tasks may access the same elements concurrently; they are only
        // read or written below through the array's atomic/lock discipline or as plain bytes of `Copy` data.
        let data = if let Some((elems, _indices)) = unsafe {
            self.array
                .array
                .local_elements_for_range(self.start_index, self.len)
        } {
            let mut data = vec![0u8; elems.len()]; // filled by the atomic loads below
            let src_ptr = elems.as_mut_ptr();
            let dst_ptr = data.as_mut_ptr();
            for offset in (0..data.len()).step_by(self.array.orig_t.size()) {
                // SAFETY: `offset` steps by the element size and stays below `data.len()`; `elems` and its copy `data` have
                // the same length, so the pointer is inside the allocation it was derived from.
                let src = unsafe { src_ptr.add(offset) };
                // SAFETY: same bound as the source pointer above.
                let dst = unsafe { dst_ptr.add(offset) };
                // SAFETY: `src` is an element of this PE's atomic array memory (aligned, and only accessed atomically;
                // the `&mut [u8]` view it came from is the open whole-slice aliasing item), and `dst` is inside `data`.
                unsafe { self.array.orig_t.load(src, dst) };
            }
            data
        } else {
            vec![]
        };
        if !data.is_empty() {
            // SAFETY: `self.buf` is the requester's one-sided region for this PE's share of the get, kept alive by the
            // requester until this AM completes; `data` holds exactly the bytes read above. Elements travel as raw object
            // bytes, like every Block/PE transfer in this layer.
            unsafe { self.buf.put_buffer(0, data) }.await;
        }
    }
}

#[lamellar_impl::AmDataRT(Debug)]
struct NativeAtomicRemoteGetBufferPeAm {
    array: __NativeAtomicByteArray, //inner of the indices we need to place data into
    offset: usize,
    num_elems: usize,
    buf: OneSidedMemoryRegion<u8>,
}

#[lamellar_impl::rt_am]
impl LamellarAm for NativeAtomicRemoteGetBufferPeAm {
    async fn exec(self) {
        crate::array::rdma::pe_bounds::assert_local_range(
            self.offset,
            self.num_elems,
            self.array.array.inner.num_elems_local(),
        );
        // SAFETY: the assert above guarantees `offset..offset + num_elems` lies inside this PE's local elements,
        // so this is a pointer to the first requested element inside the local data.
        let local_ptr = unsafe { self.array.array.ptr_for_local_index(self.offset) };
        let orig_t_size = self.array.orig_t.size();
        let mut data = vec![0u8; self.num_elems * orig_t_size];
        for i in 0..self.num_elems {
            // SAFETY: `i < num_elems`, and the assert above keeps `offset + num_elems` inside the local elements.
            let elem_ptr = unsafe { local_ptr.add(i * orig_t_size) };
            // SAFETY: `data` was allocated with `num_elems * orig_t_size` bytes and `i < num_elems`.
            let dst = unsafe { data.as_mut_ptr().add(i * orig_t_size) };
            // SAFETY: `elem_ptr` is a local element of this atomic array (aligned, only accessed atomically) and `dst`
            // has room for one element's bytes.
            unsafe { self.array.orig_t.load(elem_ptr, dst) };
        }
        // SAFETY: `self.buf` is the requester's one-sided region sized for `num_elems` elements and kept alive by the
        // requester until this AM completes; `data` holds exactly those elements' object bytes.
        unsafe { self.buf.put_buffer(0, data).await };
    }
}

#[lamellar_impl::AmLocalDataRT]
struct NativeAtomicInitGetIntoBufferAm<T: Dist, B: AsLamellarBuffer<T>> {
    array: NativeAtomicArray<T>, //inner of the indices we need to place data into
    index: usize,                //relative to inner
    buf: Mutex<LamellarBuffer<T, B>>,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static, B: AsLamellarBuffer<T>> LamellarAm
    for NativeAtomicInitGetIntoBufferAm<T, B>
{
    async fn exec(self) {
        let mut reqs = vec![];
        let mut buf = self.buf.lock().split_off(0);
        for pe in self.array.array.pes_for_range(self.index, buf.len()) {
            // println!("pe {:?}",pe);
            let remote_am = NativeAtomicRemoteGetIntoBufferAm {
                array: self.array.clone().into(),
                start_index: self.index,
                len: buf.len(),
            };
            reqs.push(self.array.spawn_am_pe_tg(pe, remote_am));
        }

        match self.array.array.inner.distribution {
            Distribution::Block => {
                let mut cur_index = 0;

                let buf_slice = buf.as_mut_slice();
                // SAFETY: views the caller's exclusively borrowed `[T]` destination as bytes of the same total length; `u8` has
                // no alignment requirement. The bytes written into it are object bytes of `T` elements read on the remote PE.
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
                        // SAFETY: the alignment of `data` for `T` was checked just above, and the length is the number of whole
                        // elements in the reply, whose bytes are object bytes of `T` elements read on the remote PE.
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
struct NativeAtomicRemoteGetIntoBufferAm {
    array: __NativeAtomicByteArray, //inner of the indices we need to place data into
    start_index: usize,
    len: usize,
}

#[lamellar_impl::rt_am]
impl LamellarAm for NativeAtomicRemoteGetIntoBufferAm {
    //we cant directly do a put from the array in to the data buf
    //because we need to guarantee the put operation is atomic (maybe iput would work?)
    async fn exec(self) -> Vec<u8> {
        // println!("in NativeAtomic remotegetam {:?} {:?}",self.start_index,self.len);
        // SAFETY: `local_elements_for_range` panics if the requested range is outside the array, so the returned bytes
        // are this PE's elements of that range. Other tasks may access the same elements concurrently; they are only
        // read or written below through the array's atomic/lock discipline or as plain bytes of `Copy` data.
        match unsafe {
            self.array
                .array
                .local_elements_for_range(self.start_index, self.len)
        } {
            Some((elems, _indices)) => {
                let mut data = vec![0u8; elems.len()]; // filled by the atomic loads below
                let src_ptr = elems.as_mut_ptr();
                let dst_ptr = data.as_mut_ptr();
                for offset in (0..data.len()).step_by(self.array.orig_t.size()) {
                    // SAFETY: `offset` steps by the element size and stays below `data.len()`; `elems` and its copy `data` have
                    // the same length, so the pointer is inside the allocation it was derived from.
                    let src = unsafe { src_ptr.add(offset) };
                    // SAFETY: same bound as the source pointer above.
                    let dst = unsafe { dst_ptr.add(offset) };
                    // SAFETY: `src` is an element of this PE's atomic array memory (aligned, and only accessed atomically;
                    // the `&mut [u8]` view it came from is the open whole-slice aliasing item), and `dst` is inside `data`.
                    unsafe { self.array.orig_t.load(src, dst) };
                }
                data
            }
            None => vec![],
        }
    }
}

#[lamellar_impl::AmDataRT(Debug)]
struct NativeAtomicRemoteGetIntoBufferPeAm {
    array: __NativeAtomicByteArray, //inner of the indices we need to place data into
    offset: usize,
    num_elems: usize,
}

#[lamellar_impl::rt_am]
impl LamellarAm for NativeAtomicRemoteGetIntoBufferPeAm {
    async fn exec(self) -> Vec<u8> {
        crate::array::rdma::pe_bounds::assert_local_range(
            self.offset,
            self.num_elems,
            self.array.array.inner.num_elems_local(),
        );
        // SAFETY: the assert above guarantees `offset..offset + num_elems` lies inside this PE's local elements,
        // so this is a pointer to the first requested element inside the local data.
        let local_ptr = unsafe { self.array.array.ptr_for_local_index(self.offset) };
        let orig_t_size = self.array.orig_t.size();
        let mut data = vec![0u8; self.num_elems * orig_t_size];
        for i in 0..self.num_elems {
            // SAFETY: `i < num_elems`, and the assert above keeps `offset + num_elems` inside the local elements.
            let elem_ptr = unsafe { local_ptr.add(i * orig_t_size) };
            // SAFETY: `data` was allocated with `num_elems * orig_t_size` bytes and `i < num_elems`.
            let dst = unsafe { data.as_mut_ptr().add(i * orig_t_size) };
            // SAFETY: `elem_ptr` is a local element of this atomic array (aligned, only accessed atomically) and `dst`
            // has room for one element's bytes.
            unsafe { self.array.orig_t.load(elem_ptr, dst) };
        }
        data
    }
}
#[lamellar_impl::AmLocalDataRT]
pub(crate) struct NativeAtomicInitPutBufferAm<T: Dist> {
    array: NativeAtomicArray<T>, //inner of the indices we need to place data into
    index: usize,                //relative to inner
    buf: MemregionRdmaInputInner<T>,
}

#[lamellar_impl::rt_am_local]
impl<T: Dist + 'static> LamellarAm for NativeAtomicInitPutBufferAm<T> {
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
                        let remote_am = NativeAtomicRemotePutAm {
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
                    let remote_am = NativeAtomicRemotePutAm {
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
pub(crate) struct NativeAtomicRemotePutAm {
    pub(crate) array: __NativeAtomicByteArray, //inner of the indices we need to place data into
    pub(crate) start_index: usize,
    pub(crate) len: usize,
    #[serde(with = "serde_bytes")]
    pub(crate) data: Vec<u8>,
}

#[lamellar_impl::rt_am]
impl LamellarAm for NativeAtomicRemotePutAm {
    async fn exec(self) {
        // SAFETY: `local_elements_for_range` panics if the requested range is outside the array, so the returned bytes
        // are this PE's elements of that range. Other tasks may access the same elements concurrently; they are only
        // read or written below through the array's atomic/lock discipline or as plain bytes of `Copy` data.
        match unsafe {
            self.array
                .array
                .local_elements_for_range(self.start_index, self.len)
        } {
            Some((elems, _indices)) => {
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
                let src_ptr = self.data.as_ptr();
                let dst_ptr = elems.as_mut_ptr();
                for offset in (0..elems.len()).step_by(self.array.orig_t.size()) {
                    // SAFETY: `offset` steps by the element size below `elems.len()`, and `data` has the same length
                    // as `elems` (asserted above), so both pointers stay in bounds.
                    let src = unsafe { src_ptr.add(offset) };
                    // SAFETY: same bound as the source pointer above.
                    let dst = unsafe { dst_ptr.add(offset) };
                    // SAFETY: `dst` is an element of this PE's atomic array memory (aligned, and only accessed atomically), and
                    // `src` is inside the received bytes; `store` reads it unaligned.
                    unsafe { self.array.orig_t.store(src, dst) };
                }
            }
            None => {}
        }
    }
}

#[lamellar_impl::AmDataRT(Debug)]
pub(crate) struct NativeAtomicRemotePePutAm {
    pub(crate) array: __NativeAtomicByteArray, //inner of the indices we need to place data into
    pub(crate) start_index: usize,
    #[serde(with = "serde_bytes")]
    pub(crate) data: Vec<u8>,
}

#[lamellar_impl::rt_am]
impl LamellarAm for NativeAtomicRemotePePutAm {
    async fn exec(self) {
        let byte_start_index = self.start_index * self.array.orig_t.size();
        let dst_ptr = self
            .array
            .array
            .local_bytes_ptr(byte_start_index, self.data.len());
        let src_ptr = self.data.as_ptr();
        for offset in (0..self.data.len()).step_by(self.array.orig_t.size()) {
            // SAFETY: `dst_ptr` is bounds-checked by `local_bytes_ptr` for `self.data.len()` bytes, and `offset` steps
            // by the element size below that length, so both pointers stay inside their buffers.
            let src = unsafe { src_ptr.add(offset) };
            // SAFETY: same bound as the source pointer above.
            let dst = unsafe { dst_ptr.add(offset) };
            // SAFETY: `dst` is an element of this PE's atomic array memory (aligned, and only accessed atomically), and
            // `src` is inside the received bytes; `store` reads it unaligned.
            unsafe { self.array.orig_t.store(src, dst) };
        }
    }
}
