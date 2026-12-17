use std::{
    mem::MaybeUninit,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use pin_project::{pin_project, pinned_drop};
use tracing::trace;

use crate::{
    LamellarTask,
    active_messaging::AMCounters,
    lamellae::{
        CommAllocRdma,
        comm::rdma::{
            RdmaGetBufferFuture, RdmaGetBufferHandle, RdmaGetFuture, RdmaGetHandle,
            RdmaGetIntoBufferFuture, RdmaGetIntoBufferHandle, RdmaHandle, RdmaPutFuture, Remote,
            take_filled_vec,
        },
    },
    memregion::{AsLamellarBuffer, LamellarBuffer, MemregionRdmaInputInner},
    warnings::RuntimeWarning,
};

use super::{
    Scheduler,
    fabric::{
        AllocFlushState, GetWait, OneSidedUcxBasicAlloc, StagedGet, UcxBasicAlloc, UcxBasicRequest,
        UcxStagingWait,
    },
};

#[derive(Clone)]
pub(super) enum AllocOp<T: Remote> {
    Put(usize, T),
    PutBuf(usize, MemregionRdmaInputInner<T>),
    PutAll(Vec<usize>, T),
    PutAllBuf(Vec<usize>, MemregionRdmaInputInner<T>),
}

/// Drop guard for a get future dropped while its get is in flight (select, timeout, task abort, or a handle that was
/// polled and then dropped): UCX may still be writing the destination (`result`, `dst`, a staging block), which is
/// freed right after `drop` returns. Blocks, driving progress, until the get has completed (H-9). Free when it
/// already completed. (A put completes locally before its future gets its request, so puts need no guard.)
fn wait_in_flight(request: Option<&mut UcxBasicRequest>) {
    if let Some(request) = request
        && let Err(e) = request.wait_local()
    {
        // The future is being dropped, so there is nobody to report to; the transfer is over either way.
        tracing::warn!("ucx get of a dropped handle failed: {:?}", e);
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicPutFuture<T: Remote> {
    alloc: UcxBasicAlloc,
    offset: usize,
    op: AllocOp<T>,
    local_op: bool,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    request: Option<UcxBasicRequest>,
    flush_state: AllocFlushState,
}

impl<T: Remote> UcxBasicPutFuture<T> {
    fn inner_put(&mut self, pe: usize, src: T) {
        self.request = unsafe {
            UcxBasicAlloc::put_inner(
                &self.alloc,
                pe,
                self.offset,
                std::slice::from_ref(&src),
                false,
                true,
            )
        };
    }
    fn inner_put_buf(&mut self, pe: usize, src: &MemregionRdmaInputInner<T>) {
        trace!(
            "putting src: {:?} dst: {:?} len: {} num bytes {}",
            src.as_ptr(),
            self.alloc.start() + self.offset,
            src.len(),
            src.len() * std::mem::size_of::<T>()
        );
        self.request = unsafe {
            UcxBasicAlloc::put_inner(&self.alloc, pe, self.offset, src.as_slice(), false, true)
        };
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn inner_put_all(&mut self, pes: &Vec<usize>, src: T) {
        for pe in pes {
            self.inner_put(*pe, src);
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn inner_put_all_buf(&mut self, pes: &Vec<usize>, src: &MemregionRdmaInputInner<T>) {
        for pe in pes {
            self.inner_put_buf(*pe, src);
        }
    }

    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.spawned = true;
        match self.op.clone() {
            AllocOp::Put(pe, src) => {
                self.inner_put(pe, src);
            }
            AllocOp::PutBuf(pe, src) => {
                self.inner_put_buf(pe, &src);
            }
            AllocOp::PutAll(pes, src) => {
                self.inner_put_all(&pes, src);
            }
            AllocOp::PutAllBuf(pes, src) => {
                self.inner_put_all_buf(&pes, &src);
            }
        }
    }
    pub(crate) fn block(mut self) {
        self.exec_op();
        if let Some(request) = self.request.take() {
            request.wait().expect("ucx put failed");
        } else if !self.local_op {
            self.alloc.wait_rma();
        }
        self.spawned = true;
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for UcxBasicPutFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T: Remote> From<UcxBasicPutFuture<T>> for RdmaHandle<T> {
    fn from(f: UcxBasicPutFuture<T>) -> RdmaHandle<T> {
        RdmaHandle {
            future: RdmaPutFuture::UcxBasic(f),
        }
    }
}

impl<T: Remote> Future for UcxBasicPutFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        *this.spawned = true;
        if let Some(request) = this.request.as_mut() {
            match request.poll_wait() {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx put failed: {:?}", e),
            }
        } else if !*this.local_op {
            match this.alloc.poll_wait_rma(this.flush_state) {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx put failed: {:?}", e),
            }
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicGetFuture<T> {
    alloc: UcxBasicAlloc,
    pe: usize,
    offset: usize,
    local_op: bool,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    /// The get's destination; initialised once the get has completed.
    result: Box<MaybeUninit<T>>,
    request: Option<UcxBasicRequest>,
    flush_state: AllocFlushState,
}

impl<T: Remote> UcxBasicGetFuture<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        unsafe {
            self.request = self.alloc.inner_get(
                self.pe,
                self.offset,
                false,
                std::slice::from_mut(&mut *self.result),
            );
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> T {
        self.exec_at();
        if let Some(request) = self.request.take() {
            request.wait().expect("ucx get failed");
        } else if !self.local_op {
            self.alloc.wait_rma();
        }
        // SAFETY: the request (or, for a get issued without one, the allocation's RMA flush) has completed
        // successfully, or the get was a local or same-node copy that finished before `inner_get` returned. A request
        // or flush that completes with an error panics before this point (`expect` / `panic!` on the `Err` arm); so
        // every byte of `result` was written with the source PE's `T`, a valid `T` by the `get` contract.
        unsafe { self.result.assume_init_read() }
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<T> {
        self.exec_at();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for UcxBasicGetFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        wait_in_flight(self.project().request.as_mut());
    }
}

impl<T: Remote> From<UcxBasicGetFuture<T>> for RdmaGetHandle<T> {
    fn from(f: UcxBasicGetFuture<T>) -> RdmaGetHandle<T> {
        RdmaGetHandle {
            future: RdmaGetFuture::UcxBasic(f),
        }
    }
}

impl<T: Remote> Future for UcxBasicGetFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        let this = self.project();
        if let Some(request) = this.request.as_mut() {
            match request.poll_wait() {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx get failed: {:?}", e),
            }
        } else if !*this.local_op {
            match this.alloc.poll_wait_rma(this.flush_state) {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx get failed: {:?}", e),
            }
        }

        // SAFETY: the request (or, for a get issued without one, the allocation's RMA flush) has completed
        // successfully, or the get was a local or same-node copy that finished before `inner_get` returned. A request
        // or flush that completes with an error panics before this point (`expect` / `panic!` on the `Err` arm); so
        // every byte of `result` was written with the source PE's `T`, a valid `T` by the `get` contract. `T: Copy`, so
        // a later poll may read it again.
        Poll::Ready(unsafe { this.result.assume_init_read() })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicGetBufferFuture<T> {
    alloc: UcxBasicAlloc,
    pe: usize,
    offset: usize,
    len: usize,
    local_op: bool,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    /// Capacity `len`, length 0 until the get completes: its spare capacity is the destination (directly, or through
    /// `staged`).
    result: Vec<T>,
    request: Option<UcxBasicRequest>,
    /// The get is landing in a staging block; `result` is filled from it when the get completes.
    staged: Option<StagedGet<MaybeUninit<T>>>,
    /// The get has been issued (it is deferred while the staging pool is empty).
    issued: bool,
    /// Our place in the queue for a staging block, while waiting for one.
    staging_wait: Option<UcxStagingWait>,
    flush_state: AllocFlushState,
}

impl<T: Remote> UcxBasicGetBufferFuture<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    /// Issue the get; `false` if it could not be issued yet (the staging pool was empty and `wait` said not to fall back).
    fn issue(&mut self, wait: GetWait<'_, '_>) -> bool {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.issued {
            return true;
        }
        // `result` is a fresh `Vec`: never registered memory, so it may be staged. The get writes its spare capacity
        // (uninitialised); the length is set only after completion.
        let issued = unsafe {
            self.alloc.inner_get_staged(
                self.pe,
                self.offset,
                false,
                &mut self.result.spare_capacity_mut()[..self.len],
                false,
                wait,
            )
        };
        match issued {
            Some((request, staged)) => {
                self.request = request;
                self.staged = staged;
                self.issued = true;
                true
            }
            None => false,
        }
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.issue(GetWait::Fallback);
        self.spawned = true;
        if let Some(request) = self.request.take() {
            request.wait().expect("ucx get buffer failed");
        } else if !self.local_op {
            self.alloc.wait_rma();
        }
        if let Some(staged) = self.staged.take() {
            staged.finish();
        }
        // SAFETY: the request (or, for a get issued without one, the allocation's RMA flush) has completed
        // successfully, or the get was a local or same-node copy that finished before `inner_get` returned. A request
        // or flush that completes with an error panics before this point (`expect` / `panic!` on the `Err` arm), and a
        // staged get copies its block out in `finish` only after that check; so the first `len` spare elements of
        // `result` hold the source PE's `T`s, valid by the `get_buffer` contract.
        unsafe { take_filled_vec(&mut self.result, self.len) }
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // If the staging pool is empty the get is issued from `poll`, which can wait for a block.
        self.issue(GetWait::TryOnly);
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for UcxBasicGetBufferFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        let this = self.project();
        wait_in_flight(this.request.as_mut());
        // the request is over, so the staging block can go back to the pool rather than being leaked
        if let Some(staged) = this.staged.take() {
            staged.release();
        }
    }
}

impl<T: Remote> From<UcxBasicGetBufferFuture<T>> for RdmaGetBufferHandle<T> {
    fn from(f: UcxBasicGetBufferFuture<T>) -> RdmaGetBufferHandle<T> {
        RdmaGetBufferHandle {
            future: RdmaGetBufferFuture::UcxBasic(f),
        }
    }
}

impl<T: Remote> Future for UcxBasicGetBufferFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.issued {
            let mut slot = self.staging_wait.take();
            let issued = self.issue(GetWait::Wait(cx, &mut slot));
            self.staging_wait = slot;
            if !issued {
                return Poll::Pending;
            }
        }
        let this = self.project();
        *this.spawned = true;
        if let Some(request) = this.request.as_mut() {
            match request.poll_wait() {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx get buffer failed: {:?}", e),
            }
        } else if !*this.local_op {
            match this.alloc.poll_wait_rma(this.flush_state) {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx get buffer failed: {:?}", e),
            }
        }

        if let Some(staged) = this.staged.take() {
            staged.finish();
        }
        // SAFETY: the request (or, for a get issued without one, the allocation's RMA flush) has completed
        // successfully, or the get was a local or same-node copy that finished before `inner_get` returned. A request
        // or flush that completes with an error panics before this point (`expect` / `panic!` on the `Err` arm), and a
        // staged get copies its block out in `finish` only after that check; so the first `len` spare elements of
        // `result` hold the source PE's `T`s, valid by the `get_buffer` contract. A later poll gets an empty Vec.
        Poll::Ready(unsafe { take_filled_vec(this.result, *this.len) })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicGetIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    alloc: UcxBasicAlloc,
    pe: usize,
    offset: usize,
    local_op: bool,
    dst: LamellarBuffer<T, B>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    request: Option<UcxBasicRequest>,
    /// The get is landing in a staging block (`dst` is not registered); `dst` is filled from it when the get completes.
    staged: Option<StagedGet<T>>,
    /// The get has been issued (it is deferred while the staging pool is empty).
    issued: bool,
    /// Our place in the queue for a staging block, while waiting for one.
    staging_wait: Option<UcxStagingWait>,
    flush_state: AllocFlushState,
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxBasicGetIntoBufferFuture<T, B> {
    /// Issue the get; `false` if it could not be issued yet (the staging pool was empty and `wait` said not to fall back).
    fn issue(&mut self, wait: GetWait<'_, '_>) -> bool {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.issued {
            return true;
        }
        let registered = self.dst.is_registered();
        let issued = unsafe {
            UcxBasicAlloc::inner_get_staged(
                &self.alloc,
                self.pe,
                self.offset,
                false,
                self.dst.as_mut_slice(),
                registered,
                wait,
            )
        };
        match issued {
            Some((request, staged)) => {
                self.request = request;
                self.staged = staged;
                self.issued = true;
                true
            }
            None => false,
        }
    }
    pub(crate) fn block(mut self) {
        self.issue(GetWait::Fallback);
        if let Some(request) = self.request.take() {
            request.wait().expect("ucx get into buffer failed");
        } else if !self.local_op {
            self.alloc.wait_rma();
        }
        if let Some(staged) = self.staged.take() {
            staged.finish();
        }
        self.spawned = true;
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // If the staging pool is empty the get is issued from `poll`, which can wait for a block.
        self.issue(GetWait::TryOnly);
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop for UcxBasicGetIntoBufferFuture<T, B> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        let this = self.project();
        wait_in_flight(this.request.as_mut());
        // the request is over, so the staging block can go back to the pool rather than being leaked
        if let Some(staged) = this.staged.take() {
            staged.release();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<UcxBasicGetIntoBufferFuture<T, B>>
    for RdmaGetIntoBufferHandle<T, B>
{
    fn from(f: UcxBasicGetIntoBufferFuture<T, B>) -> RdmaGetIntoBufferHandle<T, B> {
        RdmaGetIntoBufferHandle {
            future: RdmaGetIntoBufferFuture::UcxBasic(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for UcxBasicGetIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.issued {
            let mut slot = self.staging_wait.take();
            let issued = self.issue(GetWait::Wait(cx, &mut slot));
            self.staging_wait = slot;
            if !issued {
                return Poll::Pending;
            }
        }
        let this = self.project();
        *this.spawned = true;
        if let Some(request) = this.request.as_mut() {
            match request.poll_wait() {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx get into buffer failed: {:?}", e),
            }
        } else if !*this.local_op {
            match this.alloc.poll_wait_rma(this.flush_state) {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx get into buffer failed: {:?}", e),
            }
        }

        if let Some(staged) = this.staged.take() {
            staged.finish();
        }
        Poll::Ready(())
    }
}

impl CommAllocRdma for UcxBasicAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        //  self.put_amt
        //     .fetch_add(src.len() * std::mem::size_of::<T>(), Ordering::SeqCst);
        trace!(
            "putting to dst: {:?} offset<T>: {:?} final addr{:x} len: 1 num bytes {}",
            self.start(),
            offset,
            self.start() + offset,
            std::mem::size_of::<T>()
        );
        let local_op = pe == self.my_pe;
        UcxBasicPutFuture {
            alloc: self.clone(),
            offset,
            op: AllocOp::Put(pe, src.into()),
            local_op,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }
    unsafe fn put_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        src: T,
        pe: usize,
        offset: usize,
    ) {
        let _ = unsafe {
            UcxBasicAlloc::put_inner(&self, pe, offset, std::slice::from_ref(&src), true, true)
        };
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        trace!(
            "put unmanaged to dst: {:x} offset<T>: {:?} final addr {:x} len: 1 num bytes {}",
            self.start(),
            offset,
            self.start() + offset,
            std::mem::size_of::<T>()
        );
        // for ucx put operation waiting on the request simply ensures the input buffer is free to reuse
        // not that the operation has completed on the remote side
        let _ = unsafe {
            UcxBasicAlloc::put_inner(&self, pe, offset, std::slice::from_ref(&src), false, false)
        };
    }
    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        //  self.put_amt
        //     .fetch_add(src.len() * std::mem::size_of::<T>(), Ordering::SeqCst);
        let local_op = pe == self.my_pe;
        UcxBasicPutFuture {
            alloc: self.clone(),
            offset,
            op: AllocOp::PutBuf(pe, src.into()),
            local_op,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }
    unsafe fn put_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) {
        let src = src.into();
        trace!(
            "putting src: {:?} dst: {:?} len: {} num bytes {}",
            src.as_ptr(),
            self.start() + offset,
            src.len(),
            src.len() * std::mem::size_of::<T>()
        );
        // for ucx put operation waiting on the request simply ensures the input buffer is free to reuse
        // not that the operation has completed on the remote side
        let _ =
            unsafe { UcxBasicAlloc::put_inner(&self, pe, offset, src.as_slice(), false, false) };
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T> {
        let pes = self.all_pes();
        UcxBasicPutFuture {
            alloc: self.clone(),
            offset,
            op: AllocOp::PutAll(pes, src),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            local_op: false,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }
    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize) {
        let pes = self.all_pes();
        for pe in pes {
            // for ucx put operation waiting on the request simply ensures the input buffer is free to reuse
            // not that the operation has completed on the remote side
            let _ = unsafe {
                UcxBasicAlloc::put_inner(
                    &self,
                    pe,
                    offset,
                    std::slice::from_ref(&src),
                    false,
                    false,
                )
            };
        }
    }
    unsafe fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T> {
        let pes = self.all_pes();
        UcxBasicPutFuture {
            alloc: self.clone(),
            offset,
            op: AllocOp::PutAllBuf(pes, src.into()),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            local_op: false,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }
    unsafe fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) {
        let src = src.into();
        let pes = self.all_pes();
        for pe in pes {
            trace!(
                "putting src: {:?} dst: {:?} len: {} num bytes {}",
                src.as_ptr(),
                self.start() + offset,
                src.len(),
                src.len() * std::mem::size_of::<T>()
            );
            // for ucx put operation waiting on the request simply ensures the input buffer is free to reuse
            // not that the operation has completed on the remote side
            let _ = unsafe {
                UcxBasicAlloc::put_inner(&self, pe, offset, src.as_slice(), false, false)
            };
        }
    }

    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        let local_op = pe == self.my_pe;
        UcxBasicGetFuture {
            alloc: self.clone(),
            pe,
            offset,
            local_op,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result: Box::new_uninit(),
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }

    unsafe fn blocking_get<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        let mut val = MaybeUninit::<T>::uninit();
        let val_slice = std::slice::from_mut(&mut val);
        let _ = unsafe { self.inner_get(pe, offset, true, val_slice) };
        // SAFETY: the blocking get above has returned, so every byte of `val` was written, by the local or same-node
        // copy or by the network get (straight into `val` or copied out of its staging block after completion). A
        // failed get does not return here: every error of the issue or of the wait panics in this backend, and a failed
        // transfer never counts as complete. So no unwritten byte is read; the bytes are the source PE's `T`, a valid
        // `T` by the caller's contract.
        unsafe { val.assume_init() }
    }

    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        trace!(
            "get buffer ucxalloc pe: {:?} index: {:?} num_elems: {:?} alloc {:?}",
            pe, offset, len, self
        );
        let local_op = pe == self.my_pe;
        UcxBasicGetBufferFuture {
            alloc: self.clone(),
            pe,
            offset,
            len,
            local_op,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result: Vec::with_capacity(len),
            request: None,
            staged: None,
            issued: false,
            staging_wait: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }

    unsafe fn blocking_get_buffer<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T> {
        let mut buf = Vec::<T>::with_capacity(len);
        let _ = unsafe {
            self.inner_get_staged(
                pe,
                offset,
                true,
                &mut buf.spare_capacity_mut()[..len],
                false,
                GetWait::Fallback,
            )
        };
        // SAFETY: the blocking get above has returned, so the first `len` elements of `buf`'s spare capacity were
        // written, by the local or same-node copy or by the network get (straight into the spare capacity or copied out
        // of its staging block after completion). A failed get does not return here: every error of the issue or of the
        // wait panics in this backend, and a failed transfer never counts as complete. So the length never covers
        // unwritten bytes; the bytes are the source PE's `T`s, valid by the caller's contract.
        unsafe { buf.set_len(len) };
        buf
    }

    unsafe fn get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        let local_op = pe == self.my_pe;
        UcxBasicGetIntoBufferFuture {
            alloc: self.clone(),
            pe,
            offset,
            local_op,
            dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            staged: None,
            issued: false,
            staging_wait: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }
    unsafe fn blocking_get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        let registered = dst.is_registered();
        let _ = unsafe {
            self.inner_get_staged(
                pe,
                offset,
                true,
                dst.as_mut_slice(),
                registered,
                GetWait::Fallback,
            )
        };
    }
    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        let _ = unsafe { UcxBasicAlloc::inner_get(&self, pe, offset, false, dst.as_mut_slice()) };
    }
}

impl CommAllocRdma for OneSidedUcxBasicAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "put called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );

        UcxBasicPutFuture {
            alloc: self.alloc.clone(),
            offset,
            op: AllocOp::Put(pe, src.into()),
            local_op: false,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }
    unsafe fn put_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        src: T,
        pe: usize,
        offset: usize,
    ) {
        assert_eq!(
            pe, self.remote_pe,
            "put_blocking called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let _ = unsafe {
            UcxBasicAlloc::put_inner(
                &self.alloc,
                pe,
                offset,
                std::slice::from_ref(&src),
                true,
                true,
            )
        };
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        assert_eq!(
            pe, self.remote_pe,
            "put_unmanaged called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        // for ucx put operation waiting on the request simply ensures the input buffer is free to reuse
        // not that the operation has completed on the remote side
        let _ = unsafe {
            UcxBasicAlloc::put_inner(
                &self.alloc,
                pe,
                offset,
                std::slice::from_ref(&src),
                false,
                false,
            )
        };
    }
    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "put_buffer called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );

        UcxBasicPutFuture {
            alloc: self.alloc.clone(),
            offset,
            op: AllocOp::PutBuf(pe, src.into()),
            local_op: false,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }
    unsafe fn put_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) {
        assert_eq!(
            pe, self.remote_pe,
            "put_buffer_unmanaged called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let src = src.into();
        // for ucx put operation waiting on the request simply ensures the input buffer is free to reuse
        // not that the operation has completed on the remote side
        let _ = unsafe {
            UcxBasicAlloc::put_inner(&self.alloc, pe, offset, src.as_slice(), false, false)
        };
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: this method's `CommAllocRdma` contract for every PE of the allocation, which for a one-sided
        // allocation is `self.remote_pe` only.
        unsafe { self.put(scheduler, counters, src, self.remote_pe, offset) }
    }
    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize) {
        // SAFETY: this method's `CommAllocRdma` contract for every PE of the allocation, which for a one-sided
        // allocation is `self.remote_pe` only.
        unsafe { self.put_unmanaged(src, self.remote_pe, offset) }
    }
    unsafe fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: this method's `CommAllocRdma` contract for every PE of the allocation, which for a one-sided
        // allocation is `self.remote_pe` only.
        unsafe { self.put_buffer(scheduler, counters, src, self.remote_pe, offset) }
    }
    unsafe fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) {
        // SAFETY: this method's `CommAllocRdma` contract for every PE of the allocation, which for a one-sided
        // allocation is `self.remote_pe` only.
        unsafe { self.put_buffer_unmanaged(src, self.remote_pe, offset) }
    }

    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "get called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        UcxBasicGetFuture {
            alloc: self.alloc.clone(),
            pe,
            offset,
            local_op: false,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result: Box::new_uninit(),
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }

    unsafe fn blocking_get<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        assert_eq!(
            pe, self.remote_pe,
            "blocking_get called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut val = MaybeUninit::<T>::uninit();
        let val_slice = std::slice::from_mut(&mut val);
        let _ = unsafe { self.alloc.inner_get(pe, offset, true, val_slice) };
        // SAFETY: the blocking get above has returned, so every byte of `val` was written, by the local or same-node
        // copy or by the network get (straight into `val` or copied out of its staging block after completion). A
        // failed get does not return here: every error of the issue or of the wait panics in this backend, and a failed
        // transfer never counts as complete. So no unwritten byte is read; the bytes are the source PE's `T`, a valid
        // `T` by the caller's contract.
        unsafe { val.assume_init() }
    }
    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "get_buffer called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        UcxBasicGetBufferFuture {
            alloc: self.alloc.clone(),
            pe,
            offset,
            len,
            local_op: false,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result: Vec::with_capacity(len),
            request: None,
            staged: None,
            issued: false,
            staging_wait: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }

    unsafe fn blocking_get_buffer<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T> {
        assert_eq!(
            pe, self.remote_pe,
            "blocking_get_buffer called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut dst = Vec::<T>::with_capacity(len);
        let _ = unsafe {
            self.alloc.inner_get_staged(
                pe,
                offset,
                true,
                &mut dst.spare_capacity_mut()[..len],
                false,
                GetWait::Fallback,
            )
        };
        // SAFETY: the blocking get above has returned, so the first `len` elements of `dst`'s spare capacity were
        // written, by the local or same-node copy or by the network get (straight into the spare capacity or copied out
        // of its staging block after completion). A failed get does not return here: every error of the issue or of the
        // wait panics in this backend, and a failed transfer never counts as complete. So the length never covers
        // unwritten bytes; the bytes are the source PE's `T`s, valid by the caller's contract.
        unsafe { dst.set_len(len) };
        dst
    }

    unsafe fn get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        assert_eq!(
            pe, self.remote_pe,
            "get_into_buffer called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        UcxBasicGetIntoBufferFuture {
            alloc: self.alloc.clone(),
            pe,
            offset,
            local_op: false,
            dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            staged: None,
            issued: false,
            staging_wait: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }
    unsafe fn blocking_get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        assert_eq!(
            pe, self.remote_pe,
            "blocking_get_into_buffer called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let registered = dst.is_registered();
        let _ = unsafe {
            UcxBasicAlloc::inner_get_staged(
                &self.alloc,
                pe,
                offset,
                true,
                dst.as_mut_slice(),
                registered,
                GetWait::Fallback,
            )
        };
    }
    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        assert_eq!(
            pe, self.remote_pe,
            "get_into_buffer_unmanaged called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let _ =
            unsafe { UcxBasicAlloc::inner_get(&self.alloc, pe, offset, false, dst.as_mut_slice()) };
    }
}
