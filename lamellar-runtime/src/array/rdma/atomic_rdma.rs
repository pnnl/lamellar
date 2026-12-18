//! The RDMA trait implementations and the active messages behind the transfers of `NativeAtomicArray`,
//! `GenericAtomicArray` and `NetworkAtomicArray`.
//!
//! The three types had copies of this code that differed only in the type names and in how the remote PE reads and
//! writes its elements: atomic loads and stores of the element type (native, network) or a copy under the per-element
//! locks (generic). The shared parts now live here, as macros each type's `rdma.rs` expands with its own names (the
//! active-message names, and so their ids, are unchanged). The element access stays with each type, as methods of its
//! byte array that the remote handlers call:
//! - `rdma_load_one(local_index) -> Vec<u8>`: one local element;
//! - `rdma_load_range(start_index, len) -> Vec<u8>`: this PE's part of the (sub)array range `start_index..+len`;
//! - `rdma_load_pe(offset, num_elems) -> Vec<u8>`: local elements `offset..+num_elems` (asserted in bounds);
//! - `rdma_store_range(start_index, len, data)`: write this PE's part of the range (`data` must be exactly that size);
//! - `rdma_store_pe(start_index, data)`: write local elements from `start_index`.
//!
//! `atomic_byte_array_rdma_access!` provides the buffer loads for the atomic-type byte arrays (native, network) and
//! `atomic_byte_array_rdma_native_access!` the single-element load and the stores (native). Names inside the macro
//! bodies resolve at the expansion site, so each `rdma.rs` keeps its own `use` list.

/// The element loads of an atomic-type byte array (`orig_t` with `size` and `load`): every element is read with one
/// atomic load of its type.
macro_rules! atomic_byte_array_rdma_access {
    ($byte_array:ident) => {
        impl $byte_array {
            pub(crate) fn rdma_load_range(&self, start_index: usize, len: usize) -> Vec<u8> {
                // SAFETY: `local_elements_for_range` panics if the requested range is outside the array, so the
                // returned bytes are this PE's elements of that range. Other tasks may access the same elements
                // concurrently; they are only read or written below through the array's atomic discipline.
                match unsafe { self.array.local_elements_for_range(start_index, len) } {
                    Some((elems, _indices)) => {
                        let mut data = vec![0u8; elems.len()]; // filled by the atomic loads below
                        let src_ptr = elems.as_mut_ptr();
                        let dst_ptr = data.as_mut_ptr();
                        for offset in (0..data.len()).step_by(self.orig_t.size()) {
                            // SAFETY: `offset` steps by the element size and stays below `data.len()`; `elems` and
                            // its copy `data` have the same length, so the pointer is inside the allocation it was
                            // derived from.
                            let src = unsafe { src_ptr.add(offset) };
                            // SAFETY: same bound as the source pointer above.
                            let dst = unsafe { dst_ptr.add(offset) };
                            // SAFETY: `src` is an element of this PE's atomic array memory (aligned, and only
                            // accessed atomically; the `&mut [u8]` view it came from is the open whole-slice aliasing
                            // item), and `dst` is inside `data`.
                            unsafe { self.orig_t.load(src, dst) };
                        }
                        data
                    }
                    None => vec![],
                }
            }

            pub(crate) fn rdma_load_pe(&self, offset: usize, num_elems: usize) -> Vec<u8> {
                crate::array::rdma::pe_bounds::assert_local_range(
                    offset,
                    num_elems,
                    self.array.inner.num_elems_local(),
                );
                // SAFETY: the assert above guarantees `offset..offset + num_elems` lies inside this PE's local
                // elements, so this is a pointer to the first requested element inside the local data.
                let local_ptr = unsafe { self.array.ptr_for_local_index(offset) };
                let orig_t_size = self.orig_t.size();
                let mut data = vec![0u8; num_elems * orig_t_size];
                for i in 0..num_elems {
                    // SAFETY: `i < num_elems`, and the assert above keeps `offset + num_elems` inside the local
                    // elements.
                    let elem_ptr = unsafe { local_ptr.add(i * orig_t_size) };
                    // SAFETY: `data` was allocated with `num_elems * orig_t_size` bytes and `i < num_elems`.
                    let dst = unsafe { data.as_mut_ptr().add(i * orig_t_size) };
                    // SAFETY: `elem_ptr` is a local element of this atomic array (aligned, only accessed atomically)
                    // and `dst` has room for one element's bytes.
                    unsafe { self.orig_t.load(elem_ptr, dst) };
                }
                data
            }
        }
    };
}
pub(crate) use atomic_byte_array_rdma_access;

