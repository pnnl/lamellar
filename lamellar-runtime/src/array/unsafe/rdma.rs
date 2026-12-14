#![deny(unsafe_op_in_unsafe_fn)]

// UnsafeArray does not establish mutual exclusion: public unsafe callers must uphold the
// documented range, source/destination validity and conflicting-access requirements through
// completion. The sealed paths are also used by array families that supply their own read-only
// mode or locking. Private distribution helpers are reachable only through those paths and
// inherit their transfer contracts; they do not independently make raw transfers safe.
//
// This cleanup preserves provider dispatch, unmanaged caller-arranged completion, region-relative
// per-PE offsets and allocation ownership. It does not establish a general POD/padding guarantee
// for Dist, repair underlying region-view aliases, or change the existing integer-address boundary.
use futures_util::stream::FuturesOrdered;
use tracing::trace;

use crate::{
    RdmaHandle,
    array::{
        private::LamellarArrayPrivate,
        rdma::private::{LamellarRdmaGet, LamellarRdmaPut, Sealed},
        r#unsafe::*,
        *,
    },
    lamellae::{RdmaGetBufferHandle, RdmaGetIntoBufferHandle},
    memregion::{
        AsLamellarBuffer, Dist, LamellarBuffer, MemregionRdmaInput, MemregionRdmaInputInner,
    },
};

// //use tracing::*;

