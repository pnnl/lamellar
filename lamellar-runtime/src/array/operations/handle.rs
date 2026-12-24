use crate::{
    AmHandle, Dist, RdmaHandle,
    array::native_atomic::operations::DirectOp,
    array::operations::scalar_impls::single_op_result,
    array::{AmDist, LamellarByteArray},
    lamellae::{
        AtomicCompareExchangeOpHandle, AtomicFetchOpHandle, AtomicOpHandle, RdmaGetHandle, Remote,
        comm::already_completed,
    },
    lamellar_request::LamellarRequest,
    memregion::one_sided::OneSidedMemoryRegion,
    scheduler::LamellarTask,
    warnings::RuntimeWarning,
};

use std::{
    collections::VecDeque,
    mem::MaybeUninit,
    pin::Pin,
    task::{Context, Poll},
};

use std::task::ready;

use pin_project::{pin_project, pinned_drop};

/// Turns a vector whose every element has been written into a `Vec<T>`.
///
/// # Safety
///
/// Every element of `v` must be initialized.
unsafe fn assume_init_vec<T>(v: Vec<MaybeUninit<T>>) -> Vec<T> {
    let mut v = std::mem::ManuallyDrop::new(v);
    // SAFETY: `MaybeUninit<T>` has the same size and alignment as `T`, the pointer, length and capacity come from a
    // live `Vec` that is no longer used or dropped, and the caller guarantees every element is initialized.
    unsafe { Vec::from_raw_parts(v.as_mut_ptr().cast::<T>(), v.len(), v.capacity()) }
}

/// a task handle for a single array operation that doesnt return any values
#[must_use = "Array operation handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called. Ignoring the resulting value with 'let _ = ...' will cause the operation to NOT BE executed."]
#[pin_project(PinnedDrop)]
pub struct ArrayOpHandle<T: Remote> {
    pub(crate) array: LamellarByteArray, //prevents prematurely performing a local drop
    #[pin]
    pub(crate) state: OpState<T>,
}

