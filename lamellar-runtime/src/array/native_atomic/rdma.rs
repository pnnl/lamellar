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

// The RDMA trait impls, the active messages and the atomic element access are shared with GenericAtomicArray and
// NetworkAtomicArray; see array/rdma/atomic_rdma.rs.
crate::array::rdma::atomic_rdma::atomic_array_rdma_traits!(
    NativeAtomicArray,
    init_put: NativeAtomicInitPutBufferAm,
    remote_pe_put: NativeAtomicRemotePePutAm,
    get_pe: NativeAtomicGetPeAm,
    init_get: NativeAtomicInitGetBufferAm,
    init_get_into: NativeAtomicInitGetIntoBufferAm,
    remote_get_pe: NativeAtomicRemoteGetBufferPeAm,
    remote_get_into_pe: NativeAtomicRemoteGetIntoBufferPeAm,
);
crate::array::rdma::atomic_rdma::atomic_byte_array_rdma_access!(__NativeAtomicByteArray);
crate::array::rdma::atomic_rdma::atomic_byte_array_rdma_native_access!(__NativeAtomicByteArray);
crate::array::rdma::atomic_rdma::atomic_array_rdma_remote_ams!(
    __NativeAtomicByteArray,
    get_pe: NativeAtomicGetPeAm,
    remote_put: NativeAtomicRemotePutAm,
    remote_pe_put: NativeAtomicRemotePePutAm,
);
crate::array::rdma::atomic_rdma::atomic_array_rdma_get_ams!(
    NativeAtomicArray,
    __NativeAtomicByteArray,
    init_get: NativeAtomicInitGetBufferAm,
    remote_get: NativeAtomicRemoteGetBufferAm,
    remote_get_pe: NativeAtomicRemoteGetBufferPeAm,
    init_get_into: NativeAtomicInitGetIntoBufferAm,
    remote_get_into: NativeAtomicRemoteGetIntoBufferAm,
    remote_get_into_pe: NativeAtomicRemoteGetIntoBufferPeAm,
);
crate::array::rdma::atomic_rdma::atomic_array_rdma_init_put_am!(
    NativeAtomicArray,
    init_put: NativeAtomicInitPutBufferAm,
    remote_put: NativeAtomicRemotePutAm,
);