/// The single-element load and the element stores of an atomic-type byte array, for the remote AMs of
/// `atomic_array_rdma_remote_ams!` (native only: network arrays use network atomics for single elements and send their
/// puts through the native put AMs).
macro_rules! atomic_byte_array_rdma_native_access {
    ($byte_array:ident) => {
        impl $byte_array {
            pub(crate) fn rdma_load_one(&self, local_index: usize) -> Vec<u8> {
                crate::array::rdma::pe_bounds::assert_local_range(
                    local_index,
                    1,
                    self.array.inner.num_elems_local(),
                );
                // SAFETY: the assert above guarantees `local_index` is one of this PE's local elements, so the pointer
                // addresses that element inside the local data.
                let elem_ptr = unsafe { self.array.ptr_for_local_index(local_index) };
                let mut result = vec![0u8; self.orig_t.size()];
                // SAFETY: `elem_ptr` is this PE's element `local_index` (above), aligned and only accessed atomically;
                // `result` holds exactly one element's bytes.
                unsafe { self.orig_t.load(elem_ptr, result.as_mut_ptr()) };
                result
            }

            pub(crate) fn rdma_store_range(&self, start_index: usize, len: usize, data: &[u8]) {
                // SAFETY: `local_elements_for_range` panics if the requested range is outside the array, so the
                // returned bytes are this PE's elements of that range. Other tasks may access the same elements
                // concurrently; they are only read or written below through the array's atomic discipline.
                let local = unsafe { self.array.local_elements_for_range(start_index, len) };
                if let Some((elems, _indices)) = local {
                    // The requester stages exactly this PE's share of the range; a mismatch means a bug on the
                    // sending side (or a corrupt message) and must not become a read past the end of `data` (review
                    // finding ARR-13).
                    assert_eq!(
                        data.len(),
                        elems.len(),
                        "put handler received {} bytes for {} destination bytes (start {}, len {})",
                        data.len(),
                        elems.len(),
                        start_index,
                        len
                    );
                    let src_ptr = data.as_ptr();
                    let dst_ptr = elems.as_mut_ptr();
                    for offset in (0..elems.len()).step_by(self.orig_t.size()) {
                        // SAFETY: `offset` steps by the element size below `elems.len()`, and `data` has the same
                        // length as `elems` (asserted above), so both pointers stay in bounds.
                        let src = unsafe { src_ptr.add(offset) };
                        // SAFETY: same bound as the source pointer above.
                        let dst = unsafe { dst_ptr.add(offset) };
                        // SAFETY: `dst` is an element of this PE's atomic array memory (aligned, and only accessed
                        // atomically), and `src` is inside the received bytes; `store` reads it unaligned.
                        unsafe { self.orig_t.store(src, dst) };
                    }
                }
            }

            pub(crate) fn rdma_store_pe(&self, start_index: usize, data: &[u8]) {
                let byte_start_index = start_index * self.orig_t.size();
                let dst_ptr = self.array.local_bytes_ptr(byte_start_index, data.len());
                let src_ptr = data.as_ptr();
                for offset in (0..data.len()).step_by(self.orig_t.size()) {
                    // SAFETY: `dst_ptr` is bounds-checked by `local_bytes_ptr` for `data.len()` bytes, and `offset`
                    // steps by the element size below that length, so both pointers stay inside their buffers.
                    let src = unsafe { src_ptr.add(offset) };
                    // SAFETY: same bound as the source pointer above.
                    let dst = unsafe { dst_ptr.add(offset) };
                    // SAFETY: `dst` is an element of this PE's atomic array memory (aligned, and only accessed
                    // atomically), and `src` is inside the received bytes; `store` reads it unaligned.
                    unsafe { self.orig_t.store(src, dst) };
                }
            }
        }
    };
}
pub(crate) use atomic_byte_array_rdma_native_access;