impl<T: Dist> UnsafeArray<T> {
    /// # Safety
    /// The caller is an unsafe put entry point and passes on its contract: `buf` is not written (locally or by RDMA)
    /// until the returned requests (or, when `unmanaged`, the caller's `wait_all`) complete, and nothing else accesses
    /// the destination window meanwhile.
    unsafe fn rdma_block_put<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        index: usize, //relative to inner
        buf: U,
        unmanaged: bool,
    ) -> Vec<RdmaHandle<T>> {
        let global_index = index + self.inner.offset;
        let buf = buf.into();
        let range = crate::utils::checked_transfer_range(index, buf.len(), self.len(), "array put");
        if range.is_empty() {
            return Vec::new();
        }
        let Some(start_pe) = self.inner.pe_for_dist_index(range.start) else {
            panic!("index out of bounds {:?} len {:?}", index, self.len());
        };
        let Some(end_pe) = self.inner.pe_for_dist_index(range.end - 1) else {
            panic!(
                "index out of bounds {:?} len {:?}",
                range.end - 1,
                self.len()
            );
        };
        let mut dist_index = global_index;
        let mut buf_index = 0;
        let mut rdma_requests = Vec::new();
        for pe in start_pe..=end_pe {
            let mut full_num_elems_on_pe = self.inner.orig_elem_per_pe;
            if pe < self.inner.orig_remaining_elems {
                full_num_elems_on_pe += 1;
            }
            let pe_full_start_index = self.inner.global_start_index_for_pe(pe);
            let offset = dist_index - pe_full_start_index;
            let len = std::cmp::min(full_num_elems_on_pe - offset, buf.len() - buf_index);
            if len > 0 {
                {
                    if unmanaged {
                        // SAFETY: the enclosing unsafe array operation requires a valid, stable source
                        // and exclusive destination access. The block mapping selects this PE's chunk;
                        // unmanaged source lifetime and completion remain the caller's responsibility.
                        unsafe {
                            self.mem_region.put_buffer_unmanaged(
                                self.world_pe(pe),
                                offset,
                                buf.sub_region(buf_index..(buf_index + len)),
                            )
                        };
                    } else {
                        // SAFETY: the enclosing operation supplies the transfer-access contract; this
                        // mapped chunk is borrowed from the retained input and moved into its request.
                        rdma_requests.push(unsafe {
                            self.mem_region.put_buffer(
                                self.world_pe(pe),
                                offset,
                                buf.sub_region(buf_index..(buf_index + len)),
                            )
                        })
                    }
                };
                buf_index += len;
                dist_index += len;
            }
        }
        rdma_requests
    }
    fn rdma_block_get_buffer(
        &self,
        index: usize, //relative to inner
        num_elems: usize,
    ) -> FuturesOrdered<RdmaGetBufferHandle<T>> {
        trace!("rdma_block_get_buffer index {index} num_elems {num_elems}");
        let global_index = index + self.inner.offset;
        let range = crate::utils::checked_transfer_range(index, num_elems, self.len(), "array get");
        if range.is_empty() {
            return FuturesOrdered::new();
        }
        let Some(start_pe) = self.inner.pe_for_dist_index(range.start) else {
            panic!("index out of bounds {:?} len {:?}", index, self.len());
        };
        let Some(end_pe) = self.inner.pe_for_dist_index(range.end - 1) else {
            panic!(
                "index out of bounds {:?} len {:?}",
                range.end - 1,
                self.len()
            );
        };
        let mut dist_index = global_index;
        let mut buf_index = 0;
        let mut rdma_requests = FuturesOrdered::new();
        trace!("rdma_block_get_buffer start pe {start_pe} end pe {end_pe}");
        for pe in start_pe..=end_pe {
            let mut full_num_elems_on_pe = self.inner.orig_elem_per_pe;
            if pe < self.inner.orig_remaining_elems {
                full_num_elems_on_pe += 1;
            }
            let pe_full_start_index = self.inner.global_start_index_for_pe(pe);
            let offset = dist_index - pe_full_start_index;
            let len = std::cmp::min(full_num_elems_on_pe - offset, num_elems - buf_index);
            if len > 0 {
                // SAFETY: the enclosing unsafe read requires stable, valid source elements; the
                // block mapping selects their registered segment and the request owns its result.
                let req = unsafe { self.mem_region.get_buffer(self.world_pe(pe), offset, len) };
                rdma_requests.push_back(req);
                buf_index += len;
                dist_index += len;
            }
        }
        rdma_requests
    }

    fn rdma_block_get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize, //relative to inner
        mut dst: LamellarBuffer<T, B>,
    ) -> FuturesOrdered<RdmaGetIntoBufferHandle<T, B>> {
        let global_index = index + self.inner.offset;
        let range = crate::utils::checked_transfer_range(index, dst.len(), self.len(), "array get");
        if range.is_empty() {
            return FuturesOrdered::new();
        }
        let Some(start_pe) = self.inner.pe_for_dist_index(range.start) else {
            panic!("index out of bounds {:?} len {:?}", index, self.len());
        };
        let Some(end_pe) = self.inner.pe_for_dist_index(range.end - 1) else {
            panic!(
                "index out of bounds {:?} len {:?}",
                range.end - 1,
                self.len()
            );
        };
        let mut dist_index = global_index;
        let mut buf_index = 0;
        let mut rdma_requests = FuturesOrdered::new();
        let orig_len = dst.len();
        for pe in start_pe..=end_pe {
            let mut full_num_elems_on_pe = self.inner.orig_elem_per_pe;
            if pe < self.inner.orig_remaining_elems {
                full_num_elems_on_pe += 1;
            }
            let pe_full_start_index = self.inner.global_start_index_for_pe(pe);
            let offset = dist_index - pe_full_start_index;
            let len = std::cmp::min(full_num_elems_on_pe - offset, orig_len - buf_index);
            if len > 0 {
                let dsts = dst.split(len);
                dst = dsts.1;
                // SAFETY: the enclosing read supplies stable source access and valid destination
                // ownership. split produced this disjoint destination token, retained by the request.
                let req = unsafe {
                    self.mem_region
                        .get_into_buffer(self.world_pe(pe), offset, dsts.0)
                };
                rdma_requests.push_back(req);
                buf_index += len;
                dist_index += len;
            }
        }
        rdma_requests
    }

    fn rdma_block_get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
        &self,
        index: usize, //relative to inner
        mut dst: LamellarBuffer<T, B>,
    ) {
        let global_index = index + self.inner.offset;
        let range = crate::utils::checked_transfer_range(index, dst.len(), self.len(), "array get");
        if range.is_empty() {
            return;
        }
        let Some(start_pe) = self.inner.pe_for_dist_index(range.start) else {
            panic!("index out of bounds {:?} len {:?}", index, self.len());
        };
        let Some(end_pe) = self.inner.pe_for_dist_index(range.end - 1) else {
            panic!(
                "index out of bounds {:?} len {:?}",
                range.end - 1,
                self.len()
            );
        };
        let mut dist_index = global_index;
        let mut buf_index = 0;
        let orig_len = dst.len();
        for pe in start_pe..=end_pe {
            let mut full_num_elems_on_pe = self.inner.orig_elem_per_pe;
            if pe < self.inner.orig_remaining_elems {
                full_num_elems_on_pe += 1;
            }
            let pe_full_start_index = self.inner.global_start_index_for_pe(pe);
            let offset = dist_index - pe_full_start_index;
            let len = std::cmp::min(full_num_elems_on_pe - offset, orig_len - buf_index);
            if len > 0 {
                let dsts = dst.split(len);
                dst = dsts.1;
                // SAFETY: the enclosing unmanaged read requires stable source access and a valid
                // destination until caller-arranged completion; splitting preserves its chunk range.
                unsafe {
                    self.mem_region
                        .get_into_buffer_unmanaged(self.world_pe(pe), offset, dsts.0)
                };
                buf_index += len;
                dist_index += len;
            }
        }
    }

    /// # Safety
    /// The caller is an unsafe put entry point and passes on its contract: `buf` is not written (locally or by RDMA)
    /// until the returned requests (or, when `unmanaged`, the caller's `wait_all`) complete, and nothing else accesses
    /// the destination window meanwhile.
    unsafe fn rdma_cyclic_put<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        index: usize, //global_index
        buf: U,
        unmanaged: bool,
    ) -> Vec<RdmaHandle<T>> {
        let global_index = index + self.inner.offset;
        let buf = buf.into();
        // ARR-6: the striping below never looks at the (sub-)array's length, so check the transfer first.
        crate::utils::checked_transfer_range(index, buf.len(), self.len(), "array put");
        let num_pes = self.inner.data.num_pes;
        let num_elems_pe = buf.len() / num_pes + 1; //we add plus one to ensure we allocate enough space
        let start_pe = global_index % num_pes;
        let mut rdma_requests = Vec::new();

        let mut pe_data = vec![Vec::with_capacity(num_elems_pe); num_pes];

        let pe_start_index = global_index / num_pes;

        // SAFETY: this fn's caller guarantees `buf` is not written until the put completes, which outlasts this
        // local striping copy.
        let src = unsafe { buf.as_slice() };
        //stripe the data across the PEs starting with start_pe
        for (i, pe) in (0..buf.len()).map(|i| (i, (start_pe + i) % num_pes)) {
            pe_data[pe].push(src[i]);
        }
        for (pe, data) in pe_data.into_iter().enumerate() {
            if !data.is_empty() {
                let mut pe_index = pe_start_index;
                if pe < start_pe {
                    pe_index += 1;
                }
                if unmanaged {
                    // SAFETY: the enclosing put requires exclusive destination access and caller-
                    // arranged unmanaged completion. data contains this PE's initialized cyclic shard.
                    unsafe {
                        self.mem_region
                            .put_buffer_unmanaged(self.world_pe(pe), pe_index, data);
                    }
                } else {
                    // SAFETY: the enclosing put supplies the destination contract; the mapped,
                    // initialized shard moves into the managed request's existing ownership path.
                    let req = unsafe {
                        self.mem_region
                            .put_buffer(self.world_pe(pe), pe_index, data)
                    };
                    rdma_requests.push(req);
                }
            }
        }

        rdma_requests
    }

    fn rdma_cyclic_get_buffer(
        &self,
        index: usize, //global_index
        num_elems: usize,
    ) -> FuturesOrdered<RdmaGetBufferHandle<T>> {
        // ARR-6: the shard arithmetic below never looks at the (sub-)array's length, so check the transfer first.
        crate::utils::checked_transfer_range(index, num_elems, self.len(), "array get");
        let global_index = index + self.inner.offset;
        let num_pes = self.inner.data.num_pes;
        let start_pe = global_index % num_pes;
        let num_elems_pe = num_elems / num_pes; //we add plus one to ensure we allocate enough space
        let pe_start_index = global_index / num_pes;
        let mut rdma_requests = FuturesOrdered::new();
        let remainder = num_elems % num_pes;
        for offset in 0..std::cmp::min(num_elems, num_pes) {
            let pe = (start_pe + offset) % num_pes;
            let mut pe_index = pe_start_index;
            if pe < start_pe {
                pe_index += 1;
            }
            let mut pe_num_elems = num_elems_pe;
            if offset < remainder {
                pe_num_elems += 1;
            }
            // SAFETY: the enclosing read requires valid, stable source elements. Cyclic mapping
            // selects this PE's shard and the returned request owns its receive/result allocation.
            let req = unsafe {
                self.mem_region
                    .get_buffer(self.world_pe(pe), pe_index, pe_num_elems)
            };
            rdma_requests.push_back(req);
        }
        rdma_requests
    }

    pub(crate) fn pes_for_range(
        &self,
        index: usize,
        len: usize,
    ) -> Box<dyn Iterator<Item = usize>> {
        self.inner.pes_for_range(index, len)
    }

    pub(crate) fn num_elements_on_pe_for_range(
        &self,
        pe: usize,
        start_index: usize,
        len: usize,
    ) -> Option<usize> {
        self.inner
            .num_elements_on_pe_for_range(pe, start_index, len)
    }

    // #[doc(alias("One-sided", "onesided"))]
    // /// Performs a raw RDMA "Put" of the data in the specified buffer into this array starting from the provided index
    // ///
    // /// The length of the Put is dictated by the length of the buffer.
    // ///
    // /// The runtime provides no internal mechanism to check for completion when using this call.
    // /// i.e. this means the users themselves will be responsible for determining when the transfer is complete
    // ///
    // /// # Warning
    // /// This is a low-level API, unless you are very confident in low level distributed memory access it is highly recommended
    // /// you use a safe Array type and utilize the LamellarArray load/store operations instead.
    // ///
    // /// # Safety
    // /// This call is always unsafe as mutual exclusitivity is not enforced, i.e. many other reader/writers can exist simultaneously.
    // /// Additionally, when this call returns the data buffer is safe to reuse, but the data may or may not have been delivered to the remote memory
    // ///
    // /// # One-sided Operation
    // /// the calling PE initaites the remote transfer
    // ///
    // /// # Examples
    // ///```
    // /// use lamellar::array::prelude::*;
    // /// use lamellar::memregion::prelude::*;
    // ///
    // /// let world = LamellarWorldBuilder::new().build();
    // /// let my_pe = world.my_pe();
    // /// let array = UnsafeArray::<usize>::new(&world,12,Distribution::Block).block();
    // /// let buf = world.alloc_one_sided_mem_region::<usize>(12);
    // /// let buf_len = buf.len();
    // /// unsafe {
    // ///     let _ = array.dist_iter_mut().for_each(move |elem| *elem = buf_len).spawn(); //we will used this val as completion detection
    // ///     for (i,elem) in buf.as_mut_slice()
    // ///                          .expect("we just created it so we know its local")
    // ///                          .iter_mut()
    // ///                          .enumerate(){ //initialize mem_region
    // ///         *elem = i;
    // ///     }
    // /// }
    // /// array.wait_all();
    // /// array.barrier();
    // /// println!("PE{my_pe} array data: {:?}",unsafe{array.local_data()});
    // /// if my_pe == 0 { //only perfrom the transfer from one PE
    // ///     unsafe {array.put_unchecked(0,&buf);}
    // ///     println!();
    // /// }
    // /// // wait for the data to show up
    // /// for elem in unsafe{array.local_data()}{
    // ///     while *elem == buf.len(){
    // ///         std::thread::yield_now();
    // ///     }
    // /// }
    // ///
    // /// println!("PE{my_pe} array data: {:?}",unsafe{array.local_data()});
    // ///```
    // /// Possible output on A 4 PE system (ordering with respect to PEs may change)
    // ///```text
    // /// PE0: array data [12,12,12]
    // /// PE1: array data [12,12,12]
    // /// PE2: array data [12,12,12]
    // /// PE3: array data [12,12,12]
    // ///
    // /// PE0: array data [0,1,2]
    // /// PE1: array data [3,4,5]
    // /// PE2: array data [6,7,8]
    // /// PE3: array data [9,10,11]
    // ///```
    // pub unsafe fn put<U: TeamTryInto<LamellarArrayRdmaInput<T>> + LamellarRead>(
    //     &self,
    //     index: usize,
    //     buf: U,
    // ) -> ArrayRdmaHandle<T> {
    //     match buf.team_try_into(&self.inner.data.team.team()) {
    //         Ok(buf) => {
    //             let inner_handle = match self.inner.distribution {
    //                 Distribution::Block => self.block_op(ArrayRdmaCmd::Put, index, buf),
    //                 Distribution::Cyclic => self.cyclic_op(ArrayRdmaCmd::Put, index, buf),
    //             };
    //             ArrayRdmaHandle {
    //                 array: self.as_lamellar_byte_array(),
    //                 reqs: inner_handle,
    //                 spawned: false,
    //             }
    //         }
    //         Err(_) => ArrayRdmaHandle {
    //             array: self.as_lamellar_byte_array(),
    //             reqs: InnerRdmaHandle::Am(VecDeque::new()),
    //             spawned: false,
    //         },
    //     }
    // }

    // #[doc(alias("One-sided", "onesided"))]
    // /// Performs a raw RDMA "Get" of the data in this array starting at the provided index into the specified buffer
    // ///
    // /// The length of the Get is dictated by the length of the buffer.
    // ///
    // /// The runtime provides no internal mechanism to check for completion when using this call.
    // /// i.e. this means the users themselves will be responsible for determining when the transfer is complete
    // ///
    // /// # Safety
    // /// This call is always unsafe as mutual exclusitivity is not enforced, i.e. many other reader/writers can exist simultaneously.
    // /// Additionally, when this call returns the underlying fabric provider may or may not have already copied the data buffer
    // ///
    // /// # One-sided Operation
    // /// the calling PE initaites the remote transfer
    // ///
    // /// # Examples
    // ///```
    // /// use lamellar::array::prelude::*;
    // /// use lamellar::memregion::prelude::*;
    // ///
    // /// let world = LamellarWorldBuilder::new().build();
    // /// let my_pe = world.my_pe();
    // /// let array = UnsafeArray::<usize>::new(&world,12,Distribution::Block).block();
    // /// let buf = world.alloc_one_sided_mem_region::<usize>(12);
    // /// unsafe {
    // ///     let _ = array.dist_iter_mut().enumerate().for_each(|(i,elem)| *elem = i).spawn();
    // ///     for elem in buf.as_mut_slice()
    // ///                          .expect("we just created it so we know its local") { //initialize mem_region
    // ///         *elem = buf.len(); //we will used this val as completion detection
    // ///     }
    // /// }
    // /// array.wait_all();
    // /// array.barrier();
    // /// println!("PE{my_pe} array data: {:?}",unsafe{buf.as_slice().unwrap()});
    // /// if my_pe == 0 { //only perfrom the transfer from one PE
    // ///     unsafe {array.get(0,&buf)};
    // ///     println!();
    // /// }
    // /// // wait for the data to show up
    // /// for elem in unsafe{buf.as_slice().unwrap()}{
    // ///     while *elem == buf.len(){
    // ///         std::thread::yield_now();
    // ///     }
    // /// }
    // ///
    // /// println!("PE{my_pe} buf data: {:?}",unsafe{buf.as_slice().unwrap()});
    // ///```
    // /// Possible output on A 4 PE system (ordering with respect to PEs may change)
    // ///```text
    // /// PE0: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE1: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE2: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE3: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // ///
    // /// PE1: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE2: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE3: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE0: buf data [0,1,2,3,4,5,6,7,8,9,10,11] //we only did the "get" on PE0, also likely to be printed last since the other PEs do not wait for PE0 in this example
    // ///```
    // pub unsafe fn get_buffer<U: TeamTryInto<LamellarArrayRdmaOutput<T>>>(
    //     &self,
    //     index: usize,
    //     buf: U,
    // ) -> ArrayRdmaHandle<T> {
    //     match buf.team_try_into(&self.inner.data.team.team()) {
    //         Ok(buf) => {
    //             let inner_handle = match self.inner.distribution {
    //                 Distribution::Block => self.block_op(ArrayRdmaCmd::Get(false), index, buf),
    //                 Distribution::Cyclic => self.cyclic_op(ArrayRdmaCmd::Get(false), index, buf),
    //             };
    //             ArrayRdmaHandle {
    //                 array: self.as_lamellar_byte_array(),
    //                 reqs: inner_handle,
    //                 spawned: false,
    //             }
    //         }
    //         Err(_) => ArrayRdmaHandle {
    //             array: self.as_lamellar_byte_array(),
    //             reqs: InnerRdmaHandle::Am(VecDeque::new()),
    //             spawned: false,
    //         },
    //     }
    // }

    // #[doc(alias("One-sided", "onesided"))]
    // /// Performs an (active message based) "Get" of the data in this array starting at the provided index into the specified buffer
    // ///
    // /// The length of the Get is dictated by the length of the buffer.
    // ///
    // /// This call returns a future that can be awaited to determine when the `put` has finished
    // ///
    // /// # Safety
    // /// This call is always unsafe as mutual exclusitivity is not enforced, i.e. many other reader/writers can exist simultaneously.
    // /// Additionally, when this call returns the underlying fabric provider may or may not have already copied the data buffer
    // ///
    // /// # One-sided Operation
    // /// the calling PE initaites the remote transfer
    // ///
    // /// # Examples
    // ///```
    // /// use lamellar::array::prelude::*;
    // /// use lamellar::memregion::prelude::*;
    // ///
    // /// let world = LamellarWorldBuilder::new().build();
    // /// let my_pe = world.my_pe();
    // /// let array = UnsafeArray::<usize>::new(&world,12,Distribution::Block).block();
    // /// let buf = world.alloc_one_sided_mem_region::<usize>(12);
    // /// unsafe {
    // ///     let _ = array.dist_iter_mut().enumerate().for_each(|(i,elem)| *elem = i).spawn(); //we will used this val as completion detection
    // ///     for elem in buf.as_mut_slice()
    // ///                          .expect("we just created it so we know its local") { //initialize mem_region
    // ///         *elem = buf.len();
    // ///     }
    // ///     array.wait_all();
    // ///     array.barrier();
    // ///     println!("PE{my_pe} array data: {:?}",unsafe{buf.as_slice().unwrap()});
    // ///     if my_pe == 0 { //only perfrom the transfer from one PE
    // ///          println!();
    // ///         let req = array.get(0,&buf);
    // ///         world.block_on(req);
    // ///     }
    // ///     println!("PE{my_pe} buf data: {:?}",unsafe{buf.as_slice().unwrap()});
    // /// }
    // ///```
    // /// Possible output on A 4 PE system (ordering with respect to PEs may change)
    // ///```text
    // /// PE0: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE1: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE2: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE3: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // ///
    // /// PE1: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE2: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE3: buf data [12,12,12,12,12,12,12,12,12,12,12,12]
    // /// PE0: buf data [0,1,2,3,4,5,6,7,8,9,10,11] //we only did the "get" on PE0, also likely to be printed last since the other PEs do not wait for PE0 in this example
    // ///```
    // //#[tracing::instrument(skip_all, level = "debug")]
    // pub unsafe fn get<U>(&self, index: usize, buf: U) -> ArrayRdmaHandle<T>
    // where
    //     U: TeamTryInto<LamellarArrayRdmaOutput<T>>,
    // {
    //     trace!("array get {:?}", index);
    //     match buf.team_try_into(&self.inner.data.team.team()) {
    //         Ok(buf) => self.internal_get(index, buf),
    //         Err(_) => ArrayRdmaHandle {
    //             array: self.as_lamellar_byte_array(),
    //             reqs: InnerRdmaHandle::Am(VecDeque::new()),
    //             spawned: false,
    //         },
    //     }
    // }

    // pub(crate) unsafe fn internal_at(&self, index: usize) -> ArrayAtHandle<T> {
    //     // let team = self.team_rt();
    //     // let buf: OneSidedMemoryRegion<T> = team.alloc_one_sided_mem_region(1);
    //     // self.blocking_get(index, &buf);
    //     let (pe, offset) = self
    //         .pe_and_offset_for_global_index(index)
    //         .expect("index out of bounds in LamellarArray at");
    //     ArrayAtHandle {
    //         array: self.as_lamellar_byte_array(),
    //         state: ArrayAtHandleState::Rdma(self.inner.data.mem_region.get(self.world_pe(pe), offset)),
    //     }
    // }

    // #[doc(alias("One-sided", "onesided"))]
    // /// Retrieves the element in this array located at the specified `index`
    // ///
    // /// This call returns a future that can be awaited to retrieve to requested element
    // ///
    // /// # Safety
    // /// This call is always unsafe as mutual exclusitivity is not enforced, i.e. many other reader/writers can exist simultaneously.
    // /// Additionally, when this call returns the underlying fabric provider may or may not have already copied the data buffer
    // ///
    // /// # One-sided Operation
    // /// the calling PE initaites the remote transfer
    // ///
    // /// # Examples
    // ///```
    // /// use lamellar::array::prelude::*;
    // /// use lamellar::memregion::prelude::*;
    // ///
    // /// let world = LamellarWorldBuilder::new().build();
    // /// let my_pe = world.my_pe();
    // /// let num_pes = world.num_pes();
    // /// let array = UnsafeArray::<usize>::new(&world,12,Distribution::Block).block();
    // /// unsafe {
    // ///     let _ = array.dist_iter_mut().enumerate().for_each(move|(i,elem)| *elem = my_pe).spawn(); //we will used this val as completion detection
    // ///     array.wait_all();
    // ///     array.barrier();
    // ///     println!("PE{my_pe} array data: {:?}",unsafe{array.local_data()});
    // ///     let index = ((my_pe+1)%num_pes) * array.num_elems_local(); // get first index on PE to the right (with wrap arround)
    // ///     let at_req = array.at(index);
    // ///     let val = array.block_on(at_req);
    // ///     println!("PE{my_pe} array[{index}] = {val}");
    // /// }
    // ///```
    // /// Possible output on A 4 PE system (ordering with respect to PEs may change)
    // ///```text
    // /// PE0: buf data [0,0,0]
    // /// PE1: buf data [1,1,1]
    // /// PE2: buf data [2,2,2]
    // /// PE3: buf data [3,3,3]
    // ///
    // /// PE0: array[3] = 1
    // /// PE1: array[6] = 2
    // /// PE2: array[9] = 3
    // /// PE3: array[0] = 0
    // ///```
    // pub unsafe fn at(&self, index: usize) -> ArrayAtHandle<T> {
    //     self.internal_at(index)
    // }
}

