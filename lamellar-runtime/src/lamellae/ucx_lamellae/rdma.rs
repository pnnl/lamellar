use std::{
    mem::MaybeUninit,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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

use crate::lamellae::ucx_common::error::Error;

use super::{
    Scheduler,
    fabric::{
        AllocFlushState, GetWait, OneSidedUcxAlloc, StagedGet, UcxAlloc, UcxRequest, UcxStagingWait,
    },
};

/// UCX-ERR1 (stage 1): a one-sided operation that UCX completed with an error: what it was, the peer and the worker
/// when known, and where the error surfaced (`request`: the operation's own request; `flush`: a worker or allocation flush
/// that stands in for a request).
#[derive(Debug, Clone, Copy)]
pub(crate) struct UcxOpError {
    op: &'static str,
    pe: Option<usize>,
    worker: Option<usize>,
    path: &'static str,
    status: Error,
}

impl UcxOpError {
    pub(crate) fn request(op: &'static str, pe: Option<usize>, status: Error) -> Self {
        UcxOpError {
            op,
            pe,
            worker: None,
            path: "request",
            status,
        }
    }
    pub(crate) fn flush(op: &'static str, pe: Option<usize>, status: Error) -> Self {
        UcxOpError {
            op,
            pe,
            worker: None,
            path: "flush",
            status,
        }
    }
    /// UCX-ERR1 / review F4: a flush of every endpoint of UCX worker `worker` that completed with an error.
    pub(crate) fn worker_flush(op: &'static str, worker: usize, status: Error) -> Self {
        UcxOpError {
            op,
            pe: None,
            worker: Some(worker),
            path: "flush",
            status,
        }
    }
}

/// UCX-ERR1 (stage 1): ends the process with one message naming the operation, the peer, the UCX status, the transport
/// chosen at start-up and the settings that matter (`comm::ucx_setup::rdma_error_message`). The endpoints use UCX's
/// default error handling, so an endpoint that hit a transport error stays failed and every operation on it fails:
/// this used to panic on every thread that waited on one (57 and 135 panics in one job). Only the first caller prints
/// and aborts; another thread that gets here meanwhile waits for the abort. Recovery (UCX's peer error mode and
/// re-creating the endpoint) is 0.10 work.
#[cold]
pub(crate) fn ucx_op_abort(my_pe: usize, e: UcxOpError) -> ! {
    use crate::lamellae::comm::ucx_setup::{RDMA_ERROR_SETTINGS, rdma_error_message};
    use std::io::Write;
    static ABORTING: AtomicBool = AtomicBool::new(false);
    if ABORTING.swap(true, Ordering::SeqCst) {
        loop {
            std::thread::park();
        }
    }
    let settings = RDMA_ERROR_SETTINGS
        .iter()
        .map(|k| (*k, std::env::var(k).ok()))
        .collect::<Vec<_>>();
    let msg = rdma_error_message(
        e.op,
        my_pe,
        e.pe,
        e.worker,
        e.path,
        &e.status,
        &format!("{:?}", e.status),
        super::fabric::ucx_lane_summary(),
        &settings,
    );
    let _ = std::io::stdout().flush();
    let _ = writeln!(std::io::stderr(), "{msg}");
    std::process::abort()
}

/// The peer of a put, when it has exactly one.
fn put_peer<T: Remote>(op: &AllocOp<T>) -> Option<usize> {
    match op {
        AllocOp::Put(pe, _) | AllocOp::PutBuf(pe, _) => Some(*pe),
        AllocOp::PutAll(..) | AllocOp::PutAllBuf(..) => None,
    }
}

/// Drop guard for a future dropped while its operation is in flight (select, timeout, task abort, or a handle that
/// was polled and then dropped): UCX may still be writing the get's destination (`result`, `dst`, a staging block)
/// or reading the put's boxed source, all freed right after `drop` returns. Blocks, driving progress, until each
/// request has completed locally (H-9). Free when the operation already completed.
fn wait_in_flight<'a>(requests: impl IntoIterator<Item = &'a mut UcxRequest>) {
    for request in requests {
        if let Err(e) = request.wait_local() {
            // The future is being dropped, so there is nobody to report to; the transfer is over either way.
            tracing::warn!("ucx operation of a dropped handle failed: {:?}", e);
        }
    }
}