/// `LamellarRdmaPut` and `LamellarRdmaGet` for `$array` (native, generic): element puts are atomic stores
/// (`self.store`), element gets and every buffered transfer go through the active messages below.
macro_rules! atomic_array_rdma_traits {
    (
        $array:ident,
        init_put: $init_put:ident,
        remote_pe_put: $remote_pe_put:ident,
        get_pe: $get_pe:ident,
        init_get: $init_get:ident,
        init_get_into: $init_get_into:ident,
        remote_get_pe: $remote_get_pe:ident,
        remote_get_into_pe: $remote_get_into_pe:ident $(,)?
    ) => {
        impl<T: Dist> LamellarRdmaPut<T> for $array<T> {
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
                let req = self.exec_am_local($init_put {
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
                drop(self.spawn_am_local_tg($init_put {
                    array: self.clone(),
                    index,
                    buf,
                }));
            }
            unsafe fn put_pe(
                &self,
                pe: usize,
                offset: usize,
                data: T,
                _: Sealed,
            ) -> ArrayRdmaPutHandle<T> {
                let req = self.exec_am_pe_tg(
                    pe,
                    $remote_pe_put {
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
                    $remote_pe_put {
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
                    $remote_pe_put {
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
                    $remote_pe_put {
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
                let req = self.exec_am_all_tg($remote_pe_put {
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
                });
                ArrayRdmaPutHandle {
                    array: self.as_lamellar_byte_array(),
                    state: ArrayRdmaPutState::RemoteAmPutAll(req),
                    spawned: false,
                }
            }
            unsafe fn put_all_unmanaged(&self, offset: usize, data: T, _: Sealed) {
                drop(self.spawn_am_all_tg($remote_pe_put {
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
                }));
            }
            unsafe fn put_all_buffer<U: Into<MemregionRdmaInputInner<T>>>(
                &self,
                offset: usize,
                buf: U,
                _: Sealed,
            ) -> ArrayRdmaPutHandle<T> {
                let req = self.exec_am_all_tg($remote_pe_put {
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
                drop(self.spawn_am_all_tg($remote_pe_put {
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

        impl<T: Dist> LamellarRdmaGet<T> for $array<T> {
            unsafe fn get(&self, index: usize, _: Sealed) -> ArrayRdmaGetHandle<T> {
                if let Some((pe, offset)) = self.pe_and_offset_for_global_index(index) {
                    let req = self.exec_am_pe_tg(
                        pe,
                        $get_pe {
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
                let req = self.exec_am_local($init_get {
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

            unsafe fn blocking_get_buffer(
                &self,
                index: usize,
                num_elems: usize,
                _: Sealed,
            ) -> Vec<T> {
                // SAFETY: same contract as this sealed method, which only the array wrappers can call (`Sealed`);
                // the arguments are forwarded unchanged to the sibling sealed operation.
                unsafe { <Self as LamellarRdmaGet<T>>::get_buffer(self, index, num_elems, Sealed) }
                    .block()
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
                let req = self.exec_am_local($init_get_into {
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
                unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed) }
                    .block()
            }
            unsafe fn get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
                &self,
                index: usize,
                data: LamellarBuffer<T, B>,
                _: Sealed,
            ) {
                // SAFETY: same contract as this sealed method, which only the array wrappers can call (`Sealed`);
                // the arguments are forwarded unchanged to the sibling sealed operation.
                let req = unsafe {
                    <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed)
                };
                drop(req.spawn());
            }

            unsafe fn get_pe(&self, pe: usize, offset: usize, _: Sealed) -> ArrayRdmaGetHandle<T> {
                let req = self.exec_am_pe_tg(
                    pe,
                    $get_pe {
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
                    $remote_get_pe {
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
                unsafe {
                    <Self as LamellarRdmaGet<T>>::get_buffer_pe(self, pe, offset, num_elems, Sealed)
                }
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
                    $remote_get_into_pe {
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
                unsafe {
                    <Self as LamellarRdmaGet<T>>::get_into_buffer_pe(self, pe, offset, data, Sealed)
                }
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
                let req = unsafe {
                    <Self as LamellarRdmaGet<T>>::get_into_buffer_pe(self, pe, offset, data, Sealed)
                };
                drop(req.spawn());
            }
        }
    };
}
pub(crate) use atomic_array_rdma_traits;

/// The get active messages of `$array`: the local `$init_get` / `$init_get_into` split a (sub)array range by PE and
/// assemble the replies; the remote ones read through the byte array's `rdma_load_range` / `rdma_load_pe`.
macro_rules! atomic_array_rdma_get_ams {
    (
        $array:ident,
        $byte_array:ident,
        init_get: $init_get:ident,
        remote_get: $remote_get:ident,
        remote_get_pe: $remote_get_pe:ident,
        init_get_into: $init_get_into:ident,
        remote_get_into: $remote_get_into:ident,
        remote_get_into_pe: $remote_get_into_pe:ident $(,)?
    ) => {
        #[lamellar_impl::AmLocalDataRT]
        pub(crate) struct $init_get<T: Dist> {
            array: $array<T>, //inner of the indices we need to place data into
            index: usize,                //relative to inner
            len: usize,
        }

        #[lamellar_impl::rt_am_local]
        impl<T: Dist + 'static> LamellarAm for $init_get<T> {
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

                        let remote_am = $remote_get {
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
        struct $remote_get {
            array: $byte_array, //inner of the indices we need to place data into
            start_index: usize,
            len: usize,
            buf: OneSidedMemoryRegion<u8>,
        }

        #[lamellar_impl::rt_am]
        impl LamellarAm for $remote_get {
            //we cant directly do a put from the array in to the data buf
            //because we need to guarantee the put operation is atomic (maybe iput would work?)
            async fn exec(self) {
                let data = self.array.rdma_load_range(self.start_index, self.len);
                if !data.is_empty() {
                    // SAFETY: `self.buf` is the requester's one-sided region for this PE's share of the get, kept
                    // alive by the requester until this AM completes; `data` holds exactly the bytes read above.
                    // Elements travel as raw object bytes, like every Block/PE transfer in this layer.
                    unsafe { self.buf.put_buffer(0, data) }.await;
                }
            }
        }

        #[lamellar_impl::AmDataRT(Debug)]
        struct $remote_get_pe {
            array: $byte_array, //inner of the indices we need to place data into
            offset: usize,
            num_elems: usize,
            buf: OneSidedMemoryRegion<u8>,
        }

        #[lamellar_impl::rt_am]
        impl LamellarAm for $remote_get_pe {
            async fn exec(self) {
                // Any element locks are released inside `rdma_load_pe`, before the `.await` below.
                let data = self.array.rdma_load_pe(self.offset, self.num_elems);
                // SAFETY: `self.buf` is the requester's one-sided region sized for `num_elems` elements and kept
                // alive by the requester until this AM completes; `data` holds exactly those elements' object bytes.
                unsafe { self.buf.put_buffer(0, data).await };
            }
        }

        #[lamellar_impl::AmLocalDataRT]
        struct $init_get_into<T: Dist, B: AsLamellarBuffer<T>> {
            array: $array<T>, //inner of the indices we need to place data into
            index: usize,                //relative to inner
            buf: Mutex<LamellarBuffer<T, B>>,
        }

        #[lamellar_impl::rt_am_local]
        impl<T: Dist + 'static, B: AsLamellarBuffer<T>> LamellarAm
            for $init_get_into<T, B>
        {
            async fn exec(self) {
                let mut reqs = vec![];
                let mut buf = self.buf.lock().split_off(0);
                for pe in self.array.array.pes_for_range(self.index, buf.len()) {
                    // println!("pe {:?}",pe);
                    let remote_am = $remote_get_into {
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
        struct $remote_get_into {
            array: $byte_array, //inner of the indices we need to place data into
            start_index: usize,
            len: usize,
        }

        #[lamellar_impl::rt_am]
        impl LamellarAm for $remote_get_into {
            //we cant directly do a put from the array in to the data buf
            //because we need to guarantee the put operation is atomic (maybe iput would work?)
            async fn exec(self) -> Vec<u8> {
                self.array.rdma_load_range(self.start_index, self.len)
            }
        }

        #[lamellar_impl::AmDataRT(Debug)]
        struct $remote_get_into_pe {
            array: $byte_array, //inner of the indices we need to place data into
            offset: usize,
            num_elems: usize,
        }

        #[lamellar_impl::rt_am]
        impl LamellarAm for $remote_get_into_pe {
            async fn exec(self) -> Vec<u8> {
                self.array.rdma_load_pe(self.offset, self.num_elems)
            }
        }
    };
}
pub(crate) use atomic_array_rdma_get_ams;

/// The local put active message `$init_put` of `$array`: splits a (sub)array range by PE (staging the Cyclic
/// elements per PE) and sends each PE its share in a `$remote_put`. With `via`, the remote AM belongs to another
/// type (network arrays use the native ones), reached through `$via`.
macro_rules! atomic_array_rdma_init_put_am {
    (
        $array:ident,
        init_put: $init_put:ident,
        remote_put: $remote_put:ident
        $(, via: $via:ident)? $(,)?
    ) => {
        #[lamellar_impl::AmLocalDataRT]
        pub(crate) struct $init_put<T: Dist> {
            array: $array<T>, //inner of the indices we need to place data into
            index: usize,                //relative to inner
            buf: MemregionRdmaInputInner<T>,
        }

        #[lamellar_impl::rt_am_local]
        impl<T: Dist + 'static> LamellarAm for $init_put<T> {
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
                                let remote_am = $remote_put {
                                    array: crate::array::rdma::atomic_rdma::atomic_rdma_put_array!(self.array.clone() $(, $via)?),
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
                            let remote_am = $remote_put {
                                array: crate::array::rdma::atomic_rdma::atomic_rdma_put_array!(self.array.clone() $(, $via)?),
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

    };
}
pub(crate) use atomic_array_rdma_init_put_am;

/// The remote put AM's `array` field: the sending array's byte array, or (with a `via` byte array type) the byte array
/// that one converts into.
macro_rules! atomic_rdma_put_array {
    ($array:expr) => {
        $array.into()
    };
    ($array:expr, $via:ident) => {
        Into::<$via>::into($array).into()
    };
}
pub(crate) use atomic_rdma_put_array;

/// The remote single-element get and the remote put active messages of `$byte_array` (native, generic; network
/// arrays send the native put AMs), through its `rdma_load_one`, `rdma_store_range` and `rdma_store_pe`.
macro_rules! atomic_array_rdma_remote_ams {
    (
        $byte_array:ident,
        get_pe: $get_pe:ident,
        remote_put: $remote_put:ident,
        remote_pe_put: $remote_pe_put:ident $(,)?
    ) => {
        #[lamellar_impl::AmDataRT(Debug)]
        struct $get_pe {
            array: $byte_array, //inner of the indices we need to place data into
            local_index: usize, //local index
        }

        #[lamellar_impl::rt_am]
        impl LamellarAm for $get_pe<T> {
            async fn exec(self) -> Vec<u8> {
                self.array.rdma_load_one(self.local_index)
            }
        }

        #[lamellar_impl::AmDataRT(Debug)]
        pub(crate) struct $remote_put {
            pub(crate) array: $byte_array, //inner of the indices we need to place data into
            pub(crate) start_index: usize,
            pub(crate) len: usize,
            #[serde(with = "serde_bytes")]
            pub(crate) data: Vec<u8>,
        }

        #[lamellar_impl::rt_am]
        impl LamellarAm for $remote_put {
            async fn exec(self) {
                self.array
                    .rdma_store_range(self.start_index, self.len, &self.data);
            }
        }

        #[lamellar_impl::AmDataRT(Debug)]
        pub(crate) struct $remote_pe_put {
            pub(crate) array: $byte_array, //inner of the indices we need to place data into
            pub(crate) start_index: usize,
            #[serde(with = "serde_bytes")]
            pub(crate) data: Vec<u8>,
        }

        #[lamellar_impl::rt_am]
        impl LamellarAm for $remote_pe_put {
            async fn exec(self) {
                self.array.rdma_store_pe(self.start_index, &self.data);
            }
        }
    };
}
pub(crate) use atomic_array_rdma_remote_ams;