// impl<T: Dist> LamellarArrayInternalGet<T> for UnsafeArray<T> {
//     unsafe fn internal_get<U: Into<LamellarMemoryRegion<T>>>(
//         &self,
//         index: usize,
//         buf: U,
//     ) -> ArrayRdmaHandle<T> {
//         let buf = buf.into();
//         let reqs = if buf.len() * std::mem::size_of::<T>() > config().am_size_threshold {
//             match self.inner.distribution {
//                 Distribution::Block => self.block_op(ArrayRdmaCmd::GetAm, index, buf),
//                 Distribution::Cyclic => self.cyclic_op(ArrayRdmaCmd::GetAm, index, buf),
//             }
//         } else {
//             let req = self.spawn_am_local(InitSmallGetAm {
//                 array: self.clone(),
//                 index: index,
//                 buf: buf,
//             });
//             let mut reqs = VecDeque::new();
//             reqs.push_back(req.into());
//             InnerRdmaHandle::from_am_reqs(reqs)
//         };
//         ArrayRdmaHandle {
//             array: self.as_lamellar_byte_array(),
//             reqs: reqs,
//             spawned: false,
//         }
//     }

//     unsafe fn internal_at(&self, index: usize) -> ArrayAtHandle<T> {
//         self.internal_at(index)
//     }
// }