#[derive(Clone)]
pub(super) enum AllocOp<T: Remote> {
    // Scalar sources are boxed: a ticketed put reads the source at DMA-completion
    // time, which happens after `exec_op` returns and the future has potentially
    // been moved (into `spawn_task`) while the op is in flight -- an inline `T`
    // would leave the NIC reading a stale, already-popped stack frame.
    Put(usize, Box<T>),
    PutBuf(usize, MemregionRdmaInputInner<T>),
    PutAll(Vec<usize>, Box<T>),
    PutAllBuf(Vec<usize>, MemregionRdmaInputInner<T>),
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxPutFuture<T: Remote> {
    alloc: UcxAlloc,
    offset: usize,
    op: AllocOp<T>,
    local_op: bool,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    // One entry per issued RDMA op. `PutAll`/`PutAllBuf` issue one op per destination
    // PE, and every op's completion must be tracked -- a single `Option` slot here
    // previously dropped (and thus never awaited) every PE's request but the last.
    requests: Vec<UcxRequest>,
    flush_state: AllocFlushState,
}

impl<T: Remote> UcxPutFuture<T> {
    // `src` is a raw pointer into the `Box<T>` owned by `self.op`, which lives as
    // long as this future does -- never a by-value copy that could be popped off
    // some other stack frame before the (possibly deferred) local completion.
    fn inner_put(&mut self, pe: usize, src: *const T) {
        if let Some(request) = unsafe {
            UcxAlloc::put_inner(
                &self.alloc,
                pe,
                self.offset,
                std::slice::from_raw_parts(src, 1),
                false,
                true,
            )
        } {
            self.requests.push(request);
        }
    }
    fn inner_put_buf(&mut self, pe: usize, src: &MemregionRdmaInputInner<T>) {
        trace!(
            "putting src: {:?} dst: {:?} len: {} num bytes {}",
            src.as_ptr(),
            self.alloc.start() + self.offset,
            src.len(),
            src.len() * std::mem::size_of::<T>()
        );
        if let Some(request) = unsafe {
            UcxAlloc::put_inner(&self.alloc, pe, self.offset, src.as_slice(), false, true)
        } {
            self.requests.push(request);
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn inner_put_all(&mut self, pes: &[usize], src: *const T) {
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
        match &self.op {
            AllocOp::Put(pe, src) => {
                let pe = *pe;
                let ptr: *const T = &raw const **src;
                self.inner_put(pe, ptr);
            }
            AllocOp::PutAll(pes, src) => {
                let pes = pes.clone();
                let ptr: *const T = &raw const **src;
                self.inner_put_all(&pes, ptr);
            }
            AllocOp::PutBuf(pe, src) => {
                let pe = *pe;
                let src = src.clone();
                self.inner_put_buf(pe, &src);
            }
            AllocOp::PutAllBuf(pes, src) => {
                let pes = pes.clone();
                let src = src.clone();
                self.inner_put_all_buf(&pes, &src);
            }
        }
    }
    pub(crate) fn block(mut self) {
        self.exec_op();
        if !self.requests.is_empty() {
            for request in self.requests.drain(..) {
                if let Err(e) = request.wait() {
                    ucx_op_abort(
                        self.alloc.my_pe,
                        UcxOpError::request("put", put_peer(&self.op), e),
                    );
                }
            }
        } else if !self.local_op {
            self.alloc.wait_rma();
        }
        self.spawned = true;
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        self.spawned = true;
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for UcxPutFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        wait_in_flight(self.project().requests.iter_mut());
    }
}

impl<T: Remote> From<UcxPutFuture<T>> for RdmaHandle<T> {
    fn from(f: UcxPutFuture<T>) -> RdmaHandle<T> {
        RdmaHandle {
            future: RdmaPutFuture::Ucx(f),
        }
    }
}

impl<T: Remote> Future for UcxPutFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        *this.spawned = true;
        if !this.requests.is_empty() {
            let mut pending = false;
            this.requests
                .retain_mut(|request| match request.poll_wait(cx) {
                    Poll::Pending => {
                        pending = true;
                        true
                    }
                    Poll::Ready(Ok(())) => false,
                    Poll::Ready(Err(e)) => ucx_op_abort(
                        this.alloc.my_pe,
                        UcxOpError::request("put", put_peer(this.op), e),
                    ),
                });
            if pending {
                // D5/U3: `poll_wait` already self-rewakes when it couldn't take the progress
                // lock, and otherwise trusts the ticket's registered waker -- don't hammer the
                // executor with an unconditional rewake on top of that here.
                return Poll::Pending;
            }
        } else if !*this.local_op {
            match this.alloc.poll_wait_rma(this.flush_state) {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => ucx_op_abort(
                    this.alloc.my_pe,
                    UcxOpError::flush("put", put_peer(this.op), e),
                ),
            }
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxGetFuture<T> {
    alloc: UcxAlloc,
    pe: usize,
    offset: usize,
    local_op: bool,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    /// The get's destination; initialised once the get has completed.
    result: Box<MaybeUninit<T>>,
    request: Option<UcxRequest>,
    flush_state: AllocFlushState,
}

impl<T: Remote> UcxGetFuture<T> {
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
            if let Err(e) = request.wait() {
                ucx_op_abort(
                    self.alloc.my_pe,
                    UcxOpError::request("get", Some(self.pe), e),
                );
            }
        } else if !self.local_op {
            self.alloc.wait_rma();
        }
        // SAFETY: the request (or, for a get issued without one, the allocation's RMA flush) has completed
        // successfully, or the get was a local or same-node copy that finished before `inner_get` returned. A request
        // or flush that completes with an error aborts the process before this point (`ucx_op_abort`); so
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
impl<T> PinnedDrop for UcxGetFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        wait_in_flight(self.project().request.as_mut());
    }
}

impl<T: Remote> From<UcxGetFuture<T>> for RdmaGetHandle<T> {
    fn from(f: UcxGetFuture<T>) -> RdmaGetHandle<T> {
        RdmaGetHandle {
            future: RdmaGetFuture::Ucx(f),
        }
    }
}

impl<T: Remote> Future for UcxGetFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        let this = self.project();
        if let Some(request) = this.request.as_mut() {
            match request.poll_wait(cx) {
                // D5/U3: `poll_wait` already self-rewakes when it couldn't take the progress
                // lock, and otherwise trusts the ticket's registered waker.
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => ucx_op_abort(
                    this.alloc.my_pe,
                    UcxOpError::request("get", Some(*this.pe), e),
                ),
            }
        } else if !*this.local_op {
            match this.alloc.poll_wait_rma(this.flush_state) {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => ucx_op_abort(
                    this.alloc.my_pe,
                    UcxOpError::flush("get", Some(*this.pe), e),
                ),
            }
        }