#[pin_project(project = OpStateProj)]
pub(crate) enum OpState<T: Remote> {
    Am(#[pin] AmHandle<()>),
    Network(#[pin] AtomicOpHandle<T>),
    Rdma(#[pin] RdmaHandle<T>),
    /// PERF-ATOM2: applied directly when first polled, blocked on or spawned
    Direct(Option<DirectOp<T>>),
    Spawned,
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ArrayOpHandle<T> {
    fn drop(mut self: Pin<&mut Self>) {
        match self.state {
            OpState::Am(_) | OpState::Network(_) | OpState::Rdma(_) | OpState::Direct(Some(_)) => {
                RuntimeWarning::DroppedHandle("an ArrayOpHandle").print();
            }
            _ => {}
        }
    }
}

impl<T: Dist> ArrayOpHandle<T> {
    /// Spawn the array operation.
    ///
    /// This method will spawn the associated Array Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.put(0, 42) }; // or other op like get, local_iter_mut, etc
    /// let task = handle.spawn();
    /// ```
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(mut self) -> LamellarTask<()> {
        let old_state = std::mem::replace(&mut self.state, OpState::Spawned);
        match old_state {
            OpState::Am(am_handle) => am_handle.spawn(),
            OpState::Rdma(op_handle) => op_handle.spawn(),
            OpState::Network(op_handle) => op_handle.spawn(),
            OpState::Direct(op) => {
                if let Some(op) = op {
                    op.apply();
                }
                self.array.team().spawn(async {})
            }
            // completed when it was created (e.g. a local-PE operation)
            OpState::Spawned => self.array.team().spawn(async {}),
        }
    }

    /// Block until the array operation completes.
    ///
    /// This method will block the calling thread until the associated Array Operation completes
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.put(0, 42) };
    /// handle.block();
    /// ```
    pub fn block(mut self) {
        RuntimeWarning::BlockingCall(
            "ArrayBatchOpHandle::block",
            "<handle>.spawn() or <handle>.await",
        )
        .print();
        let old_state = std::mem::replace(&mut self.state, OpState::Spawned);
        match old_state {
            OpState::Am(am_handle) => {
                am_handle.block();
            }
            OpState::Rdma(op_handle) => {
                op_handle.block();
            }
            OpState::Network(op_handle) => {
                op_handle.block();
            }
            OpState::Direct(op) => {
                if let Some(op) = op {
                    op.apply();
                }
            }
            OpState::Spawned => {
                // already completed
            }
        }
    }
}

impl<T: Dist> Future for ArrayOpHandle<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.as_mut().project();
        let res = match this.state.project() {
            OpStateProj::Am(op_handle) => op_handle.poll(cx),
            OpStateProj::Network(op_handle) => op_handle.poll(cx),
            OpStateProj::Rdma(op_handle) => op_handle.poll(cx),
            OpStateProj::Direct(op) => {
                if let Some(op) = op.take() {
                    op.apply();
                }
                Poll::Ready(())
            }
            _ => Poll::Ready(()),
        };
        if res.is_ready() {
            self.state = OpState::Spawned;
        }
        res
    }
}

/// a task handle for a batched array operation that doesnt return any values
#[must_use = "Array operation handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called. Ignoring the resulting value with 'let _ = ...' will cause the operation to NOT BE executed."]
#[pin_project(PinnedDrop)]
pub struct ArrayBatchOpHandle {
    pub(crate) array: LamellarByteArray, //prevents prematurely performing a local drop
    #[pin]
    pub(crate) state: BatchOpState,
}

#[pin_project(project = BatchOpStateProj)]
pub(crate) enum BatchOpState {
    Reqs(#[pin] VecDeque<(AmHandle<()>, Vec<usize>)>),
    // Network(#[pin] AtomicOpHandle<T>),
    // Rdma(#[pin] RdmaHandle<T>),
    Launched(#[pin] VecDeque<(LamellarTask<()>, Vec<usize>)>),
    Completed,
}

#[pinned_drop]
impl PinnedDrop for ArrayBatchOpHandle {
    fn drop(mut self: Pin<&mut Self>) {
        if let BatchOpState::Reqs(reqs) = &mut self.state {
            RuntimeWarning::disable_warnings();
            for _ in reqs.drain(0..) {}
            RuntimeWarning::enable_warnings();
            RuntimeWarning::DroppedHandle("an ArrayBatchOpHandle").print();
        }
    }
}

impl ArrayBatchOpHandle {
    /// Spawn the array operation.
    ///
    /// This method will spawn the associated Array Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.put(0, 42) }; // or other op like get, local_iter_mut, etc
    /// let task = handle.spawn();
    /// ```
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(mut self) -> LamellarTask<()> {
        let old_state = std::mem::replace(&mut self.state, BatchOpState::Completed);
        match old_state {
            BatchOpState::Reqs(mut reqs) => {
                let launched = reqs
                    .drain(..)
                    .map(|(am, res)| (am.spawn(), res))
                    .collect::<VecDeque<(LamellarTask<()>, Vec<usize>)>>();
                self.state = BatchOpState::Launched(launched);
                self.array.team().spawn(self)
            }
            // BatchOpState::Rdma(op_handle) => op_handle.spawn(),
            // BatchOpState::Network(op_handle) => op_handle.spawn(),
            // OP-REPOST1: launched by an earlier poll: the task drives the requests already in flight (and returns at
            // once if they have all completed)
            BatchOpState::Launched(reqs) => {
                self.state = BatchOpState::Launched(reqs);
                self.array.team().spawn(self)
            }
            BatchOpState::Completed => self.array.team().spawn(async {}),
        }
    }

    /// Block until the array operation completes.
    ///
    /// This method will block the calling thread until the associated Array Operation completes
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.put(0, 42) };
    /// handle.block();
    /// ```
    pub fn block(mut self) {
        RuntimeWarning::BlockingCall(
            "ArrayBatchOpHandle::block",
            "<handle>.spawn() or <handle>.await",
        )
        .print();
        let old_state = std::mem::replace(&mut self.state, BatchOpState::Completed);
        match old_state {
            BatchOpState::Reqs(mut reqs) => {
                let launched = reqs
                    .drain(..)
                    .map(|(am, res)| (am.spawn(), res))
                    .collect::<VecDeque<(LamellarTask<()>, Vec<usize>)>>();
                self.state = BatchOpState::Launched(launched);
                self.array.team().block_on(self)
            }
            // BatchOpState::Rdma(op_handle) => {
            //     op_handle.block();
            // }
            // BatchOpState::Network(op_handle) => {
            //     op_handle.block();
            // }
            BatchOpState::Launched(_reqs) => self.array.team().block_on(self),
            BatchOpState::Completed => {
                // already completed
            }
        }
    }
}

impl Future for ArrayBatchOpHandle {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let BatchOpState::Reqs(reqs) = &mut self.state {
            let launched = reqs
                .drain(..)
                .map(|(am, res)| (am.spawn(), res))
                .collect::<VecDeque<(LamellarTask<()>, Vec<usize>)>>();
            self.state = BatchOpState::Launched(launched);
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        if let BatchOpState::Launched(reqs) = &mut self.state {
            while let Some(mut req) = reqs.pop_front() {
                if Future::poll(Pin::new(&mut req.0), cx).is_pending() {
                    reqs.push_front(req);
                    return Poll::Pending;
                }
            }
            return Poll::Ready(());
        }
        Poll::Ready(())
        // let this = self.project();
        // match this.state.project() {
        //     BatchOpStateProj::Network(op_handle) => {
        //         return op_handle.poll(cx);
        //     }
        //     BatchOpStateProj::Rdma(op_handle) => {
        //         return op_handle.poll(cx);
        //     }
        //     _ => Poll::Ready(()),
        // }
    }
}

//  fn bytes_to_vec_t<T: Copy>(bytes: Vec<u8>) -> Vec<T> {
//         let elem_size = std::mem::size_of::<T>();
//         if elem_size == 0 || bytes.is_empty() {
//             return Vec::new();
//         }
//         let len = bytes.len() / elem_size;
//         let cap = bytes.capacity() / elem_size;
//         let ptr = bytes.as_ptr() as *mut T;
//         std::mem::forget(bytes);
//         unsafe { Vec::from_raw_parts(ptr, len, cap) }
//     }

/// a task handle for a single array operation that returns a value
#[must_use = "Array operation handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called. Ignoring the resulting value with 'let _ = ...' will cause the operation to NOT BE executed."]
#[pin_project]
pub struct ArrayFetchOpHandle<R: Dist> {
    //AmHandle triggers Handle Dropped warning
    pub(crate) array: LamellarByteArray, //prevents prematurely performing a local drop
    #[pin]
    pub(crate) state: FetchOpState<R>,
    // pub(crate) req: AmHandle<Vec<R>>,
}

//need to add a Memregion Variant
#[pin_project(project = FetchOpStateProj)]
pub(crate) enum FetchOpState<R: Remote> {
    // Req(#[pin] AmHandle<Vec<R>>),
    // ByteReq(#[pin] AmHandle<Vec<u8>>),
    OneSidedMemoryRegionReq(#[pin] AmHandle<OneSidedMemoryRegion<u8>>),
    /// PERF-ATOM2: a single op on a scalar element type, whose reply carries the result (`ScalarSingleOpAmReturn`)
    Inline(#[pin] AmHandle<Vec<u8>>),
    /// PERF-ATOM2: applied directly when first polled, blocked on or spawned
    Direct(Option<DirectOp<R>>),
    Rdma(#[pin] RdmaGetHandle<R>, Option<OneSidedMemoryRegion<u8>>),
    Network(#[pin] AtomicFetchOpHandle<R>),
    AmLaunched(#[pin] LamellarTask<Vec<R>>),
    // ByteLaunched(#[pin] LamellarTask<Vec<u8>>),
    OneSidedMemoryRegionLaunched(#[pin] LamellarTask<OneSidedMemoryRegion<u8>>),
    /// OP-REPOST1: `poll` returned the output; a later `block`, `spawn` or `poll` panics (`already_completed`)
    Done,
}

impl<R: Dist> ArrayFetchOpHandle<R> {
    /// Spawn the array operation.
    ///
    /// This method will spawn the associated Array Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.put(0, 42) }; // or other op like get, local_iter_mut, etc
    /// let task = handle.spawn();
    /// ```
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(mut self) -> LamellarTask<R> {
        match self.state {
            // FetchOpState::Req(req) => {
            //     self.state = FetchOpState::AmLaunched(req.spawn());
            //     self.array.team().spawn(self)
            // }
            // FetchOpState::ByteReq(req) => {
            //     self.state = FetchOpState::ByteLaunched(req.spawn());
            //     self.array.team().spawn(self)
            // }
            FetchOpState::OneSidedMemoryRegionReq(op_handle) => {
                self.state = FetchOpState::OneSidedMemoryRegionLaunched(op_handle.spawn());
                self.array.team().spawn(self)
            }
            FetchOpState::Direct(op) => {
                let v = op
                    .expect("a direct op handle holds its op until it is applied")
                    .fetch();
                self.array.team().spawn(async move { v })
            }
            FetchOpState::Inline(mut op_handle) => {
                op_handle.launch();
                self.state = FetchOpState::Inline(op_handle);
                self.array.team().spawn(self)
            }
            FetchOpState::Rdma(op_handle, mem_region) => {
                let task = op_handle.spawn();
                drop(mem_region);
                task
            }
            FetchOpState::Network(op_handle) => op_handle.spawn(),
            // already launched (or completed at creation): driving the handle yields the value
            FetchOpState::AmLaunched(_) | FetchOpState::OneSidedMemoryRegionLaunched(_) => {
                self.array.team().spawn(self)
            }
            FetchOpState::Done => already_completed("ArrayFetchOpHandle"),
        }
    }

    /// Block until the array operation completes.
    ///
    /// This method will block the calling thread until the associated Array Operation completes
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.get(0) };
    /// let result = handle.block();
    /// ```
    pub fn block(self) -> R {
        RuntimeWarning::BlockingCall(
            "ArrayFetchOpHandle::block",
            "<handle>.spawn() or <handle>.await",
        )
        .print();
        match self.state {
            // FetchOpState::Req(req) => req.block().pop().expect("should have a single request"),
            // FetchOpState::ByteReq(req) => {
            //     bytes_to_vec_t::<R>(req.block()).pop().expect("should have a single request")
            // }
            FetchOpState::OneSidedMemoryRegionReq(req) => {
                let mem_region = req.block();
                // SAFETY: `mem_region` is the reply region the owning PE allocated for this op's results, whole `R` records
                // from offset 0, so the `R` view keeps whole elements.
                let typed = unsafe { mem_region.clone().to_base::<R>() };
                // SAFETY: the owning PE wrote the results before its AM replied (the reply produced `mem_region`), nothing writes
                // the region afterwards, and the read stays inside it; `mem_region` is kept alive until the read completes.

                unsafe { typed.get(0).block() }
            }
            FetchOpState::Rdma(op_handle, mem_region) => {
                let data = op_handle.block();
                drop(mem_region);
                data
            }
            FetchOpState::Network(op_handle) => op_handle.block(),
            FetchOpState::Direct(op) => op
                .expect("a direct op handle holds its op until it is applied")
                .fetch(),
            FetchOpState::Inline(req) => single_op_result::<R>(req.block())
                .pop()
                .expect("should have a single result"),
            FetchOpState::AmLaunched(req) => {
                req.block().pop().expect("should have a single request")
            }
            // FetchOpState::ByteLaunched(req) => {
            //     bytes_to_vec_t::<R>(req.block()).pop().expect("should have a single request")
            // }
            FetchOpState::OneSidedMemoryRegionLaunched(req) => {
                let mem_region = req.block();
                // SAFETY: `mem_region` is the reply region the owning PE allocated for this op's results, whole `R` records
                // from offset 0, so the `R` view keeps whole elements.
                let typed = unsafe { mem_region.clone().to_base::<R>() };
                // SAFETY: the owning PE wrote the results before its AM replied (the reply produced `mem_region`), nothing writes
                // the region afterwards, and the read stays inside it; `mem_region` is kept alive until the read completes.

                unsafe { typed.get(0).block() }
            }
            FetchOpState::Done => already_completed("ArrayFetchOpHandle"),
        }
    }
}

impl<R: Dist> Future for ArrayFetchOpHandle<R> {
    type Output = R;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.state.as_mut().project() {
            // FetchOpStateProj::Req(req) => {
            //     let mut result = ready!(req.poll(cx));
            //     return Poll::Ready(result.pop().unwrap());
            // }
            // FetchOpStateProj::ByteReq(req) => {
            //     let bytes = ready!(req.poll(cx));
            //     return Poll::Ready(bytes_to_vec_t::<R>(bytes).pop().unwrap());
            // }
            FetchOpStateProj::OneSidedMemoryRegionReq(req) => {
                let mem_region = ready!(req.poll(cx));
                // SAFETY: `mem_region` is the reply region the owning PE allocated for this op's results, whole `R` records
                // from offset 0, so the `R` view keeps whole elements.
                let typed = unsafe { mem_region.clone().to_base::<R>() };
                // SAFETY: the owning PE wrote the results before its AM replied (the reply produced `mem_region`), nothing writes
                // the region afterwards, and the read stays inside it; `mem_region` is kept alive until the read completes.
                let rdma = unsafe { typed.get(0) };
                this.state.set(FetchOpState::Rdma(rdma, Some(mem_region)));
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            FetchOpStateProj::Rdma(req, _mem_region) => req.poll(cx),
            FetchOpStateProj::Network(req) => req.poll(cx),
            FetchOpStateProj::Direct(op) => Poll::Ready(
                op.take()
                    .expect("a direct op handle holds its op until it is applied")
                    .fetch(),
            ),
            FetchOpStateProj::Inline(req) => {
                let bytes = ready!(req.poll(cx));
                Poll::Ready(
                    single_op_result::<R>(bytes)
                        .pop()
                        .expect("should have a single result"),
                )
            }
            FetchOpStateProj::AmLaunched(req) => {
                let mut result = ready!(req.poll(cx));
                Poll::Ready(result.pop().unwrap())
            }
            // FetchOpStateProj::ByteLaunched(req) => {
            //     let bytes = ready!(req.poll(cx));
            //     return Poll::Ready(bytes_to_vec_t::<R>(bytes).pop().unwrap());
            // }
            FetchOpStateProj::OneSidedMemoryRegionLaunched(req) => {
                let mem_region = ready!(req.poll(cx));
                // SAFETY: `mem_region` is the reply region the owning PE allocated for this op's results, whole `R` records
                // from offset 0, so the `R` view keeps whole elements.
                let typed = unsafe { mem_region.clone().to_base::<R>() };
                // SAFETY: the owning PE wrote the results before its AM replied (the reply produced `mem_region`), nothing writes
                // the region afterwards, and the read stays inside it; `mem_region` is kept alive until the read completes.
                let rdma = unsafe { typed.get(0) };
                this.state.set(FetchOpState::Rdma(rdma, Some(mem_region)));
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            FetchOpStateProj::Done => already_completed("ArrayFetchOpHandle"),
        };
        // OP-REPOST1: hand the output out once; before, a `block` after this re-ran the operation
        if res.is_ready() {
            this.state.set(FetchOpState::Done);
        }
        res
    }
}

/// a task handle for a batched array operation that return values
#[pin_project(PinnedDrop)]
#[must_use = "Array operation handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called. Ignoring the resulting value with 'let _ = ...' will cause the operation to NOT BE executed."]
pub struct ArrayFetchBatchOpHandle<R: AmDist + Dist> {
    pub(crate) array: LamellarByteArray, //prevents prematurely performing a local drop
    // pub(crate) reqs: VecDeque<(AmHandle<Vec<R>>, Vec<usize>)>,
    pub(crate) state: FetchBatchOpState<R>,
    results: Vec<MaybeUninit<R>>,
    /// How many entries of `results` have been written; `results` is converted to `Vec<R>` only once all are.
    filled: usize,
}

pub(crate) enum FetchBatchOpState<R: AmDist + Dist> {
    // Reqs(VecDeque<(AmHandle<Vec<R>>, Vec<usize>)>),
    // ByteReqs(VecDeque<(AmHandle<Vec<u8>>, Vec<usize>)>),
    OneSidedMemoryRegionReqs(VecDeque<(AmHandle<OneSidedMemoryRegion<u8>>, Vec<usize>)>),
    /// PERF-ATOM2: one op on one element of a scalar element type, whose reply carries the result
    Inline(AmHandle<Vec<u8>>),
    /// PERF-ATOM2: one op applied directly when first polled, blocked on or spawned
    Direct(Option<DirectOp<R>>),
    Launched(VecDeque<(LamellarTask<Vec<R>>, Vec<usize>)>),
    // ByteLaunched(VecDeque<(LamellarTask<Vec<u8>>, Vec<usize>)>),
    OneSidedMemoryRegionLaunched(
        VecDeque<(
            Option<LamellarTask<OneSidedMemoryRegion<u8>>>,
            Option<LamellarTask<Vec<R>>>,
            Vec<usize>,
            Option<OneSidedMemoryRegion<u8>>,
        )>,
    ),
    /// OP-REPOST1: `poll` returned the output; a later `block`, `spawn` or `poll` panics (`already_completed`)
    Done,
}

#[pinned_drop]
impl<R: AmDist + Dist> PinnedDrop for ArrayFetchBatchOpHandle<R> {
    fn drop(self: Pin<&mut Self>) {
        let mut this = self.project();
        match &mut this.state {
            // FetchBatchOpState::Reqs(reqs) => {
            //     RuntimeWarning::disable_warnings();
            //     for _ in reqs.drain(0..) {}
            //     RuntimeWarning::enable_warnings();
            //     RuntimeWarning::DroppedHandle("an ArrayFetchBatchOpHandle").print();
            // }
            // FetchBatchOpState::ByteReqs(reqs) => {
            //     RuntimeWarning::disable_warnings();
            //     for _ in reqs.drain(0..) {}
            //     RuntimeWarning::enable_warnings();
            //     RuntimeWarning::DroppedHandle("an ArrayFetchBatchOpHandle").print();
            // }
            FetchBatchOpState::Direct(Some(_)) => {
                *this.state = FetchBatchOpState::Done;
                RuntimeWarning::DroppedHandle("an ArrayFetchBatchOpHandle").print();
            }
            FetchBatchOpState::Inline(req) if req.am.is_some() => {
                RuntimeWarning::disable_warnings();
                *this.state = FetchBatchOpState::Done;
                RuntimeWarning::enable_warnings();
                RuntimeWarning::DroppedHandle("an ArrayFetchBatchOpHandle").print();
            }
            FetchBatchOpState::OneSidedMemoryRegionReqs(reqs) => {
                RuntimeWarning::disable_warnings();
                for _ in reqs.drain(0..) {}
                RuntimeWarning::enable_warnings();
                RuntimeWarning::DroppedHandle("an ArrayFetchBatchOpHandle").print();
            }
            _ => {}
        }
    }
}

impl<R: AmDist + Dist> ArrayFetchBatchOpHandle<R> {
    /// Spawn the array operation.
    ///
    /// This method will spawn the associated Array Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.put(0, 42) }; // or other op like get, local_iter_mut, etc
    /// let task = handle.spawn();
    /// ```
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(mut self) -> LamellarTask<Vec<R>> {
        match &mut self.state {
            // FetchBatchOpState::Reqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<R>>, Vec<usize>)>>();
            //     self.state = FetchBatchOpState::Launched(launched);
            //     self.array.team().spawn(self)
            // }
            // FetchBatchOpState::ByteReqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<u8>>, Vec<usize>)>>();
            //     self.state = FetchBatchOpState::ByteLaunched(launched);
            //     self.array.team().spawn(self)
            // }
            FetchBatchOpState::Direct(_) => self.array.team().spawn(self),
            FetchBatchOpState::Inline(req) => {
                req.launch();
                self.array.team().spawn(self)
            }
            FetchBatchOpState::OneSidedMemoryRegionReqs(reqs) => {
                let launched = reqs
                    .drain(..)
                    .map(|(am, res)| (Some(am.spawn()), None, res, None))
                    .collect::<VecDeque<(
                        Option<LamellarTask<OneSidedMemoryRegion<u8>>>,
                        Option<LamellarTask<Vec<R>>>,
                        Vec<usize>,
                        Option<OneSidedMemoryRegion<u8>>,
                    )>>();
                self.state = FetchBatchOpState::OneSidedMemoryRegionLaunched(launched);
                self.array.team().spawn(self)
            }
            // OP-REPOST1: launched by an earlier poll: the task drives the requests already in flight
            FetchBatchOpState::Launched(_) | FetchBatchOpState::OneSidedMemoryRegionLaunched(_) => {
                self.array.team().spawn(self)
            }
            FetchBatchOpState::Done => already_completed("ArrayFetchBatchOpHandle"),
        }
    }

    /// Block until the array operation completes.
    ///
    /// This method will block the calling thread until the associated Array Operation completes
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.get(0) };
    /// let result = handle.block();
    /// ```
    pub fn block(mut self) -> Vec<R> {
        RuntimeWarning::BlockingCall(
            "ArrayFetchBatchOpHandle::block",
            "<handle>.spawn() or <handle>.await",
        )
        .print();
        match &mut self.state {
            // FetchBatchOpState::Reqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<R>>, Vec<usize>)>>();
            //     self.state = FetchBatchOpState::Launched(launched);
            //     self.array.team().block_on(self)
            // }
            // FetchBatchOpState::ByteReqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<u8>>, Vec<usize>)>>();
            //     self.state = FetchBatchOpState::ByteLaunched(launched);
            //     self.array.team().block_on(self)
            // }
            FetchBatchOpState::Direct(_) => self.array.team().block_on(self),
            FetchBatchOpState::Inline(req) => {
                req.launch();
                self.array.team().block_on(self)
            }
            FetchBatchOpState::OneSidedMemoryRegionReqs(reqs) => {
                let launched = reqs
                    .drain(..)
                    .map(|(am, res)| (Some(am.spawn()), None, res, None))
                    .collect::<VecDeque<(
                        Option<LamellarTask<OneSidedMemoryRegion<u8>>>,
                        Option<LamellarTask<Vec<R>>>,
                        Vec<usize>,
                        Option<OneSidedMemoryRegion<u8>>,
                    )>>();
                self.state = FetchBatchOpState::OneSidedMemoryRegionLaunched(launched);
                self.array.team().block_on(self)
            }
            FetchBatchOpState::Launched(_) | FetchBatchOpState::OneSidedMemoryRegionLaunched(_) => {
                self.array.team().block_on(self)
            }
            FetchBatchOpState::Done => already_completed("ArrayFetchBatchOpHandle"),
        }
    }
}

impl<R: Dist> From<ArrayFetchBatchOpHandle<R>> for ArrayFetchOpHandle<R> {
    fn from(mut req: ArrayFetchBatchOpHandle<R>) -> Self {
        if let FetchBatchOpState::Direct(op) = &mut req.state {
            let op = op.take();
            req.state = FetchBatchOpState::Done;
            return Self {
                array: req.array.clone(),
                state: FetchOpState::Direct(op),
            };
        }
        if let FetchBatchOpState::Inline(_) = req.state {
            let FetchBatchOpState::Inline(am) =
                std::mem::replace(&mut req.state, FetchBatchOpState::Launched(VecDeque::new()))
            else {
                unreachable!()
            };
            return Self {
                array: req.array.clone(),
                state: FetchOpState::Inline(am),
            };
        }
        let handle = match &mut req.state {
            FetchBatchOpState::Inline(_) => unreachable!("taken above"),
            FetchBatchOpState::Direct(_) => unreachable!("taken above"),
            FetchBatchOpState::Done => already_completed("ArrayFetchBatchOpHandle"),
            // FetchBatchOpState::Reqs(reqs) => Self {
            //     array: req.array.clone(),
            //     state: FetchOpState::Req(reqs.pop_front().unwrap().0),
            // },
            // FetchBatchOpState::ByteReqs(reqs) => Self {
            //     array: req.array.clone(),
            //     state: FetchOpState::ByteReq(reqs.pop_front().unwrap().0),
            // },
            FetchBatchOpState::OneSidedMemoryRegionReqs(reqs) => Self {
                array: req.array.clone(),
                state: FetchOpState::OneSidedMemoryRegionReq(reqs.pop_front().unwrap().0),
            },
            FetchBatchOpState::Launched(reqs) => Self {
                array: req.array.clone(),
                state: FetchOpState::AmLaunched(reqs.pop_front().unwrap().0),
            },
            // FetchBatchOpState::ByteLaunched(reqs) => Self {
            //     array: req.array.clone(),
            //     state: FetchOpState::ByteLaunched(reqs.pop_front().unwrap().0),
            // },
            FetchBatchOpState::OneSidedMemoryRegionLaunched(reqs) => Self {
                array: req.array.clone(),
                state: FetchOpState::OneSidedMemoryRegionLaunched(
                    reqs.pop_front()
                        .unwrap()
                        .0
                        .expect("Expected a launched task"),
                ),
            },
        };
        req.state = FetchBatchOpState::Launched(VecDeque::new());
        handle
    }
}

impl<R: AmDist + Dist> ArrayFetchBatchOpHandle<R> {
    // pub(crate) fn new(
    //     array: LamellarByteArray,
    //     reqs: VecDeque<(AmHandle<Vec<R>>, Vec<usize>)>,
    //     max_index: usize,
    // ) -> Self {
    //     let mut results = Vec::with_capacity(max_index);
    //     unsafe {
    //         results.set_len(max_index);
    //     }
    //     Self {
    //         array,
    //         state: FetchBatchOpState::Reqs(reqs),
    //         results,
    //     }
    // }

    pub(crate) fn new_one_sided_memory_region(
        array: LamellarByteArray,
        reqs: VecDeque<(AmHandle<OneSidedMemoryRegion<u8>>, Vec<usize>)>,
        max_index: usize,
    ) -> Self {
        let mut results = Vec::with_capacity(max_index);
        results.resize_with(max_index, MaybeUninit::uninit);
        Self {
            array,
            state: FetchBatchOpState::OneSidedMemoryRegionReqs(reqs),
            results,
            filled: 0,
        }
    }

    /// PERF-ATOM2: the handle of one op applied directly (see `UnsafeArray::direct_elem`); it is applied when
    /// the handle is first polled, blocked on or spawned.
    pub(crate) fn new_direct(array: LamellarByteArray, op: DirectOp<R>) -> Self {
        Self {
            array,
            state: FetchBatchOpState::Direct(Some(op)),
            results: vec![MaybeUninit::uninit()],
            filled: 0,
        }
    }

    /// PERF-ATOM2: the handle of one op on one element of a scalar element type (see `UnsafeArray::single_op_inline`).
    pub(crate) fn new_inline(array: LamellarByteArray, req: AmHandle<Vec<u8>>) -> Self {
        Self {
            array,
            state: FetchBatchOpState::Inline(req),
            results: vec![MaybeUninit::uninit()],
            filled: 0,
        }
    }

    /// A batch-load handle whose first `prefix.len()` results are already known (LI-07: the leading run of local
    /// elements of a `batch_load`) and whose remaining results, at positions `prefix.len()..max_index`, come from
    /// `reqs`. With no `reqs` (every index was local) it goes through the same states as a launched batch with no
    /// requests left, so `block`, `spawn`, `.await` and dropping it unpolled (the dropped-handle warning) behave as for
    /// any other batch handle.
    pub(crate) fn new_prefilled(
        array: LamellarByteArray,
        reqs: VecDeque<(AmHandle<OneSidedMemoryRegion<u8>>, Vec<usize>)>,
        mut prefix: Vec<MaybeUninit<R>>,
        max_index: usize,
    ) -> Self {
        let filled = prefix.len();
        debug_assert!(filled <= max_index);
        prefix.resize_with(max_index, MaybeUninit::uninit);
        Self {
            array,
            state: FetchBatchOpState::OneSidedMemoryRegionReqs(reqs),
            results: prefix,
            filled,
        }
    }

    // pub(crate) fn new_bytes(
    //     array: LamellarByteArray,
    //     reqs: VecDeque<(AmHandle<Vec<u8>>, Vec<usize>)>,
    //     max_index: usize,
    // ) -> Self {
    //     let mut results = Vec::with_capacity(max_index);
    //     unsafe {
    //         results.set_len(max_index);
    //     }
    //     Self {
    //         array,
    //         state: FetchBatchOpState::ByteReqs(reqs),
    //         results,
    //     }
    // }
}

impl<R: AmDist + Dist> Future for ArrayFetchBatchOpHandle<R> {
    type Output = Vec<R>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        match &mut this.state {
            FetchBatchOpState::Done => already_completed("ArrayFetchBatchOpHandle"),
            // FetchBatchOpState::Reqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<R>>, Vec<usize>)>>();
            //     *this.state = FetchBatchOpState::Launched(launched);
            //     cx.waker().wake_by_ref();
            //     return Poll::Pending;
            // }
            // FetchBatchOpState::ByteReqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<u8>>, Vec<usize>)>>();
            //     *this.state = FetchBatchOpState::ByteLaunched(launched);
            //     cx.waker().wake_by_ref();
            //     return Poll::Pending;
            // }
            FetchBatchOpState::Direct(op) => {
                let op = op
                    .take()
                    .expect("a direct op handle holds its op until it is applied");
                this.results[0].write(op.fetch());
                *this.filled += 1;
            }
            FetchBatchOpState::Inline(req) => {
                let bytes = ready!(Future::poll(Pin::new(req), cx));
                for (idx, val) in single_op_result(bytes).into_iter().enumerate() {
                    this.results[idx].write(val);
                    *this.filled += 1;
                }
            }
            FetchBatchOpState::OneSidedMemoryRegionReqs(reqs) => {
                let launched = reqs
                    .drain(..)
                    .map(|(am, res)| (Some(am.spawn()), None, res, None))
                    .collect::<VecDeque<(
                        Option<LamellarTask<OneSidedMemoryRegion<u8>>>,
                        Option<LamellarTask<Vec<R>>>,
                        Vec<usize>,
                        Option<OneSidedMemoryRegion<u8>>,
                    )>>();
                *this.state = FetchBatchOpState::OneSidedMemoryRegionLaunched(launched);
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            FetchBatchOpState::Launched(reqs) => {
                while let Some(mut req) = reqs.pop_front() {
                    match Future::poll(Pin::new(&mut req.0), cx) {
                        Poll::Pending => {
                            reqs.push_front(req);
                            return Poll::Pending;
                        }
                        Poll::Ready(mut res) => {
                            for (val, idx) in res.drain(..).zip(req.1.iter()) {
                                this.results[*idx].write(val);
                                *this.filled += 1;
                            }
                        }
                    }
                }
            }
            // FetchBatchOpState::ByteLaunched(reqs) => {
            //     while let Some(mut req) = reqs.pop_front() {
            //         match Future::poll(Pin::new(&mut req.0), cx) {
            //             Poll::Pending => {
            //                 reqs.push_front(req);
            //                 return Poll::Pending;
            //             }
            //             Poll::Ready(bytes) => {
            //                 let mut res = bytes_to_vec_t::<R>(bytes);
            //                 for (val, idx) in res.drain(..).zip(req.1.iter()) {
            //                     this.results[*idx] = val;
            //                 }
            //             }
            //         }
            //     }
            // }
            FetchBatchOpState::OneSidedMemoryRegionLaunched(reqs) => {
                // Poll EVERY sub-batch, not just the head of the queue: as soon as the AM of any sub-batch has returned its
                // result region, start the RDMA get for it, and scatter any get that has completed.  (Handling only the head
                // entry serialises the gets: one in flight per requester, each one waiting for a scheduler wake-up.)
                let mut pending = VecDeque::with_capacity(reqs.len());
                while let Some(mut req) = reqs.pop_front() {
                    if let Some(mem_region) = req.0.as_mut() {
                        match Future::poll(Pin::new(mem_region), cx) {
                            Poll::Ready(mem_region) => {
                                let num_bytes = mem_region.len();
                                // SAFETY: `mem_region` is the reply region the owning PE allocated for this op's results, whole `R` records
                                // from offset 0, so the `R` view keeps whole elements.
                                let typed = unsafe { mem_region.clone().to_base::<R>() };
                                // SAFETY: the owning PE wrote the results before its AM replied (the reply produced `mem_region`), nothing writes
                                // the region afterwards, and the read stays inside it; `mem_region` is kept alive until the read completes.
                                let data_task = unsafe {
                                    typed
                                        .get_buffer(0, num_bytes / std::mem::size_of::<R>())
                                        .spawn()
                                };
                                req.0 = None;
                                req.1 = Some(data_task);
                                req.3 = Some(mem_region);
                            }
                            Poll::Pending => {
                                pending.push_back(req);
                                continue;
                            }
                        }
                    }
                    if let Some(rdma) = req.1.as_mut() {
                        match Future::poll(Pin::new(rdma), cx) {
                            Poll::Pending => pending.push_back(req),
                            Poll::Ready(data) => {
                                drop(req.3.take());
                                for (val, idx) in data.into_iter().zip(req.2.iter()) {
                                    this.results[*idx].write(val);
                                    *this.filled += 1;
                                }
                            }
                        }
                    } else {
                        panic!("Both OneSidedMemoryRegion and Rdma are None");
                    }
                }
                if !pending.is_empty() {
                    *reqs = pending;
                    return Poll::Pending;
                }
            }
        }
        assert_eq!(
            *this.filled,
            this.results.len(),
            "a batched array operation completed without producing a result for every index"
        );
        // OP-REPOST1: hand the results out once (a later call would find `results` taken)
        *this.state = FetchBatchOpState::Done;
        // SAFETY: the assertion above shows that every one of the `results.len()` entries was written exactly once.
        Poll::Ready(unsafe { assume_init_vec(std::mem::take(this.results)) })
    }
}

// fn bytes_to_result_vec<T: Dist>( bytes: Vec<u8>) -> Vec<Result<T, T>> {
//     crate::deserialize(&bytes, true).expect("failed to deserialize result vec")
// }

/// a task handle for a single array operation that returns a result
#[must_use = "Array operation handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called. Ignoring the resulting value with 'let _ = ...' will cause the operation to NOT BE executed."]
#[pin_project]
pub struct ArrayResultOpHandle<R: Dist + PartialEq> {
    // dropped handle triggered by AmHandle
    pub(crate) array: LamellarByteArray, //prevents prematurely performing a local drop
    #[pin]
    pub(crate) state: ResultOpState<R>,
}

#[pin_project(project = ResultOpStateProj)]
pub(crate) enum ResultOpState<R: Remote + PartialEq> {
    // Req(AmHandle<Vec<Result<R, R>>>),
    // ByteReq(AmHandle<Vec<u8>>),
    OneSidedMemoryRegionReq(#[pin] AmHandle<OneSidedMemoryRegion<u8>>),
    /// PERF-ATOM2: a single op on a scalar element type, whose reply carries the result (`ScalarSingleOpAmReturn`)
    Inline(#[pin] AmHandle<Vec<u8>>),
    /// PERF-ATOM2: applied directly when first polled, blocked on or spawned
    Direct(Option<DirectOp<R>>),
    Rdma(
        #[pin] RdmaGetHandle<Result<R, R>>,
        Option<OneSidedMemoryRegion<u8>>,
    ),
    Network(#[pin] AtomicCompareExchangeOpHandle<R>),
    Launched(#[pin] LamellarTask<Vec<Result<R, R>>>),
    // ByteLaunched(LamellarTask<Vec<u8>>),
    OneSidedMemoryRegionLaunched(#[pin] LamellarTask<OneSidedMemoryRegion<u8>>),
    /// OP-REPOST1: `poll` returned the output; a later `block`, `spawn` or `poll` panics (`already_completed`)
    Done,
}

impl<R: Dist + PartialEq> ArrayResultOpHandle<R> {
    /// Spawn the array operation.
    ///
    /// This method will spawn the associated Array Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.put(0, 42) }; // or other op like get, local_iter_mut, etc
    /// let task = handle.spawn();
    /// ```
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(mut self) -> LamellarTask<Result<R, R>> {
        match self.state {
            // ResultOpState::Req(req) => {
            //     self.state = ResultOpState::Launched(req.spawn());
            //     self.array.team().spawn(self)
            // }
            // ResultOpState::ByteReq(req) => {
            //     self.state = ResultOpState::ByteLaunched(req.spawn());
            //     self.array.team().spawn(self)
            // }
            ResultOpState::OneSidedMemoryRegionReq(op_handle) => {
                self.state = ResultOpState::OneSidedMemoryRegionLaunched(op_handle.spawn());
                self.array.team().spawn(self)
            }
            ResultOpState::Direct(op) => {
                let v = op
                    .expect("a direct op handle holds its op until it is applied")
                    .result();
                self.array.team().spawn(async move { v })
            }
            ResultOpState::Inline(mut op_handle) => {
                op_handle.launch();
                self.state = ResultOpState::Inline(op_handle);
                self.array.team().spawn(self)
            }
            ResultOpState::Rdma(op_handle, mem_region) => {
                let task = op_handle.spawn();
                drop(mem_region);
                task
            }
            ResultOpState::Network(handle) => handle.spawn(),
            ResultOpState::Launched(_) | ResultOpState::OneSidedMemoryRegionLaunched(_) => {
                self.array.team().spawn(self)
            }
            ResultOpState::Done => already_completed("ArrayResultOpHandle"),
        }
    }

    /// Block until the array operation completes.
    ///
    /// This method will block the calling thread until the associated Array Operation completes
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.compare_exchange(0, 42, 0) };
    /// let result = handle.block();
    /// ```
    pub fn block(mut self) -> Result<R, R> {
        RuntimeWarning::BlockingCall(
            "ArrayResultOpHandle::block",
            "<handle>.spawn() or <handle>.await",
        )
        .print();
        match self.state {
            // ResultOpState::ByteReq(req) => {
            //     self.state = ResultOpState::ByteLaunched(req.spawn());
            //     self.array.team().block_on(self)
            // }
            // ResultOpState::Req(req) => {
            //     self.state = ResultOpState::Launched(req.spawn());
            //     self.array.team().block_on(self)
            // }
            ResultOpState::OneSidedMemoryRegionReq(op_handle) => {
                self.state = ResultOpState::OneSidedMemoryRegionLaunched(op_handle.spawn());
                self.array.team().block_on(self)
            }
            ResultOpState::Rdma(op_handle, mem_region) => {
                let data = op_handle.block();
                drop(mem_region);
                data
            }
            ResultOpState::Network(handle) => handle.block(),
            ResultOpState::Direct(op) => op
                .expect("a direct op handle holds its op until it is applied")
                .result(),
            ResultOpState::Inline(req) => single_op_result::<Result<R, R>>(req.block())
                .pop()
                .expect("should have a single result"),
            ResultOpState::Launched(ref _req) => self.array.team().block_on(self),
            // ResultOpState::ByteLaunched(ref _req) => {
            //     self.array.team().block_on(self)
            // }
            ResultOpState::OneSidedMemoryRegionLaunched(ref _req) => {
                self.array.team().block_on(self)
            }
            ResultOpState::Done => already_completed("ArrayResultOpHandle"),
        }
    }
}

impl<R: Dist + PartialEq> Future for ArrayResultOpHandle<R> {
    type Output = Result<R, R>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let res = match this.state.as_mut().project() {
            // ResultOpStateProj::Req(req) => {
            //     if req.ready_or_set_waker(cx.waker()) {
            //         return Poll::Ready(req.val().pop().expect("should have a single request"));
            //     }
            // }
            // ResultOpStateProj::ByteReq(req) => {
            //     if req.ready_or_set_waker(cx.waker()) {
            //         let bytes = req.val();
            //         return Poll::Ready(
            //             bytes_to_result_vec::<R>(bytes).pop().expect("should have a single request"),
            //         );
            //     }
            // }
            ResultOpStateProj::OneSidedMemoryRegionReq(req) => {
                let mem_region = ready!(req.poll(cx));
                // SAFETY: `mem_region` is the reply region the owning PE allocated for this op's results, whole `Result<R, R>` records
                // from offset 0, so the `Result<R, R>` view keeps whole elements.
                let typed = unsafe { mem_region.clone().to_base::<Result<R, R>>() };
                // SAFETY: the owning PE wrote the results before its AM replied (the reply produced `mem_region`), nothing writes
                // the region afterwards, and the read stays inside it; `mem_region` is kept alive until the read completes.
                let rdma = unsafe { typed.get(0) };
                this.state.set(ResultOpState::Rdma(rdma, Some(mem_region)));
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            ResultOpStateProj::Rdma(req, _mem_region) => req.poll(cx),
            ResultOpStateProj::Network(req) => req.poll(cx),
            ResultOpStateProj::Direct(op) => Poll::Ready(
                op.take()
                    .expect("a direct op handle holds its op until it is applied")
                    .result(),
            ),
            ResultOpStateProj::Inline(req) => {
                let bytes = ready!(req.poll(cx));
                Poll::Ready(
                    single_op_result::<Result<R, R>>(bytes)
                        .pop()
                        .expect("should have a single result"),
                )
            }
            ResultOpStateProj::Launched(req) => {
                let mut res = ready!(req.poll(cx));
                Poll::Ready(res.pop().expect("should have a single request"))
            }
            // ResultOpStateProj::ByteLaunched(req) => {
            //     if let Poll::Ready(bytes) = Future::poll(Pin::new(req), cx) {
            //         return Poll::Ready(
            //             bytes_to_result_vec::<R>(bytes).pop().expect("should have a single request"),
            //         );
            //     }
            // }
            ResultOpStateProj::OneSidedMemoryRegionLaunched(req) => {
                let mem_region = ready!(req.poll(cx));
                // SAFETY: `mem_region` is the reply region the owning PE allocated for this op's results, whole `Result<R, R>` records
                // from offset 0, so the `Result<R, R>` view keeps whole elements.
                let typed = unsafe { mem_region.clone().to_base::<Result<R, R>>() };
                // SAFETY: the owning PE wrote the results before its AM replied (the reply produced `mem_region`), nothing writes
                // the region afterwards, and the read stays inside it; `mem_region` is kept alive until the read completes.
                let rdma = unsafe { typed.get(0) };
                this.state.set(ResultOpState::Rdma(rdma, Some(mem_region)));
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            ResultOpStateProj::Done => already_completed("ArrayResultOpHandle"),
        };
        // OP-REPOST1: hand the output out once; before, a `block` after this re-ran the operation
        if res.is_ready() {
            this.state.set(ResultOpState::Done);
        }
        res
    }
}

/// a task handle for a batched array operation that returns results
#[pin_project(PinnedDrop)]
#[must_use = "Array operation handles do nothing unless polled or awaited, or 'spawn()' or 'block()' are called. Ignoring the resulting value with 'let _ = ...' will cause the operation to NOT BE executed."]
pub struct ArrayResultBatchOpHandle<R: AmDist> {
    pub(crate) array: LamellarByteArray, //prevents prematurely performing a local drop
    pub(crate) state: BatchResultOpState<R>, //reqs: ,
    results: Vec<MaybeUninit<Result<R, R>>>,
    /// How many entries of `results` have been written; `results` is converted to `Vec<Result<R, R>>` only once all are.
    filled: usize,
}

pub(crate) enum BatchResultOpState<R> {
    // Reqs(VecDeque<(AmHandle<Vec<Result<R, R>>>, Vec<usize>)>),
    // ByteReqs(VecDeque<(AmHandle<Vec<u8>>, Vec<usize>)>),
    OneSidedMemoryRegionReqs(VecDeque<(AmHandle<OneSidedMemoryRegion<u8>>, Vec<usize>)>),
    /// PERF-ATOM2: one op on one element of a scalar element type, whose reply carries the result
    Inline(AmHandle<Vec<u8>>),
    /// PERF-ATOM2: one op applied directly when first polled, blocked on or spawned
    Direct(Option<DirectOp<R>>),
    Launched(VecDeque<(LamellarTask<Vec<Result<R, R>>>, Vec<usize>)>),
    // ByteLaunched(VecDeque<(LamellarTask<Vec<u8>>, Vec<usize>)>),
    OneSidedMemoryRegionLaunched(
        VecDeque<(
            Option<LamellarTask<OneSidedMemoryRegion<u8>>>,
            Option<LamellarTask<Vec<Result<R, R>>>>,
            Vec<usize>,
            Option<OneSidedMemoryRegion<u8>>,
        )>,
    ),
    /// OP-REPOST1: `poll` returned the output; a later `block`, `spawn` or `poll` panics (`already_completed`)
    Done,
}

#[pinned_drop]
impl<R: AmDist> PinnedDrop for ArrayResultBatchOpHandle<R> {
    fn drop(self: Pin<&mut Self>) {
        let mut this = self.project();
        match &mut this.state {
            // BatchResultOpState::Reqs(reqs) => {
            //     RuntimeWarning::disable_warnings();
            //     for _ in reqs.drain(0..) {}
            //     RuntimeWarning::enable_warnings();
            //     RuntimeWarning::DroppedHandle("an ArrayResultBatchOpHandle").print();
            // }
            // BatchResultOpState::ByteReqs(reqs) => {
            //     RuntimeWarning::disable_warnings();
            //     for _ in reqs.drain(0..) {}
            //     RuntimeWarning::enable_warnings();
            //     RuntimeWarning::DroppedHandle("an ArrayResultBatchOpHandle").print();
            // }
            BatchResultOpState::Direct(Some(_)) => {
                *this.state = BatchResultOpState::Done;
                RuntimeWarning::DroppedHandle("an ArrayResultBatchOpHandle").print();
            }
            BatchResultOpState::Inline(req) if req.am.is_some() => {
                RuntimeWarning::disable_warnings();
                *this.state = BatchResultOpState::Done;
                RuntimeWarning::enable_warnings();
                RuntimeWarning::DroppedHandle("an ArrayResultBatchOpHandle").print();
            }
            BatchResultOpState::OneSidedMemoryRegionReqs(reqs) => {
                RuntimeWarning::disable_warnings();
                for _ in reqs.drain(0..) {}
                RuntimeWarning::enable_warnings();
                RuntimeWarning::DroppedHandle("an ArrayResultBatchOpHandle").print();
            }
            _ => {}
        }
    }
}

impl<R: AmDist + Dist> ArrayResultBatchOpHandle<R> {
    /// Spawn the array operation.
    ///
    /// This method will spawn the associated Array Operation on the work queue,
    /// initiating the remote operation.
    ///
    /// This function returns a handle that can be used to wait for the operation to complete
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.put(0, 42) }; // or other op like get, local_iter_mut, etc
    /// let task = handle.spawn();
    /// ```
    #[must_use = "this function returns a future used to poll for completion. Call '.await' on the future otherwise, if  it is ignored (via ' let _ = *.spawn()') or dropped the only way to ensure completion is calling 'wait_all()' on the world or array. Alternatively it may be acceptable to call '.block()' instead of 'spawn()'"]
    pub fn spawn(mut self) -> LamellarTask<Vec<Result<R, R>>> {
        match &mut self.state {
            // BatchResultOpState::Reqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<Result<R, R>>>, Vec<usize>)>>();
            //     self.state = BatchResultOpState::Launched(launched);
            //     self.array.team().spawn(self)
            // }
            // BatchResultOpState::ByteReqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<u8>>, Vec<usize>)>>();
            //     self.state = BatchResultOpState::ByteLaunched(launched);
            //     self.array.team().spawn(self)
            // }
            BatchResultOpState::Direct(_) => self.array.team().spawn(self),
            BatchResultOpState::Inline(req) => {
                req.launch();
                self.array.team().spawn(self)
            }
            BatchResultOpState::OneSidedMemoryRegionReqs(reqs) => {
                let launched = reqs
                    .drain(..)
                    .map(|(am, res)| (Some(am.spawn()), None, res, None))
                    .collect::<VecDeque<(
                        Option<LamellarTask<OneSidedMemoryRegion<u8>>>,
                        Option<LamellarTask<Vec<Result<R, R>>>>,
                        Vec<usize>,
                        Option<OneSidedMemoryRegion<u8>>,
                    )>>();
                self.state = BatchResultOpState::OneSidedMemoryRegionLaunched(launched);
                self.array.team().spawn(self)
            }
            // OP-REPOST1: launched by an earlier poll: the task drives the requests already in flight
            BatchResultOpState::Launched(_)
            | BatchResultOpState::OneSidedMemoryRegionLaunched(_) => self.array.team().spawn(self),
            BatchResultOpState::Done => already_completed("ArrayResultBatchOpHandle"),
        }
    }

    /// Block until the array operation completes.
    ///
    /// This method will block the calling thread until the associated Array Operation completes
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: UnsafeArray<usize> = UnsafeArray::new(&world, 100, Distribution::Block).block();
    /// let handle = unsafe { array.compare_exchange(0, 42, 0) };
    /// let result = handle.block();
    /// ```
    pub fn block(mut self) -> Vec<Result<R, R>> {
        RuntimeWarning::BlockingCall(
            "ArrayResultBatchOpHandle::block",
            "<handle>.spawn() or <handle>.await",
        )
        .print();
        match &mut self.state {
            // BatchResultOpState::Reqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<Result<R, R>>>, Vec<usize>)>>();
            //     self.state = BatchResultOpState::Launched(launched);
            //     self.array.team().block_on(self)
            // }
            // BatchResultOpState::ByteReqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<u8>>, Vec<usize>)>>();
            //     self.state = BatchResultOpState::ByteLaunched(launched);
            //     self.array.team().block_on(self)
            // }
            BatchResultOpState::Direct(_) => self.array.team().block_on(self),
            BatchResultOpState::Inline(req) => {
                req.launch();
                self.array.team().block_on(self)
            }
            BatchResultOpState::OneSidedMemoryRegionReqs(reqs) => {
                let launched = reqs
                    .drain(..)
                    .map(|(am, res)| (Some(am.spawn()), None, res, None))
                    .collect::<VecDeque<(
                        Option<LamellarTask<OneSidedMemoryRegion<u8>>>,
                        Option<LamellarTask<Vec<Result<R, R>>>>,
                        Vec<usize>,
                        Option<OneSidedMemoryRegion<u8>>,
                    )>>();
                self.state = BatchResultOpState::OneSidedMemoryRegionLaunched(launched);
                self.array.team().block_on(self)
            }
            BatchResultOpState::Launched(_)
            | BatchResultOpState::OneSidedMemoryRegionLaunched(_) => {
                self.array.team().block_on(self)
            }
            BatchResultOpState::Done => already_completed("ArrayResultBatchOpHandle"),
        }
    }
}

impl<R: Dist + PartialEq> From<ArrayResultBatchOpHandle<R>> for ArrayResultOpHandle<R> {
    fn from(mut req: ArrayResultBatchOpHandle<R>) -> Self {
        if let BatchResultOpState::Direct(op) = &mut req.state {
            let op = op.take();
            req.state = BatchResultOpState::Done;
            return Self {
                array: req.array.clone(),
                state: ResultOpState::Direct(op),
            };
        }
        if let BatchResultOpState::Inline(_) = req.state {
            let BatchResultOpState::Inline(am) = std::mem::replace(
                &mut req.state,
                BatchResultOpState::Launched(VecDeque::new()),
            ) else {
                unreachable!()
            };
            return Self {
                array: req.array.clone(),
                state: ResultOpState::Inline(am),
            };
        }
        let handle = match &mut req.state {
            BatchResultOpState::Inline(_) => unreachable!("taken above"),
            BatchResultOpState::Direct(_) => unreachable!("taken above"),
            BatchResultOpState::Done => already_completed("ArrayResultBatchOpHandle"),
            // BatchResultOpState::Reqs(reqs) => Self {
            //     array: req.array.clone(),
            //     state: ResultOpState::Req(reqs.pop_front().unwrap().0),
            // },
            // BatchResultOpState::ByteReqs(reqs) => Self {
            //     array: req.array.clone(),
            //     state: ResultOpState::ByteReq(reqs.pop_front().unwrap().0),
            // },
            BatchResultOpState::OneSidedMemoryRegionReqs(reqs) => Self {
                array: req.array.clone(),
                state: ResultOpState::OneSidedMemoryRegionReq(reqs.pop_front().unwrap().0),
            },
            BatchResultOpState::Launched(reqs) => Self {
                array: req.array.clone(),
                state: ResultOpState::Launched(reqs.pop_front().unwrap().0),
            },
            // BatchResultOpState::ByteLaunched(reqs) => Self {
            //     array: req.array.clone(),
            //     state: ResultOpState::ByteLaunched(reqs.pop_front().unwrap().0),
            // },
            BatchResultOpState::OneSidedMemoryRegionLaunched(reqs) => Self {
                array: req.array.clone(),
                state: ResultOpState::OneSidedMemoryRegionLaunched(
                    reqs.pop_front()
                        .unwrap()
                        .0
                        .expect("Expected a launched task"),
                ),
            },
        };
        req.state = BatchResultOpState::Launched(VecDeque::new());
        handle
    }
}

impl<R: AmDist> ArrayResultBatchOpHandle<R> {
    // pub(crate) fn new(
    //     array: LamellarByteArray,
    //     reqs: VecDeque<(AmHandle<Vec<Result<R, R>>>, Vec<usize>)>,
    //     max_index: usize,
    // ) -> Self {
    //     let mut results = Vec::with_capacity(max_index);
    //     unsafe {
    //         results.set_len(max_index);
    //     }
    //     Self {
    //         array,
    //         state: BatchResultOpState::Reqs(reqs),
    //         results,
    //     }
    // }

    /// PERF-ATOM2: the handle of one op applied directly (see `UnsafeArray::direct_elem`); it is applied when
    /// the handle is first polled, blocked on or spawned.
    pub(crate) fn new_direct(array: LamellarByteArray, op: DirectOp<R>) -> Self {
        Self {
            array,
            state: BatchResultOpState::Direct(Some(op)),
            results: vec![MaybeUninit::uninit()],
            filled: 0,
        }
    }

    /// PERF-ATOM2: the handle of one op on one element of a scalar element type (see `UnsafeArray::single_op_inline`).
    pub(crate) fn new_inline(array: LamellarByteArray, req: AmHandle<Vec<u8>>) -> Self {
        Self {
            array,
            state: BatchResultOpState::Inline(req),
            results: vec![MaybeUninit::uninit()],
            filled: 0,
        }
    }

    pub(crate) fn new_one_sided_memory_region(
        array: LamellarByteArray,
        reqs: VecDeque<(AmHandle<OneSidedMemoryRegion<u8>>, Vec<usize>)>,
        max_index: usize,
    ) -> Self {
        let mut results = Vec::with_capacity(max_index);
        results.resize_with(max_index, MaybeUninit::uninit);
        Self {
            array,
            state: BatchResultOpState::OneSidedMemoryRegionReqs(reqs),
            results,
            filled: 0,
        }
    }

    // pub(crate) fn new_bytes(
    //     array: LamellarByteArray,
    //     reqs: VecDeque<(AmHandle<Vec<u8>>, Vec<usize>)>,
    //     max_index: usize,
    // ) -> Self {
    //     let mut results = Vec::with_capacity(max_index);
    //     unsafe {
    //         results.set_len(max_index);
    //     }
    //     Self {
    //         array,
    //         state: BatchResultOpState::ByteReqs(reqs),
    //         results,
    //     }
    // }
}

impl<R: AmDist + Dist> Future for ArrayResultBatchOpHandle<R> {
    type Output = Vec<Result<R, R>>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        match &mut this.state {
            BatchResultOpState::Done => already_completed("ArrayResultBatchOpHandle"),
            // BatchResultOpState::Reqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<Result<R, R>>>, Vec<usize>)>>();
            //     *this.state = BatchResultOpState::Launched(launched);
            //     cx.waker().wake_by_ref();
            //     return Poll::Pending;
            // }
            // BatchResultOpState::ByteReqs(reqs) => {
            //     let launched = reqs
            //         .drain(..)
            //         .map(|(am, res)| (am.spawn(), res))
            //         .collect::<VecDeque<(LamellarTask<Vec<u8>>, Vec<usize>)>>();
            //     *this.state = BatchResultOpState::ByteLaunched(launched);
            //     cx.waker().wake_by_ref();
            //     return Poll::Pending;
            // }
            BatchResultOpState::Direct(op) => {
                let op = op
                    .take()
                    .expect("a direct op handle holds its op until it is applied");
                this.results[0].write(op.result());
                *this.filled += 1;
            }
            BatchResultOpState::Inline(req) => {
                let bytes = ready!(Future::poll(Pin::new(req), cx));
                for (idx, val) in single_op_result(bytes).into_iter().enumerate() {
                    this.results[idx].write(val);
                    *this.filled += 1;
                }
            }
            BatchResultOpState::OneSidedMemoryRegionReqs(reqs) => {
                let launched = reqs
                    .drain(..)
                    .map(|(am, res)| (Some(am.spawn()), None, res, None))
                    .collect::<VecDeque<(
                        Option<LamellarTask<OneSidedMemoryRegion<u8>>>,
                        Option<LamellarTask<Vec<Result<R, R>>>>,
                        Vec<usize>,
                        Option<OneSidedMemoryRegion<u8>>,
                    )>>();
                *this.state = BatchResultOpState::OneSidedMemoryRegionLaunched(launched);
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            BatchResultOpState::Launched(reqs) => {
                while let Some(mut req) = reqs.pop_front() {
                    match Future::poll(Pin::new(&mut req.0), cx) {
                        Poll::Pending => {
                            reqs.push_front(req);
                            return Poll::Pending;
                        }
                        Poll::Ready(mut res) => {
                            for (val, idx) in res.drain(..).zip(req.1.iter()) {
                                this.results[*idx].write(val);
                                *this.filled += 1;
                            }
                        }
                    }
                }
            }
            // BatchResultOpState::ByteLaunched(reqs) => {
            //     while let Some(mut req) = reqs.pop_front() {
            //         match Future::poll(Pin::new(&mut req.0), cx) {
            //             Poll::Pending => {
            //                 reqs.push_front(req);
            //                 return Poll::Pending;
            //             }
            //             Poll::Ready(bytes) => {
            //                 let mut res = bytes_to_result_vec::<R>(bytes);
            //                 for (val, idx) in res.drain(..).zip(req.1.iter()) {
            //                     this.results[*idx] = val;
            //                 }
            //             }
            //         }
            //     }
            // }
            BatchResultOpState::OneSidedMemoryRegionLaunched(reqs) => {
                // Poll EVERY sub-batch, not just the head of the queue (see ArrayFetchBatchOpHandle::poll).
                let mut pending = VecDeque::with_capacity(reqs.len());
                while let Some(mut req) = reqs.pop_front() {
                    if let Some(mem_region) = req.0.as_mut() {
                        match Future::poll(Pin::new(mem_region), cx) {
                            Poll::Ready(mem_region) => {
                                let num_bytes = mem_region.len();
                                // SAFETY: `mem_region` is the reply region the owning PE allocated for this op's results, whole `Result<R, R>` records
                                // from offset 0, so the `Result<R, R>` view keeps whole elements.
                                let typed = unsafe { mem_region.clone().to_base::<Result<R, R>>() };
                                // SAFETY: the owning PE wrote the results before its AM replied (the reply produced `mem_region`), nothing writes
                                // the region afterwards, and the read stays inside it; `mem_region` is kept alive until the read completes.
                                let data_task = unsafe {
                                    typed
                                        .get_buffer(
                                            0,
                                            num_bytes / std::mem::size_of::<Result<R, R>>(),
                                        )
                                        .spawn()
                                };
                                req.0 = None;
                                req.1 = Some(data_task);
                                req.3 = Some(mem_region);
                            }
                            Poll::Pending => {
                                pending.push_back(req);
                                continue;
                            }
                        }
                    }
                    if let Some(rdma) = req.1.as_mut() {
                        match Future::poll(Pin::new(rdma), cx) {
                            Poll::Pending => pending.push_back(req),
                            Poll::Ready(data) => {
                                drop(req.3.take());
                                for (val, idx) in data.into_iter().zip(req.2.iter()) {
                                    this.results[*idx].write(val);
                                    *this.filled += 1;
                                }
                            }
                        }
                    } else {
                        panic!("Both OneSidedMemoryRegion and Rdma are None");
                    }
                }
                if !pending.is_empty() {
                    *reqs = pending;
                    return Poll::Pending;
                }
            }
        }
        assert_eq!(
            *this.filled,
            this.results.len(),
            "a batched array operation completed without producing a result for every index"
        );
        // OP-REPOST1: hand the results out once (a later call would find `results` taken)
        *this.state = BatchResultOpState::Done;
        // SAFETY: the assertion above shows that every one of the `results.len()` entries was written exactly once.
        Poll::Ready(unsafe { assume_init_vec(std::mem::take(this.results)) })
    }
}