impl<T: Dist> UnsafeArray<T> {
    #[doc(alias("One-sided", "onesided"))]
    /// Performs a one-sided RDMA put of a single element into the array at the given global `index`.
    ///
    /// The element is written to whichever PE owns that index according to the array's [`Distribution`].
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed to drive the transfer.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced; concurrent reads or writes to the same location invoke
    /// undefined behaviour. `index` must be within bounds of the global array.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes, Distribution::Block).block();
    ///
    /// // PE 0 writes its PE index into every element of the array
    /// if my_pe == 0 {
    ///     for i in 0..array.len() {
    ///         unsafe { array.put(i, my_pe).block(); }
    ///     }
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    pub unsafe fn put(&self, index: usize, data: T) -> ArrayRdmaPutHandle<T> {
        // SAFETY: this public unsafe entry requires a valid destination index and exclusion of
        // conflicting accesses; the sealed operation preserves that contract and owns the value.
        unsafe { <Self as LamellarRdmaPut<T>>::put(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget one-sided RDMA put of a single element at the given global `index`.
    ///
    /// No completion handle is returned; use [`UnsafeArray::wait_all`] or a barrier to ensure
    /// the transfer is complete before accessing the destination.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `index` must be within bounds of the global array.
    /// The data value must remain valid until the NIC completes the transfer.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes, Distribution::Block).block();
    ///
    /// if my_pe == 0 {
    ///     for i in 0..array.len() {
    ///         unsafe { array.put_unmanaged(i, my_pe); }
    ///     }
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    pub unsafe fn put_unmanaged(&self, index: usize, data: T) {
        // SAFETY: the caller supplies this unmanaged put's range, exclusion and completion
        // requirements; the existing sealed operation receives exactly the same arguments.
        unsafe { <Self as LamellarRdmaPut<T>>::put_unmanaged(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a one-sided RDMA put of a buffer into the array starting at global `index`.
    ///
    /// The buffer length determines how many elements are transferred; the runtime automatically
    /// distributes writes across PEs according to the array's [`Distribution`].
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. The index range `index..index+buf.len()` must be within
    /// bounds of the global array.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(10);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// // PE 0 writes its 10-element buffer into the first 10 elements of the array
    /// if my_pe == 0 {
    ///     unsafe { array.put_buffer(0, &src).block(); }
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    pub unsafe fn put_buffer<U: Into<MemregionRdmaInput<T>>>(
        &self,
        index: usize,
        buf: U,
    ) -> ArrayRdmaPutHandle<T> {
        // SAFETY: the caller requires a valid destination range and excludes conflicting access;
        // the input is converted and moved into the unchanged managed transfer path.
        unsafe { <Self as LamellarRdmaPut<T>>::put_buffer(self, index, buf.into(), Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget one-sided RDMA put of a buffer starting at global `index`.
    ///
    /// No completion handle is returned; use [`UnsafeArray::wait_all`] or a barrier to ensure
    /// all transfers are complete before accessing the destination.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. The index range `index..index+buf.len()` must be within
    /// bounds of the global array. The source buffer must remain valid until the NIC completes
    /// the transfer.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(10);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// if my_pe == 0 {
    ///     unsafe { array.put_buffer_unmanaged(0, &src); }
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    pub unsafe fn put_buffer_unmanaged<U: Into<MemregionRdmaInput<T>>>(
        &self,
        index: usize,
        buf: U,
    ) {
        // SAFETY: the caller supplies the valid range, exclusive destination access and source
        // lifetime through unmanaged completion; forwarding does not change those obligations.
        unsafe {
            <Self as LamellarRdmaPut<T>>::put_buffer_unmanaged(self, index, buf.into(), Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a one-sided RDMA put of a single element directly to PE `pe` at `offset` within
    /// that PE's local segment of the array.
    ///
    /// Unlike [`put`][UnsafeArray::put], this bypasses the global-index distribution logic and
    /// addresses the target PE and offset directly.
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `pe` must be a valid PE index and `offset` must be within
    /// bounds of that PE's local memory region.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    ///
    /// // PE 0 writes 42 directly into PE 1's local offset 0
    /// if my_pe == 0 && num_pes > 1 {
    ///     unsafe { array.put_pe(1, 0, 42).block(); }
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn put_pe(&self, pe: usize, offset: usize, data: T) -> ArrayRdmaPutHandle<T> {
        self.reject_per_pe_call_on_sub_array("UnsafeArray::put_pe");
        // SAFETY: after the whole-array guard, the unsafe caller supplies a valid PE/region
        // offset and excludes conflicting accesses; the managed request owns its scalar operand.
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget one-sided RDMA put of a single element directly to PE `pe`
    /// at `offset`.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `pe` must be a valid PE index and `offset` must be within
    /// bounds of that PE's local memory region. The data value must remain valid until the NIC
    /// completes the transfer.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    ///
    /// if my_pe == 0 && num_pes > 1 {
    ///     unsafe { array.put_pe_unmanaged(1, 0, 42); }
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn put_pe_unmanaged(&self, pe: usize, offset: usize, data: T) {
        self.reject_per_pe_call_on_sub_array("UnsafeArray::put_pe_unmanaged");
        // SAFETY: the guard runs first; the caller supplies the per-PE bounds, exclusion and
        // existing unmanaged lifetime/completion contract. No coordinate transformation is added.
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe_unmanaged(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a one-sided RDMA put of a buffer directly to PE `pe` starting at `offset` within
    /// that PE's local segment of the array.
    ///
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `pe` must be a valid PE index and
    /// `offset..offset+buf.len()` must be within bounds of that PE's local memory region.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(5);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// if my_pe == 0 && num_pes > 1 {
    ///     unsafe { array.put_pe_buffer(1, 0, &src).block(); }
    /// }
    /// array.wait_all();
    /// array.barrier();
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
        self.reject_per_pe_call_on_sub_array("UnsafeArray::put_pe_buffer");
        // SAFETY: the guarded unsafe call requires this PE's range to be valid and excludes
        // conflicting destination access. The same owned input reaches the managed transfer.
        unsafe { <Self as LamellarRdmaPut<T>>::put_pe_buffer(self, pe, offset, buf.into(), Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget one-sided RDMA put of a buffer directly to PE `pe` at `offset`.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `pe` must be a valid PE index and
    /// `offset..offset+buf.len()` must be within bounds of that PE's local memory region.
    /// The source buffer must remain valid until the NIC completes the transfer.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(5);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// if my_pe == 0 && num_pes > 1 {
    ///     unsafe { array.put_pe_buffer_unmanaged(1, 0, &src); }
    /// }
    /// array.wait_all();
    /// array.barrier();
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
        self.reject_per_pe_call_on_sub_array("UnsafeArray::put_pe_buffer_unmanaged");
        // SAFETY: the guard excludes proper windows; the caller guarantees the per-PE range,
        // access exclusion and stable source through caller-arranged unmanaged completion.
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
    /// Broadcasts a single element to all PEs at `offset` within each PE's local segment of the array.
    ///
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `offset` must be within bounds of every PE's local
    /// memory region.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    ///
    /// // PE 0 writes 42 into offset 0 on every PE's local segment
    /// if my_pe == 0 {
    ///     unsafe { array.put_all(0, 42).block(); }
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn put_all(&self, offset: usize, data: T) -> ArrayRdmaPutHandle<T> {
        self.reject_per_pe_call_on_sub_array("UnsafeArray::put_all");
        // SAFETY: the guarded caller requires this region offset valid on every target PE and
        // excludes conflicting destination access; the existing request owns the scalar input.
        unsafe { <Self as LamellarRdmaPut<T>>::put_all(self, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Fire-and-forget broadcast of a single element to all PEs at `offset`.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `offset` must be within bounds of every PE's local
    /// memory region. The data value must remain valid until all NIC transfers complete.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    ///
    /// if my_pe == 0 {
    ///     unsafe { array.put_all_unmanaged(0, 42); }
    /// }
    /// array.wait_all();
    /// array.barrier();
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn put_all_unmanaged(&self, offset: usize, data: T) {
        self.reject_per_pe_call_on_sub_array("UnsafeArray::put_all_unmanaged");
        // SAFETY: after the guard, the caller supplies all-target bounds/exclusion and the
        // existing unmanaged completion contract; forwarding adds no synchronization or remapping.
        unsafe { <Self as LamellarRdmaPut<T>>::put_all_unmanaged(self, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Broadcasts a buffer to all PEs starting at `offset` within each PE's local segment of the array.
    ///
    /// Returns an [`ArrayRdmaPutHandle`] that must be `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `offset..offset+buf.len()` must be within bounds of
    /// every PE's local memory region.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(5);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// // PE 0 broadcasts src into offset 0 on every PE's local segment
    /// if my_pe == 0 {
    ///     unsafe { array.put_all_buffer(0, &src).block(); }
    /// }
    /// array.wait_all();
    /// array.barrier();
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
        self.reject_per_pe_call_on_sub_array("UnsafeArray::put_all_buffer");
        // SAFETY: the guarded caller supplies a valid destination range on every PE and excludes
        // conflicting accesses; the buffer input is retained by the existing managed request.
        unsafe { <Self as LamellarRdmaPut<T>>::put_all_buffer(self, offset, buf.into(), Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Fire-and-forget broadcast of a buffer to all PEs starting at `offset`.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `offset..offset+buf.len()` must be within bounds of
    /// every PE's local memory region. The source buffer must remain valid until all NIC transfers
    /// complete.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// let src = world.alloc_one_sided_mem_region::<usize>(5);
    /// unsafe { for elem in src.as_mut_slice() { *elem = my_pe; } }
    ///
    /// if my_pe == 0 {
    ///     unsafe { array.put_all_buffer_unmanaged(0, &src); }
    /// }
    /// array.wait_all();
    /// array.barrier();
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
        self.reject_per_pe_call_on_sub_array("UnsafeArray::put_all_buffer_unmanaged");
        // SAFETY: this guarded unsafe entry requires all-target range/access validity and source
        // storage through caller-arranged completion, exactly as the sealed unmanaged operation.
        unsafe {
            <Self as LamellarRdmaPut<T>>::put_all_buffer_unmanaged(self, offset, buf.into(), Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a one-sided RDMA get of a single element at the given global `index`.
    ///
    /// Returns an [`ArrayRdmaGetHandle`] that resolves to `T` when `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced; concurrent writes to the same location invoke undefined
    /// behaviour. `index` must be within bounds of the global array.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// // Every PE reads the element owned by PE 0
    /// let val = unsafe { array.get(0).block() };
    /// println!("PE{my_pe} got array[0] = {val}");
    ///```
    pub unsafe fn get(&self, index: usize) -> ArrayRdmaGetHandle<T> {
        // SAFETY: the unsafe caller supplies a valid global index and stable initialized source;
        // the unchanged sealed path maps it and retains its scalar receive through completion.
        unsafe { <Self as LamellarRdmaGet<T>>::get(self, index, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously gets a single element at the given global `index`, blocking until the
    /// transfer completes.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `index` must be within bounds of the global array.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// let val = unsafe { array.blocking_get(0) };
    /// println!("PE{my_pe} got array[0] = {val}");
    ///```
    pub unsafe fn blocking_get(&self, index: usize) -> T {
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            // SAFETY: the checked global-index mapping identifies this region element; the caller
            // excludes source writes and the lower blocking operation completes its receive.

            unsafe { self.mem_region.blocking_get(self.world_pe(pe), offset) }
        } else {
            panic!("index out of bounds in LamellarArray put");
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a one-sided RDMA get of `num_elems` elements starting at global `index`.
    ///
    /// The runtime handles cross-PE distribution automatically. Returns an
    /// [`ArrayRdmaGetBufferHandle`] that resolves to `Vec<T>` when `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. The range `index..index+num_elems` must be within
    /// bounds of the global array.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// // Fetch the first 10 elements of the global array into a Vec
    /// let data = unsafe { array.get_buffer(0, 10).block() };
    /// println!("PE{my_pe} first 10 elements: {:?}", data);
    ///```
    pub unsafe fn get_buffer(&self, index: usize, num_elems: usize) -> ArrayRdmaGetBufferHandle<T> {
        // SAFETY: the enclosing unsafe read supplies a valid stable source range; the existing
        // managed request owns the receive shards and their completion/result assembly.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer(self, index, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously gets `num_elems` elements starting at global `index`, blocking until the
    /// transfer completes.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. The range `index..index+num_elems` must be within
    /// bounds of the global array.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// // Fetch the first 10 elements of the global array into a Vec
    /// let data = unsafe { array.blocking_get_buffer(0, 10) };
    /// println!("PE{my_pe} first 10 elements: {:?}", data);
    ///```
    pub unsafe fn blocking_get_buffer(&self, index: usize, num_elems: usize) -> Vec<T> {
        // SAFETY: the unsafe caller provides stable initialized source data in the requested
        // range; the unchanged blocking path waits before returning its owned result.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get_buffer(self, index, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a one-sided RDMA get of elements starting at global `index` into the provided
    /// pre-allocated [`LamellarBuffer`].
    ///
    /// The number of elements transferred equals `data.len()`. Returns an
    /// [`ArrayRdmaGetIntoBufferHandle`] that must be `spawn()`ed or `block()`ed.
    /// Use [`LamellarBuffer::from_vec`] to wrap an owned `Vec` as the destination buffer.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. The range `index..index+data.len()` must be within
    /// bounds of the global array and `data` must be large enough to hold all results.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// // Use a Vec as the destination buffer
    /// let dst: Vec<usize> = vec![0usize; 10];
    /// let mut buf = LamellarBuffer::from_vec(&world, dst);
    /// let handle = buf.split_off(0);
    /// unsafe { array.get_into_buffer(0, handle).block() };
    /// let result = buf.try_unwrap().expect("no other references exist");
    /// println!("PE{my_pe} first 10 elements: {:?}", result);
    ///```
    pub unsafe fn get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) -> ArrayRdmaGetIntoBufferHandle<T, B> {
        // SAFETY: the enclosing unsafe entry supplies the source/destination access and range
        // contract; the same token follows the managed receive path through completion.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously gets elements starting at global `index` into the provided pre-allocated
    /// [`LamellarBuffer`], blocking until the transfer completes.
    ///
    /// The number of elements transferred equals `data.len()`.
    /// Use [`LamellarBuffer::from_vec`] to wrap an owned `Vec` as the destination buffer.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. The range `index..index+data.len()` must be within
    /// bounds of the global array and `data` must be large enough to hold all results.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// let dst: Vec<usize> = vec![0usize; 10];
    /// let buf = LamellarBuffer::from_vec(&world, dst);
    /// unsafe { array.blocking_get_into_buffer(0, buf); }
    ///```
    pub unsafe fn blocking_get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) {
        // SAFETY: the caller upholds this read's source/destination range and alias contracts;
        // the lower blocking path completes before releasing the consumed destination token.
        unsafe { <Self as LamellarRdmaGet<T>>::blocking_get_into_buffer(self, index, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget one-sided RDMA get into the provided [`LamellarBuffer`].
    ///
    /// No completion handle is returned; use [`UnsafeArray::wait_all`] or a barrier to determine
    /// when the transfer is complete before reading from `data`.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. The range `index..index+data.len()` must be within
    /// bounds of the global array. `data` must remain valid until the transfer completes.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// let dst: Vec<usize> = vec![0usize; 10];
    /// let buf = LamellarBuffer::from_vec(&world, dst);
    /// unsafe { array.get_into_buffer_unmanaged(0, buf); }
    /// world.wait_all();
    /// world.barrier();
    ///```
    pub unsafe fn get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
    ) {
        // SAFETY: the unsafe caller supplies valid/stable source data and destination storage
        // through caller-arranged completion. No unmanaged completion behavior changes here.
        unsafe {
            <Self as LamellarRdmaGet<T>>::get_into_buffer_unmanaged(self, index, data, Sealed)
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a one-sided RDMA get of a single element directly from PE `pe` at `offset` within
    /// that PE's local segment of the array.
    ///
    /// Unlike [`get`][UnsafeArray::get], this bypasses the global-index distribution logic.
    /// Returns an [`ArrayRdmaGetHandle`] that resolves to `T` when `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `pe` must be a valid PE index and `offset` must be within
    /// bounds of that PE's local memory region.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// // Read PE 0's first local element directly
    /// let val = unsafe { array.get_pe(0, 0).block() };
    /// println!("PE{my_pe} read PE0[0] = {val}");
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn get_pe(&self, pe: usize, offset: usize) -> ArrayRdmaGetHandle<T> {
        self.reject_per_pe_call_on_sub_array("UnsafeArray::get_pe");
        // SAFETY: the whole-array guard runs first; the caller supplies valid region-relative
        // PE/offset coordinates and excludes source writes through managed receive completion.
        unsafe { <Self as LamellarRdmaGet<T>>::get_pe(self, pe, offset, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously gets a single element from PE `pe` at `offset`, blocking until the transfer
    /// completes.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `pe` must be a valid PE index and `offset` must be within
    /// bounds of that PE's local memory region.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// let val = unsafe { array.blocking_get_pe(0, 0) };
    /// println!("PE{my_pe} read PE0[0] = {val}");
    ///```
    ///
    /// # Panics
    /// Panics if called on a sub-array handle that does not cover the whole array: per-PE offsets are
    /// not supported on sub-arrays. Call this on the parent array instead.
    #[track_caller]
    pub unsafe fn blocking_get_pe(&self, pe: usize, offset: usize) -> T {
        self.reject_per_pe_call_on_sub_array("UnsafeArray::blocking_get_pe");
        // SAFETY: the enclosing unsafe entry supplies valid region coordinates and stable source
        // access; this unchanged lower operation returns after completing its scalar receive.
        unsafe { self.mem_region.blocking_get(self.world_pe(pe), offset) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a one-sided RDMA get of `num_elems` elements from PE `pe` starting at `offset`.
    ///
    /// Returns an [`ArrayRdmaGetBufferHandle`] that resolves to `Vec<T>` when `spawn()`ed or `block()`ed.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `pe` must be a valid PE index and
    /// `offset..offset+num_elems` must be within bounds of that PE's local memory region.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// // Fetch 5 elements starting at PE 0's local offset 0
    /// let data = unsafe { array.get_buffer_pe(0, 0, 5).block() };
    /// println!("PE{my_pe} PE0 data[0..5]: {:?}", data);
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
        self.reject_per_pe_call_on_sub_array("UnsafeArray::get_buffer_pe");
        // SAFETY: the guarded caller provides this PE's valid source range and excludes writers;
        // the lower managed operation keeps its owned receive storage alive through completion.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer_pe(self, pe, offset, num_elems, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously gets `num_elems` elements from PE `pe` starting at `offset`, blocking until
    /// the transfer completes.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `pe` must be a valid PE index and
    /// `offset..offset+num_elems` must be within bounds of that PE's local memory region.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// // Fetch 5 elements starting at PE 0's local offset 0
    /// let data = unsafe { array.blocking_get_buffer_pe(0, 0, 5) };
    /// println!("PE{my_pe} PE0 data[0..5]: {:?}", data);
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
        self.reject_per_pe_call_on_sub_array("UnsafeArray::blocking_get_buffer_pe");
        // SAFETY: after the guard the caller guarantees the PE's source range/access; lower
        // blocking completion precedes returning the owned result. Offsets remain region-relative.
        unsafe {
            <Self as LamellarRdmaGet<T>>::blocking_get_buffer_pe(
                self, pe, offset, num_elems, Sealed,
            )
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a one-sided RDMA get from PE `pe` at `offset` into the provided pre-allocated
    /// [`LamellarBuffer`].
    ///
    /// The number of elements transferred equals `data.len()`. Returns an
    /// [`ArrayRdmaGetIntoBufferHandle`] that must be `spawn()`ed or `block()`ed.
    /// Use [`LamellarBuffer::from_one_sided_memory_region`] or [`LamellarBuffer::from_vec`] to
    /// construct the destination buffer.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `pe` must be a valid PE index and
    /// `offset..offset+data.len()` must be within bounds of that PE's local memory region.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// let dst = world.alloc_one_sided_mem_region::<usize>(5);
    /// let buf = unsafe { LamellarBuffer::from_one_sided_memory_region(dst.clone()) };
    /// unsafe { array.get_into_buffer_pe(0, 0, buf).block(); }
    /// println!("PE{my_pe} PE0 data[0..5]: {:?}", unsafe { dst.as_slice() });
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
        self.reject_per_pe_call_on_sub_array("UnsafeArray::get_into_buffer_pe");
        // SAFETY: the guarded unsafe entry requires valid source and destination ranges/access;
        // the consumed destination token follows the unchanged managed request ownership path.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer_pe(self, pe, offset, data, Sealed) }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Synchronously gets from PE `pe` at `offset` into the provided pre-allocated
    /// [`LamellarBuffer`], blocking until the transfer completes.
    ///
    /// The number of elements transferred equals `data.len()`.
    /// Use [`LamellarBuffer::from_one_sided_memory_region`] or [`LamellarBuffer::from_vec`] to
    /// construct the destination buffer.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `pe` must be a valid PE index and
    /// `offset..offset+data.len()` must be within bounds of that PE's local memory region.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// let dst = world.alloc_one_sided_mem_region::<usize>(5);
    /// let buf = unsafe { LamellarBuffer::from_one_sided_memory_region(dst.clone()) };
    /// unsafe { array.blocking_get_into_buffer_pe(0, 0, buf); }
    /// println!("PE{my_pe} PE0 data[0..5]: {:?}", unsafe { dst.as_slice() });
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
        self.reject_per_pe_call_on_sub_array("UnsafeArray::blocking_get_into_buffer_pe");
        // SAFETY: the caller's PE/range and conflicting-access obligations apply after the guard;
        // the lower blocking receive completes before releasing the consumed destination token.
        unsafe {
            <Self as LamellarRdmaGet<T>>::blocking_get_into_buffer_pe(
                self, pe, offset, data, Sealed,
            )
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Performs a fire-and-forget one-sided RDMA get from PE `pe` at `offset` into the provided
    /// [`LamellarBuffer`].
    ///
    /// No completion handle is returned; use [`UnsafeArray::wait_all`] or a barrier to determine
    /// when the transfer is complete before reading from `data`.
    ///
    /// # Safety
    /// Mutual exclusivity is not enforced. `pe` must be a valid PE index and
    /// `offset..offset+data.len()` must be within bounds of that PE's local memory region.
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
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, num_pes * 10, Distribution::Block).block();
    /// unsafe {
    ///     array.local_iter_mut().enumerate().for_each(move |(i, elem)| *elem = my_pe).block();
    /// }
    /// array.barrier();
    ///
    /// let dst: Vec<usize> = vec![0usize; 5];
    /// let buf = LamellarBuffer::from_vec(&world, dst);
    /// unsafe { array.get_into_buffer_unmanaged_pe(0, 0, buf); }
    /// world.wait_all();
    /// world.barrier();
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
        self.reject_per_pe_call_on_sub_array("UnsafeArray::get_into_buffer_unmanaged_pe");
        // SAFETY: the guard runs first; this unsafe caller supplies valid region coordinates,
        // stable source and destination lifetime/access through caller-arranged completion.
        unsafe {
            <Self as LamellarRdmaGet<T>>::get_into_buffer_unmanaged_pe(
                self, pe, offset, data, Sealed,
            )
        }
    }
}

impl<T: Dist> LamellarRdmaPut<T> for UnsafeArray<T> {
    unsafe fn put(&self, index: usize, data: T, _: Sealed) -> ArrayRdmaPutHandle<T> {
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            // SAFETY: the global-index mapping selects this registered region element; the
            // enclosing unsafe put supplies valid initialization and exclusive destination access.
            let req = unsafe { self.mem_region.put(self.world_pe(pe), offset, data) };
            ArrayRdmaPutHandle {
                array: self.as_lamellar_byte_array(),
                state: ArrayRdmaPutState::RdmaPut(req),
                spawned: false,
            }
        } else {
            panic!("index out of bounds in LamellarArray put");
        }
    }
    unsafe fn put_unmanaged(&self, index: usize, data: T, _: Sealed) {
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            // SAFETY: the checked index mapping supplies region coordinates; the enclosing
            // unmanaged put requires destination exclusion and caller-arranged completion.
            unsafe {
                self.mem_region
                    .put_unmanaged(self.world_pe(pe), offset, data)
            };
        } else {
            panic!("index out of bounds in LamellarArray put");
        }
    }
    unsafe fn put_buffer<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        index: usize,
        buf: U,
        _: Sealed,
    ) -> ArrayRdmaPutHandle<T> {
        let reqs = match self.inner.distribution {
            // SAFETY: `rdma_block_put`'s # Safety is this unsafe trait method's own source/destination contract,
            // which its caller (a public `put_buffer` or a lock-holding wrapper AM) upholds; passed on unchanged.
            Distribution::Block => unsafe { self.rdma_block_put(index, buf, false) },
            // SAFETY: as above, for `rdma_cyclic_put`.
            Distribution::Cyclic => unsafe { self.rdma_cyclic_put(index, buf, false) },
        };
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::MultiRdmaPut(reqs),
            spawned: false,
        }
    }
    unsafe fn put_buffer_unmanaged<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        index: usize,
        buf: U,
        _: Sealed,
    ) {
        match self.inner.distribution {
            Distribution::Block => {
                // SAFETY: `rdma_block_put`'s # Safety is this unsafe trait method's own contract (with completion
                // at the caller's `wait_all`), which its caller upholds; passed on unchanged.
                unsafe { self.rdma_block_put(index, buf, true) };
            }
            Distribution::Cyclic => {
                // SAFETY: as above, for `rdma_cyclic_put`.
                unsafe { self.rdma_cyclic_put(index, buf, true) };
            }
        };
    }
    unsafe fn put_pe(&self, pe: usize, offset: usize, data: T, _: Sealed) -> ArrayRdmaPutHandle<T> {
        // SAFETY: the enclosing unsafe entry supplies valid region-relative coordinates and
        // exclusive destination access. Team PE translation and operand ownership stay unchanged.
        let req = unsafe { self.mem_region.put(self.world_pe(pe), offset, data) };
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::RdmaPut(req),
            spawned: false,
        }
    }
    unsafe fn put_pe_unmanaged(&self, pe: usize, offset: usize, data: T, _: Sealed) {
        // SAFETY: the enclosing unsafe operation requires valid region-relative bounds,
        // exclusive destination access and the unchanged unmanaged completion contract.
        unsafe {
            self.mem_region
                .put_unmanaged(self.world_pe(pe), offset, data)
        };
    }
    unsafe fn put_pe_buffer<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        pe: usize,
        offset: usize,
        buf: U,
        _: Sealed,
    ) -> ArrayRdmaPutHandle<T> {
        // SAFETY: the enclosing unsafe put supplies this PE's valid range/access contract;
        // the existing managed region path retains its input until buffer-safe completion.
        let req = unsafe { self.mem_region.put_buffer(self.world_pe(pe), offset, buf) };
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::RdmaPut(req),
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
        // SAFETY: the enclosing unmanaged put requires this destination range be valid and
        // exclusive, and its source remain valid until caller-arranged transfer completion.
        unsafe {
            self.mem_region
                .put_buffer_unmanaged(self.world_pe(pe), offset, buf)
        };
    }

    unsafe fn put_all(&self, offset: usize, data: T, _: Sealed) -> ArrayRdmaPutHandle<T> {
        // SAFETY: the enclosing unsafe operation requires this region offset valid on every
        // target and excludes conflicting access; the managed request owns the scalar input.
        let req = unsafe { self.mem_region.put_all(offset, data) };
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::RdmaPut(req),
            spawned: false,
        }
    }
    unsafe fn put_all_unmanaged(&self, offset: usize, data: T, _: Sealed) {
        // SAFETY: all-target range/exclusion and unmanaged completion obligations come from
        // the enclosing unsafe entry. This only forwards the existing scalar operation.
        unsafe { self.mem_region.put_all_unmanaged(offset, data) };
    }
    unsafe fn put_all_buffer<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        offset: usize,
        buf: U,
        _: Sealed,
    ) -> ArrayRdmaPutHandle<T> {
        // SAFETY: the enclosing unsafe caller supplies all-target bounds and destination
        // exclusion; the unchanged managed operation retains the input through completion.
        let req = unsafe { self.mem_region.put_all_buffer(offset, buf) };
        ArrayRdmaPutHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaPutState::RdmaPut(req),
            spawned: false,
        }
    }
    unsafe fn put_all_buffer_unmanaged<U: Into<MemregionRdmaInputInner<T>>>(
        &self,
        offset: usize,
        buf: U,
        _: Sealed,
    ) {
        // SAFETY: the enclosing unmanaged entry requires all destination ranges valid and
        // exclusive, with source backing held through caller-arranged completion.
        unsafe { self.mem_region.put_all_buffer_unmanaged(offset, buf) };
    }
}

impl<T: Dist> LamellarRdmaGet<T> for UnsafeArray<T> {
    unsafe fn get(&self, index: usize, _: Sealed) -> ArrayRdmaGetHandle<T> {
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            // SAFETY: the global index mapped to this registered region element; the enclosing
            // unsafe read excludes source writes and the result is retained by its request.
            let req = unsafe { self.mem_region.get(self.world_pe(pe), offset) };
            ArrayRdmaGetHandle {
                array: self.as_lamellar_byte_array(),
                state: ArrayRdmaGetState::RdmaGet(req),
                spawned: false,
            }
        } else {
            panic!("index out of bounds in LamellarArray put");
        }
    }
    unsafe fn blocking_get(&self, index: usize, _: Sealed) -> T {
        if let Some((pe, offset)) = self.pe_and_rdma_offset_for_global_index(index) {
            // SAFETY: the index mapping selects a valid element under the enclosing unsafe read
            // contract; stable source access lasts until this blocking receive returns.
            unsafe { self.mem_region.blocking_get(self.world_pe(pe), offset) }
        } else {
            panic!("index out of bounds in LamellarArray put");
        }
    }
    unsafe fn get_buffer(
        &self,
        index: usize,
        num_elems: usize,
        _: Sealed,
    ) -> ArrayRdmaGetBufferHandle<T> {
        match self.inner.distribution {
            Distribution::Block => ArrayRdmaGetBufferHandle {
                array: self.as_lamellar_byte_array(),
                state: ArrayRdmaGetBufferState::MultiRdmaBlockGet(
                    self.rdma_block_get_buffer(index, num_elems).collect(),
                ),
                spawned: false,
            },
            Distribution::Cyclic => ArrayRdmaGetBufferHandle {
                array: self.as_lamellar_byte_array(),
                state: ArrayRdmaGetBufferState::MultiRdmaCyclicGet(
                    self.rdma_cyclic_get_buffer(index, num_elems).collect(),
                ),
                spawned: false,
            },
        }
    }

    //TODO update so we don't just call get_into_buffer and block
    unsafe fn blocking_get_buffer(&self, index: usize, num_elems: usize, _: Sealed) -> Vec<T> {
        // SAFETY: the enclosing unsafe read supplies a valid stable source range; the existing
        // managed request owns the receive shards and their completion/result assembly.
        unsafe { <Self as LamellarRdmaGet<T>>::get_buffer(self, index, num_elems, Sealed) }.block()
    }
    unsafe fn get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) -> ArrayRdmaGetIntoBufferHandle<T, B> {
        let num_elems = data.len();
        match self.inner.distribution {
            Distribution::Block => ArrayRdmaGetIntoBufferHandle {
                array: self.as_lamellar_byte_array(),
                state: ArrayRdmaGetIntoBufferState::MultiRdmaBlockGet(
                    self.rdma_block_get_into_buffer(index, data).collect(),
                ),
                spawned: false,
            },
            Distribution::Cyclic => ArrayRdmaGetIntoBufferHandle {
                array: self.as_lamellar_byte_array(),
                state: ArrayRdmaGetIntoBufferState::MultiRdmaCyclicGet(
                    data,
                    self.rdma_cyclic_get_buffer(index, num_elems).collect(),
                ),
                spawned: false,
            },
        }
    }

    unsafe fn blocking_get_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) {
        // SAFETY: the enclosing unsafe entry supplies the source/destination access and range
        // contract; the same token follows the managed receive path through completion.
        unsafe { <Self as LamellarRdmaGet<T>>::get_into_buffer(self, index, data, Sealed) }.block()
    }

    unsafe fn get_into_buffer_unmanaged<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) {
        let num_elems = data.len();
        match self.inner.distribution {
            Distribution::Block => self.rdma_block_get_into_buffer_unmanaged(index, data),
            Distribution::Cyclic => {
                drop(
                    ArrayRdmaGetIntoBufferHandle {
                        array: self.as_lamellar_byte_array(),
                        state: ArrayRdmaGetIntoBufferState::MultiRdmaCyclicGet(
                            data,
                            self.rdma_cyclic_get_buffer(index, num_elems).collect(),
                        ),
                        spawned: false,
                    }
                    .spawn(),
                );
            }
        }
    }

    unsafe fn get_pe(&self, pe: usize, offset: usize, _: Sealed) -> ArrayRdmaGetHandle<T> {
        // SAFETY: the enclosing unsafe caller supplies region-relative PE/bounds and stable
        // source access; the existing request owns the scalar receive through completion.
        let req = unsafe { self.mem_region.get(self.world_pe(pe), offset) };
        ArrayRdmaGetHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetState::RdmaGet(req),
            spawned: false,
        }
    }
    unsafe fn blocking_get_pe(&self, pe: usize, offset: usize, _: Sealed) -> T {
        // SAFETY: the enclosing unsafe entry supplies valid region coordinates and stable source
        // access; this unchanged lower operation returns after completing its scalar receive.
        unsafe { self.mem_region.blocking_get(self.world_pe(pe), offset) }
    }
    unsafe fn get_buffer_pe(
        &self,
        pe: usize,
        offset: usize,
        num_elems: usize,
        _: Sealed,
    ) -> ArrayRdmaGetBufferHandle<T> {
        // SAFETY: the enclosing unsafe read requires a valid initialized source range without
        // conflicting writes; the returned managed request owns its receive storage.
        let req = unsafe {
            self.mem_region
                .get_buffer(self.world_pe(pe), offset, num_elems)
        };
        ArrayRdmaGetBufferHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetBufferState::RdmaGet(req),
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
        // SAFETY: the enclosing unsafe entry supplies PE/range/source-access validity; the
        // existing blocking region operation finishes its owned receive before returning.
        unsafe {
            self.mem_region
                .blocking_get_buffer(self.world_pe(pe), offset, num_elems)
        }
    }

    unsafe fn get_into_buffer_pe<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) -> ArrayRdmaGetIntoBufferHandle<T, B> {
        // SAFETY: the enclosing unsafe entry supplies source bounds/exclusion and destination
        // validity/access. The token is moved into the managed region receive unchanged.
        let req = unsafe {
            self.mem_region
                .get_into_buffer(self.world_pe(pe), offset, data)
        };
        ArrayRdmaGetIntoBufferHandle {
            array: self.as_lamellar_byte_array(),
            state: ArrayRdmaGetIntoBufferState::RdmaGet(req),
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
        // SAFETY: the enclosing unsafe caller supplies source and destination range/access
        // validity; the lower operation returns only after its blocking receive completes.
        unsafe {
            self.mem_region
                .blocking_get_into_buffer(self.world_pe(pe), offset, data)
        };
    }
    unsafe fn get_into_buffer_unmanaged_pe<B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        data: LamellarBuffer<T, B>,
        _: Sealed,
    ) {
        // let _ = self.mem_region.get_into_buffer(self.world_pe(pe), offset, data).spawn();
        // SAFETY: the enclosing unsafe unmanaged read supplies stable source and valid
        // destination backing/access through caller-arranged completion; behavior is unchanged.
        unsafe {
            self.mem_region
                .get_into_buffer_unmanaged(self.world_pe(pe), offset, data)
        };
    }
}

impl __UnsafeByteArray {
    /// # Safety
    /// The returned bytes are a `&mut` into this PE's part of the range: while they are borrowed no other reference
    /// to that memory may exist or be created, and no PE may access it (element operations or RDMA).
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub(crate) unsafe fn local_elements_for_range(
        &self,
        index: usize,
        len: usize,
    ) -> Option<(&mut [u8], Box<dyn Iterator<Item = usize>>)> {
        // SAFETY: the enclosing unsafe helper requires this global range valid and exclusive
        // access compatible with the returned mutable local byte slice for its whole lifetime.
        unsafe { self.inner.local_elements_for_range(index, len) }
    }

    /// Element-wise view of this PE's local data as `T`s (see [`__LocalElems`][crate::array::__LocalElems]).
    ///
    /// # Safety
    /// `T` must be the array's element type, and no element accessed through the view may be accessed
    /// concurrently by anything else during that access.
    pub(crate) unsafe fn local_elems<T: Dist>(&self) -> crate::array::__LocalElems<'_, T> {
        let num_bytes = self.inner.num_elems_local() * self.inner.elem_size;
        // SAFETY: only a raw pointer is produced; no access is made through it here.
        let ptr = unsafe { self.inner.local_as_mut_ptr() }.cast::<T>();
        debug_assert!(
            ptr.is_aligned(),
            "local data is not aligned for the requested element type"
        );
        debug_assert_eq!(
            num_bytes % std::mem::size_of::<T>(),
            0,
            "local data is not a whole number of elements"
        );
        // SAFETY: `ptr` is the start of this PE's live local data, `num_bytes / size_of::<T>()` whole `T`s; the
        // element type and per-element exclusivity are this fn's caller contract.
        unsafe { crate::array::__LocalElems::__new(ptr, num_bytes / std::mem::size_of::<T>()) }
    }

    /// Raw pointer to `len` bytes of this PE's local data starting at byte `start`; panics unless the whole range is
    /// inside the local data. No reference is formed, so handlers running at once on different parts of the local
    /// data do not hold aliasing `&mut`s; what a write through the pointer needs (a lock, atomic stores) is up to
    /// the caller.
    pub(crate) fn local_bytes_ptr(&self, start: usize, len: usize) -> *mut u8 {
        let local_len = self.inner.num_elems_local() * self.inner.elem_size;
        assert!(
            start.checked_add(len).is_some_and(|end| end <= local_len),
            "byte range {start}..{start}+{len} is outside the {local_len} local bytes"
        );
        // SAFETY: only a raw pointer is produced; no access is made through it here.
        let base = unsafe { self.inner.local_as_mut_ptr() };
        // SAFETY: `start + len <= local_len` (checked above), so the offset stays inside this PE's local data.
        unsafe { base.add(start) }
    }

    pub(crate) unsafe fn ptr_for_local_index(&self, index: usize) -> *mut u8 {
        // SAFETY: the enclosing unsafe helper requires a local in-allocation index; use of the
        // resulting raw pointer retains the caller's lifetime, initialization and alias obligations.
        unsafe { self.inner.ptr_for_local_index(index) }
    }

    // pub(crate) fn comm_slice_for_range(&self, index: usize, len: usize) -> CommSlice<u8> {
    //     self.inner.comm_slice_for_range(index, len)
    // }
}

impl UnsafeArrayInner {
    pub(crate) fn pes_for_range(
        &self,
        index: usize,
        len: usize,
    ) -> Box<dyn Iterator<Item = usize>> {
        // ARR-6b: a range past the end used to be clamped silently (Block returned no PE at all, so a put was
        // dropped and a get returned unwritten elements).
        let range = crate::utils::checked_transfer_range(index, len, self.size, "array transfer");
        // ARR-12c: an empty range has no PE (the lookups below need a last element; `index + len - 1` underflowed)
        if range.is_empty() {
            return Box::new(std::iter::empty());
        }
        match self.distribution {
            Distribution::Block => {
                let (Some(start_pe), Some(end_pe)) = (
                    self.pe_for_dist_index(range.start),
                    self.pe_for_dist_index(range.end - 1),
                ) else {
                    unreachable!("a checked, non-empty range has a first and a last element")
                };
                Box::new(start_pe..=end_pe)
            }
            Distribution::Cyclic => {
                let global_start = self.offset + index;
                let global_end = self.offset + range.end - 1; //inclusive
                let num_pes = self.data.num_pes;
                let mut pes = vec![];
                for index in global_start..=global_end {
                    pes.push(index % num_pes);
                    if pes.len() == num_pes {
                        break;
                    }
                }
                Box::new(pes.into_iter())
            }
        }
    }

    pub(crate) unsafe fn ptr_for_local_index(&self, index: usize) -> *mut u8 {
        // SAFETY: obtaining the base pointer forms no reference; the caller's use of the result carries the aliasing
        // obligations `local_as_mut_ptr` states.
        let base = unsafe { self.local_as_mut_ptr() };
        // SAFETY: the caller supplies a local index whose scaled offset remains in the backing
        // allocation, and retains the allocation for any later pointer use. No reference is formed.
        unsafe { base.add(index * self.elem_size) }
    }

    /// # Safety
    /// The returned bytes are a `&mut` into this PE's part of the range: while they are borrowed no other reference
    /// to that memory may exist or be created, and no PE may access it (element operations or RDMA).
    //index with respect to inner
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub(crate) unsafe fn local_elements_for_range(
        &self,
        index: usize,
        len: usize,
    ) -> Option<(&mut [u8], Box<dyn Iterator<Item = usize>>)> {
        let my_pe = self.data.my_pe;
        // ARR-12c: an empty range has no local elements; the end lookup below underflowed for it.
        if crate::utils::checked_transfer_range(index, len, self.size, "array transfer").is_empty()
        {
            return None;
        }
        let Some(start_pe) = self.pe_for_dist_index(index) else {
            panic!(
                "Index: {index} out of bounds for array of len {:?}",
                self.size
            );
        };
        let Some(end_pe) = self.pe_for_dist_index(index + len - 1) else {
            panic!(
                "Index: {:?} out of bounds for array of len {:?}",
                index + len - 1,
                self.size
            );
        };

        // println!(
        //     "i {:?} len {:?} spe {:?} epe {:?}  ",
        //     index, len, start_pe, end_pe
        // );
        match self.distribution {
            Distribution::Block => {
                let num_elems_local = self.num_elems_local();
                if my_pe > end_pe || my_pe < start_pe {
                    //starts and ends before this pe, or starts (and ends) after this pe... no local elements
                    return None;
                }
                let subarray_start_index = self
                    .start_index_for_pe(my_pe)
                    .expect("array data exists on PE"); //passed the above if statement;
                let (start_index, rem_elem) = if my_pe == start_pe {
                    (index - subarray_start_index, len)
                } else {
                    (0, len - (subarray_start_index - index))
                };
                let end_index = if my_pe == end_pe {
                    start_index + rem_elem
                } else {
                    num_elems_local
                };
                // println!(
                //     "ssi {:?} si {:?} ei {:?} nel {:?} es {:?}",
                //     subarray_start_index, start_index, end_index, num_elems_local, self.elem_size
                // );
                Some((
                    // SAFETY: the unsafe caller supplies the complete local mutable-view access
                    // contract, including exclusion on any broader slice built by the existing
                    // backing accessor. Distribution mapping only narrows the selected byte range.
                    unsafe {
                        &mut self.local_as_mut_slice()
                            [start_index * self.elem_size..end_index * self.elem_size]
                    },
                    Box::new(start_index..end_index),
                ))
            }
            Distribution::Cyclic => {
                let num_pes = self.data.num_pes;
                let mut local_index = index; // + if my_pe < start_pe {1} else {0});
                if my_pe >= start_pe {
                    local_index += my_pe - start_pe;
                } else {
                    local_index += (num_pes - start_pe) + my_pe;
                }
                let start_index = local_index / num_pes;
                let mut num_elems = len / num_pes;
                if !len.is_multiple_of(num_pes) {
                    //we have left over elements
                    if start_pe <= end_pe {
                        //no wrap around occurs
                        if my_pe >= start_pe && my_pe <= end_pe {
                            num_elems += 1
                        }
                    } else {
                        //wrap arround occurs
                        if my_pe >= start_pe || my_pe <= end_pe {
                            num_elems += 1
                        }
                    }
                }
                if num_elems > 0 {
                    let end_index = start_index + num_elems;
                    // println!("li {:?} si {:?} ei {:?}",local_index,start_index,end_index);
                    Some((
                        // SAFETY: the unsafe caller supplies the complete local mutable-view
                        // access contract; this existing cyclic mapping selects the byte range.
                        unsafe {
                            &mut self.local_as_mut_slice()
                                [start_index * self.elem_size..end_index * self.elem_size]
                        },
                        Box::new(start_index..end_index),
                    ))
                } else {
                    None
                }
            }
        }
    }

    //index with respect to subarray
    pub(crate) fn num_elements_on_pe_for_range(
        &self,
        pe: usize,
        index: usize,
        len: usize,
    ) -> Option<usize> {
        // ARR-12c: an empty range has no elements on any PE; the end lookup below underflowed for it.
        if crate::utils::checked_transfer_range(index, len, self.size, "array transfer").is_empty()
        {
            return None;
        }
        let Some(start_pe) = self.pe_for_dist_index(index) else {
            panic!(
                "Index: {index} out of bounds for array of len {:?}",
                self.size
            );
        };
        let Some(end_pe) = self.pe_for_dist_index(index + len - 1) else {
            panic!(
                "Index: {:?} out of bounds for array of len {:?}",
                index + len - 1,
                self.size
            );
        };

        // println!("i {:?} len {:?} pe {:?} spe {:?} epe {:?}  ",index,len,pe,start_pe,end_pe);
        match self.distribution {
            Distribution::Block => {
                let num_elems_pe = self.num_elems_pe(pe);
                if pe > end_pe || pe < start_pe {
                    //starts and ends before this pe, or starts (and ends) after this pe... no local elements
                    return None;
                }
                let subarray_start_index = self
                    .start_index_for_pe(pe)
                    .expect("array data exists on PE"); //passed the above if statement;
                let (start_index, rem_elem) = if pe == start_pe {
                    (index - subarray_start_index, len)
                } else {
                    (0, len - (subarray_start_index - index))
                };
                let end_index = if pe == end_pe {
                    start_index + rem_elem
                } else {
                    num_elems_pe
                };
                // println!("si {:?} ei {:?} nel {:?}",start_index,end_index,num_elems_pe);
                Some(end_index - start_index)
            }
            Distribution::Cyclic => {
                let num_pes = self.data.num_pes;
                let mut num_elems = len / num_pes;
                if !len.is_multiple_of(num_pes) {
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
                if num_elems > 0 {
                    // println!("si {:?} ei {:?}",start_index,end_index);
                    Some(num_elems)
                } else {
                    None
                }
            }
        }
    }
}

// #[lamellar_impl::AmLocalDataRT(Debug)]
// struct UnsafeBlockGetAm {
//     array: __UnsafeByteArray, //inner of the indices we need to place data into
//     offset: usize,
//     data: LamellarMemoryRegion<u8>, //change this to an enum which is a vector or OneSidedMemoryRegion depending on data size
//     pe: usize,
// }

// #[lamellar_impl::rt_am_local]
// impl LamellarAm for UnsafeBlockGetAm {
//     async fn exec(self) {
//         unsafe {
//             self.array
//                 .inner
//                 .data
//                 .mem_region
//                 .get_into_buffer(
//                     self.pe,
//                     self.offset * self.array.inner.elem_size,
//                     LamellarBuffer::<u8, LamellarMemoryRegion<u8>>::from_lamellar_memory_region(
//                         self.data.clone(),
//                     ),
//                 )
//                 .await;
//         };
//     }
// }

// #[lamellar_impl::AmLocalDataRT(Debug)]
// struct UnsafeCyclicGetAm {
//     array: __UnsafeByteArray, //inner of the indices we need to place data into
//     data: LamellarMemoryRegion<u8>, //change this to an enum which is a vector or OneSidedMemoryRegion depending on data size
//     // temp_data: LamellarMemoryRegion<u8>,
//     num_elems: usize,
//     i: usize,
//     pe: usize,
//     my_pe: usize,
//     num_pes: usize,
//     offset: usize,
// }

// #[lamellar_impl::rt_am_local]
// impl LamellarAm for UnsafeCyclicGetAm {
//     async fn exec(self) {
//         let data = unsafe {
//             self.array
//                 .inner
//                 .data
//                 .mem_region
//                 .get_buffer(
//                     self.pe,
//                     self.offset * self.array.inner.elem_size,
//                     self.num_elems * self.array.inner.elem_size,
//                 )
//                 .await
//         };
//         let team_rt = self.array.team_rt();
//         let temp_data: MemregionRdmaInputInner<u8> = data.into();
//         for (k, j) in (self.i..self.data.len() / self.array.inner.elem_size)
//             .step_by(self.num_pes)
//             .enumerate()
//             .map(|(k, j)| {
//                 (
//                     k * self.array.inner.elem_size,
//                     j * self.array.inner.elem_size,
//                 )
//             })
//         {
//             unsafe {
//                 let _ = self.data.put_buffer_unmanaged(
//                     self.my_pe,
//                     j,
//                     temp_data.sub_region(k..(k + self.array.inner.elem_size)),
//                 );
//             }
//         }
//         team_rt.lamellae.comm().wait();
//     }
// }

// #[lamellar_impl::AmLocalDataRT(Debug)]
// struct InitSmallGetAm<T: Dist> {
//     array: UnsafeArray<T>, //inner of the indices we need to place data into
//     index: usize,          //relative to inner
//     buf: LamellarMemoryRegion<T>,
// }

// #[lamellar_impl::rt_am_local]
// impl<T: Dist + 'static> LamellarAm for InitSmallGetAm<T> {
//     //#[tracing::instrument(skip_all, level = "debug")]
//     async fn exec(self) {
//         let mut reqs = vec![];
//         for pe in self
//             .array
//             .pes_for_range(self.index, self.buf.len())
//             .into_iter()
//         {
//             trace!(
//                 "InitSmallGetAm pe {:?} index {:?} len {:?}",
//                 pe,
//                 self.index,
//                 self.buf.len()
//             );
//             let remote_am = UnsafeRemoteSmallGetAm {
//                 array: self.array.clone().into(),
//                 start_index: self.index,
//                 len: self.buf.len(),
//             };
//             reqs.push(self.array.spawn_am_pe_tg(pe, remote_am));
//         }
//         unsafe {
//             match self.array.inner.distribution {
//                 Distribution::Block => {
//                     let u8_buf = self.buf.clone().to_base::<u8>();
//                     let mut cur_index = 0;

//                     for req in reqs.drain(..) {
//                         let data = req.await;
//                         // println!("data recv {:?}", data.len());
//                         trace!("InitSmallGetAm put_comm_slice: {:?}", data.as_ptr());

//                         let _ = u8_buf
//                             .put_comm_slice(
//                                 lamellar::current_pe,
//                                 cur_index,
//                                 CommSlice::from_slice(&data),
//                             )
//                             .spawn(); //we can do this conversion because we will spawn the put immediately, upon which the data buffer is free to be dropped
//                         cur_index += data.len();
//                         trace!("InitSmallGetAm put_comm_slice after: {:?}", data.as_ptr());
//                     }
//                 }
//                 Distribution::Cyclic => {
//                     let buf_slice = self.buf.as_mut_slice(); //.expect("array data exists on PE");
//                     let num_pes = reqs.len();
//                     for (start_index, req) in reqs.drain(..).enumerate() {
//                         let data = req.await;
//                         let data_t_ptr = data.as_ptr() as *const T;
//                         let data_t_len = if data.len() % std::mem::size_of::<T>() == 0 {
//                             data.len() / std::mem::size_of::<T>()
//                         } else {
//                             panic!("memory align error");
//                         };
//                         let data_t_slice = std::slice::from_raw_parts(data_t_ptr, data_t_len);
//                         for (i, val) in data_t_slice.iter().enumerate() {
//                             buf_slice[start_index + i * num_pes] = *val;
//                         }
//                     }
//                 }
//             }
//         }
//     }
// }

// #[lamellar_impl::AmDataRT(Debug)]
// struct UnsafeRemoteSmallGetAm {
//     array: __UnsafeByteArray, //inner of the indices we need to place data into
//     start_index: usize,
//     len: usize,
// }

// #[lamellar_impl::rt_am]
// impl LamellarAm for UnsafeRemoteSmallGetAm {
//     //we cant directly do a put from the array in to the data buf
//     //because we need to guarantee the put operation is atomic (maybe iput would work?)
//     async fn exec(self) -> Vec<u8> {
//         trace!(
//             "in remotegetam index {:?} len {:?}",
//             self.start_index,
//             self.len
//         );
//         // let _lock = self.array.lock.read();
//         let vals = unsafe {
//             match self
//                 .array
//                 .local_elements_for_range(self.start_index, self.len)
//             {
//                 Some((elems, _)) => elems.to_vec(),
//                 None => vec![],
//             }
//         };
//         // println!("done remotegetam len {:?}", vals.len());
//         vals
//     }
// }

// #[lamellar_impl::AmDataRT(Debug)]
// struct UnsafePutAm {
//     array: __UnsafeByteArray,         //byte representation of the array
//     start_index: usize,             //index with respect to inner (of type T)
//     len: usize,                     //len of buf (with respect to original type T)
//     data: LamellarMemoryRegion<u8>, //change this to an enum which is a vector or OneSidedMemoryRegion depending on data size
//     pe: usize,
// }
// #[lamellar_impl::rt_am]
// impl LamellarAm for UnsafePutAm {
//     async fn exec(self) {
//         unsafe {
//             let comm_slice = self
//                 .array
//                 .inner
//                 .comm_slice_for_range(self.start_index, self.len);
//             self.data.get_comm_slice(self.pe, 0, comm_slice).await;
//         };
//     }
// }

// #[lamellar_impl::AmDataRT(Debug)]
// struct UnsafeSmallPutAm {
//     array: __UnsafeByteArray, //byte representation of the array
//     start_index: usize,     //index with respect to inner (of type T)
//     len: usize,             //len of buf (with respect to original type T)
//     #[serde(with = "serde_bytes")]
//     data: Vec<u8>, //change this to an enum which is a vector or OneSidedMemoryRegion depending on data size
//                    // pe: usize,
// }
// #[lamellar_impl::rt_am]
// impl LamellarAm for UnsafeSmallPutAm {
//     async fn exec(self) {
//         unsafe {
//             // println!("unsafe put am: pe {:?} si {:?} len {:?}",self.pe,self.start_index,self.len);
//             match self
//                 .array
//                 .inner
//                 .local_elements_for_range(self.start_index, self.len)
//             {
//                 Some((elems, _)) => std::ptr::copy_nonoverlapping(
//                     self.data.as_ptr(),
//                     elems.as_mut_ptr(),
//                     elems.len(),
//                 ),
//                 None => {}
//             }
//         };
//     }
// }