        // SAFETY: the request (or, for a get issued without one, the allocation's RMA flush) has completed
        // successfully, or the get was a local or same-node copy that finished before `inner_get` returned. A request
        // or flush that completes with an error aborts the process before this point (`ucx_op_abort`); so
        // every byte of `result` was written with the source PE's `T`, a valid `T` by the `get` contract. `T: Copy`, so
        // a later poll may read it again.
        Poll::Ready(unsafe { this.result.assume_init_read() })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxGetBufferFuture<T> {
    alloc: UcxAlloc,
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
    request: Option<UcxRequest>,
    /// The get is landing in a staging block; `result` is filled from it when the get completes.
    staged: Option<StagedGet<MaybeUninit<T>>>,
    /// The get has been issued (it is deferred while the staging pool is empty).
    issued: bool,
    /// Our place in the queue for a staging block, while waiting for one.
    staging_wait: Option<UcxStagingWait>,
    flush_state: AllocFlushState,
}

impl<T: Remote> UcxGetBufferFuture<T> {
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
            if let Err(e) = request.wait() {
                ucx_op_abort(
                    self.alloc.my_pe,
                    UcxOpError::request("get_buffer", Some(self.pe), e),
                );
            }
        } else if !self.local_op {
            self.alloc.wait_rma();
        }
        if let Some(staged) = self.staged.take() {
            staged.finish();
        }
        // SAFETY: the request (or, for a get issued without one, the allocation's RMA flush) has completed
        // successfully, or the get was a local or same-node copy that finished before `inner_get` returned. A request
        // or flush that completes with an error aborts the process before this point (`ucx_op_abort`), and a
        // staged get copies its block out in `finish` only after that check; so the first `len` spare elements of
        // `result` hold the source PE's `T`s, valid by the `get_buffer` contract.
        unsafe { take_filled_vec(&mut self.result, self.len) }
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // If the staging pool is empty the get is issued from `poll`, which can wait for a block.
        self.issue(GetWait::TryOnly);
        self.spawned = true;
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for UcxGetBufferFuture<T> {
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

impl<T: Remote> From<UcxGetBufferFuture<T>> for RdmaGetBufferHandle<T> {
    fn from(f: UcxGetBufferFuture<T>) -> RdmaGetBufferHandle<T> {
        RdmaGetBufferHandle {
            future: RdmaGetBufferFuture::Ucx(f),
        }
    }
}

impl<T: Remote> Future for UcxGetBufferFuture<T> {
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
            match request.poll_wait(cx) {
                // D5/U3: `poll_wait` already self-rewakes when it couldn't take the progress
                // lock, and otherwise trusts the ticket's registered waker.
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => ucx_op_abort(
                    this.alloc.my_pe,
                    UcxOpError::request("get_buffer", Some(*this.pe), e),
                ),
            }
        } else if !*this.local_op {
            match this.alloc.poll_wait_rma(this.flush_state) {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => ucx_op_abort(
                    this.alloc.my_pe,
                    UcxOpError::flush("get_buffer", Some(*this.pe), e),
                ),
            }
        }

        if let Some(staged) = this.staged.take() {
            staged.finish();
        }
        // SAFETY: the request (or, for a get issued without one, the allocation's RMA flush) has completed
        // successfully, or the get was a local or same-node copy that finished before `inner_get` returned. A request
        // or flush that completes with an error aborts the process before this point (`ucx_op_abort`), and a
        // staged get copies its block out in `finish` only after that check; so the first `len` spare elements of
        // `result` hold the source PE's `T`s, valid by the `get_buffer` contract. A later poll gets an empty Vec.
        Poll::Ready(unsafe { take_filled_vec(this.result, *this.len) })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxGetIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    alloc: UcxAlloc,
    pe: usize,
    offset: usize,
    local_op: bool,
    dst: LamellarBuffer<T, B>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    request: Option<UcxRequest>,
    /// The get is landing in a staging block (`dst` is not registered); `dst` is filled from it when the get completes.
    staged: Option<StagedGet<T>>,
    /// The get has been issued (it is deferred while the staging pool is empty).
    issued: bool,
    /// Our place in the queue for a staging block, while waiting for one.
    staging_wait: Option<UcxStagingWait>,
    flush_state: AllocFlushState,
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxGetIntoBufferFuture<T, B> {
    /// Issue the get; `false` if it could not be issued yet (the staging pool was empty and `wait` said not to fall back).
    fn issue(&mut self, wait: GetWait<'_, '_>) -> bool {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.issued {
            return true;
        }
        let registered = self.dst.is_registered();
        let issued = unsafe {
            UcxAlloc::inner_get_staged(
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
            if let Err(e) = request.wait() {
                ucx_op_abort(
                    self.alloc.my_pe,
                    UcxOpError::request("get_into_buffer", Some(self.pe), e),
                );
            }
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
        self.spawned = true;
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop for UcxGetIntoBufferFuture<T, B> {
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

impl<T: Remote, B: AsLamellarBuffer<T>> From<UcxGetIntoBufferFuture<T, B>>
    for RdmaGetIntoBufferHandle<T, B>
{
    fn from(f: UcxGetIntoBufferFuture<T, B>) -> RdmaGetIntoBufferHandle<T, B> {
        RdmaGetIntoBufferHandle {
            future: RdmaGetIntoBufferFuture::Ucx(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxGetIntoBufferFuture<T, B> {
    /// The body of `poll`, with a UCX error returned instead of handled (UCX-ERR1 stage 1: `poll` turns it into one
    /// abort; stage 2 in 0.10 can hand it to the caller instead).
    fn poll_complete(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), UcxOpError>> {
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
            match request.poll_wait(cx) {
                // D5/U3: `poll_wait` already self-rewakes when it couldn't take the progress
                // lock, and otherwise trusts the ticket's registered waker.
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => {
                    return Poll::Ready(Err(UcxOpError::request(
                        "get_into_buffer",
                        Some(*this.pe),
                        e,
                    )));
                }
            }
        } else if !*this.local_op {
            match this.alloc.poll_wait_rma(this.flush_state) {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => {
                    return Poll::Ready(Err(UcxOpError::flush(
                        "get_into_buffer",
                        Some(*this.pe),
                        e,
                    )));
                }
            }
        }

        if let Some(staged) = this.staged.take() {
            staged.finish();
        }
        Poll::Ready(Ok(()))
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for UcxGetIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.as_mut().poll_complete(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => Poll::Ready(()),
            Poll::Ready(Err(e)) => ucx_op_abort(self.alloc.my_pe, e),
        }
    }
}

impl CommAllocRdma for UcxAlloc {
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
        let local_op = self.direct_op(pe);
        UcxPutFuture {
            alloc: self.clone(),
            offset,
            op: AllocOp::Put(pe, Box::new(src)),
            local_op,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            requests: Vec::new(),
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
            UcxAlloc::put_inner(&self, pe, offset, std::slice::from_ref(&src), true, true)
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
            UcxAlloc::put_inner(&self, pe, offset, std::slice::from_ref(&src), false, false)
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
        let local_op = self.direct_op(pe);
        UcxPutFuture {
            alloc: self.clone(),
            offset,
            op: AllocOp::PutBuf(pe, src.into()),
            local_op,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            requests: Vec::new(),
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
        // Waiting on the request only ensures the input buffer is free to reuse, not that the put has
        // completed on the remote side. Registered sources of at least UNMANAGED_NOWAIT_MIN_BYTES are not
        // even waited on: they must stay valid until the next `wait_all`, which drains the put.
        let _ = unsafe {
            UcxAlloc::put_inner_unmanaged(&self, pe, offset, src.as_slice(), src.is_registered())
        };
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T> {
        let pes = self.all_pes();
        UcxPutFuture {
            alloc: self.clone(),
            offset,
            op: AllocOp::PutAll(pes, Box::new(src)),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            local_op: false,
            requests: Vec::new(),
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
                UcxAlloc::put_inner(&self, pe, offset, std::slice::from_ref(&src), false, false)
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
        UcxPutFuture {
            alloc: self.clone(),
            offset,
            op: AllocOp::PutAllBuf(pes, src.into()),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            local_op: false,
            requests: Vec::new(),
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
            // Waiting on the request only ensures the input buffer is free to reuse, not that the put has
            // completed on the remote side. Registered sources of at least UNMANAGED_NOWAIT_MIN_BYTES are not
            // even waited on: they must stay valid until the next `wait_all`, which drains the put.
            let _ = unsafe {
                UcxAlloc::put_inner_unmanaged(
                    &self,
                    pe,
                    offset,
                    src.as_slice(),
                    src.is_registered(),
                )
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
        let local_op = self.direct_op(pe);
        UcxGetFuture {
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
        let local_op = self.direct_op(pe);
        UcxGetBufferFuture {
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
        let local_op = self.direct_op(pe);
        UcxGetIntoBufferFuture {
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
        unsafe { UcxAlloc::inner_get_unmanaged(&self, pe, offset, dst.as_mut_slice()) };
    }
}

impl CommAllocRdma for OneSidedUcxAlloc {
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
            "put called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );

        UcxPutFuture {
            alloc: self.alloc.clone(),
            offset,
            op: AllocOp::Put(pe, Box::new(src)),
            local_op: false,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            requests: Vec::new(),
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
            "put_blocking called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let _ = unsafe {
            UcxAlloc::put_inner(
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
            "put_unmanaged called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        // for ucx put operation waiting on the request simply ensures the input buffer is free to reuse
        // not that the operation has completed on the remote side
        let _ = unsafe {
            UcxAlloc::put_inner(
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
            "put_buffer called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );

        UcxPutFuture {
            alloc: self.alloc.clone(),
            offset,
            op: AllocOp::PutBuf(pe, src.into()),
            local_op: false,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            requests: Vec::new(),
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
            "put_buffer_unmanaged called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let src = src.into();
        // Waiting on the request only ensures the input buffer is free to reuse, not that the put has
        // completed on the remote side. Registered sources of at least UNMANAGED_NOWAIT_MIN_BYTES are not
        // even waited on: they must stay valid until the next `wait_all`, which drains the put.
        let _ = unsafe {
            UcxAlloc::put_inner_unmanaged(
                &self.alloc,
                pe,
                offset,
                src.as_slice(),
                src.is_registered(),
            )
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
            "get called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        UcxGetFuture {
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
            "blocking_get called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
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
            "get_buffer called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        UcxGetBufferFuture {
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
            "blocking_get_buffer called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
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
            "get_into_buffer called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        UcxGetIntoBufferFuture {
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
            "blocking_get_into_buffer called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let registered = dst.is_registered();
        let _ = unsafe {
            UcxAlloc::inner_get_staged(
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
            "get_into_buffer_unmanaged called on OneSidedUcxAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        unsafe { UcxAlloc::inner_get_unmanaged(&self.alloc, pe, offset, dst.as_mut_slice()) };
    }
}
