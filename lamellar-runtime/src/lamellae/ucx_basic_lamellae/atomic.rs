use crate::{
    LamellarTask, Remote,
    active_messaging::AMCounters,
    lamellae::comm::atomic::{
        AtomicCompareExchangeFuture, AtomicCompareExchangeOpHandle, AtomicFetchOpFuture,
        AtomicFetchOpHandle, AtomicOp, AtomicOpFuture, AtomicOpHandle, CommAllocAtomic,
    },
    warnings::RuntimeWarning,
};

use super::{
    Scheduler,
    fabric::{AllocFlushState, OneSidedUcxBasicAlloc, UcxBasicAlloc, UcxBasicRequest},
};

use pin_project::{pin_project, pinned_drop};
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use tracing::trace;

fn compare_exchange_result<T: PartialEq>(old: T, current: T) -> Result<T, T> {
    if old == current { Ok(old) } else { Err(old) }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicAtomicFuture<T> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(super) remote_pes: Vec<usize>,
    pub(crate) offset: usize,
    pub(super) op: AtomicOp<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) request: Option<UcxBasicRequest>,
    pub(crate) flush_state: AllocFlushState,
}

impl<T: Remote + Send + 'static> UcxBasicAtomicFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.spawned = true;
        trace!(
            "performing atomic op: {:?} offset: {:?} ",
            self.op, self.offset
        );
        for pe in &self.remote_pes {
            // a same-node CPU atomic yields no request: keep the request of an earlier remote PE
            if let Some(req) =
                UcxBasicAlloc::inner_atomic_op(&self.alloc, *pe, self.offset, false, &self.op, true)
            {
                self.request = Some(req);
            }
        }
    }
    pub(crate) fn block(mut self) {
        self.exec_op();
        if let Some(request) = self.request.take() {
            request.wait().expect("Failed to wait for UcxBasicRequest");
        } else if !self.alloc.direct_atomic_ops(&self.remote_pes) {
            self.alloc.wait_rma();
        }
        self.spawned = true;
    }
    pub(crate) fn spawn(self) -> LamellarTask<()> {
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for UcxBasicAtomicFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T> From<UcxBasicAtomicFuture<T>> for AtomicOpHandle<T> {
    fn from(f: UcxBasicAtomicFuture<T>) -> AtomicOpHandle<T> {
        AtomicOpHandle {
            future: AtomicOpFuture::UcxBasic(f),
        }
    }
}

impl<T: Remote + Send + 'static> Future for UcxBasicAtomicFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
            self.spawned = true;
        }
        let this = self.project();
        if let Some(request) = this.request.as_mut() {
            match request.poll_wait() {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx atomic op failed: {:?}", e),
            }
        } else if !this.alloc.direct_atomic_ops(this.remote_pes.as_slice()) {
            match this.alloc.poll_wait_rma(this.flush_state) {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx atomic op failed: {:?}", e),
            }
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicAtomicFetchFuture<T> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(super) remote_pe: usize,
    pub(crate) offset: usize,
    pub(super) op: AtomicOp<T>,
    pub(crate) result: Box<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) request: Option<UcxBasicRequest>,
    pub(crate) flush_state: AllocFlushState,
}

impl<T: Remote + Send + 'static> UcxBasicAtomicFetchFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!(
            "performing atomic op: {:?} offset: {:?} ",
            self.op, self.offset
        );
        self.request = UcxBasicAlloc::inner_atomic_fetch_op(
            &self.alloc,
            self.remote_pe,
            self.offset,
            false,
            &self.op,
            std::slice::from_mut(self.result.as_mut()),
        );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> T {
        self.exec_op();
        if let Some(request) = self.request.take() {
            request.wait().expect("Failed to wait for UcxBasicRequest");
        } else if !self.alloc.direct_atomic_ops(&[self.remote_pe]) {
            self.alloc.wait_rma();
        }
        *self.result
    }

    pub(crate) fn spawn(self) -> LamellarTask<T> {
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for UcxBasicAtomicFetchFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if !*this.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        } else if let Some(request) = this.request.take() {
            // UCX-DROP1: UCX writes the old value into `result` when the op completes, so a future dropped in flight
            // (after a Pending poll: a `select!`, a timeout, an aborted task) waits for it before `result` is freed
            // (the operand and compare values were copied when the op was posted). The wait is local: a fetch or
            // compare-and-swap completes without the target PE posting anything, so it cannot deadlock. A request
            // that `poll` already saw complete is resolved and returns at once; `block` took its request.
            let _ = request.wait();
        }
    }
}

impl<T> From<UcxBasicAtomicFetchFuture<T>> for AtomicFetchOpHandle<T> {
    fn from(f: UcxBasicAtomicFetchFuture<T>) -> AtomicFetchOpHandle<T> {
        AtomicFetchOpHandle {
            future: AtomicFetchOpFuture::UcxBasic(f),
        }
    }
}

impl<T: Remote + Send + 'static> Future for UcxBasicAtomicFetchFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        if let Some(request) = this.request.as_mut() {
            match request.poll_wait() {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx atomic fetch op failed: {:?}", e),
            }
        } else if !this
            .alloc
            .direct_atomic_ops(std::slice::from_ref(&*this.remote_pe))
        {
            match this.alloc.poll_wait_rma(this.flush_state) {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx atomic fetch op failed: {:?}", e),
            }
        }
        Poll::Ready(**this.result)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicAtomicCompareExchangeFuture<T> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(super) remote_pe: usize,
    pub(crate) offset: usize,
    pub(super) current: Pin<Box<T>>,
    pub(super) new: T,
    pub(crate) result: Box<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) request: Option<UcxBasicRequest>,
    pub(crate) flush_state: AllocFlushState,
}

impl<T: Remote + Send + PartialEq + 'static> UcxBasicAtomicCompareExchangeFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        // Pre-initialize result with `new` (UCX CSWAP uses reply_buf as both Z input and result output)
        *self.result = self.new;
        self.request = UcxBasicAlloc::inner_atomic_compare_exchange_op(
            &self.alloc,
            self.remote_pe,
            self.offset,
            false,
            self.current.as_ref().get_ref(),
            std::slice::from_mut(self.result.as_mut()),
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Result<T, T> {
        self.exec_op();
        if let Some(request) = self.request.take() {
            request.wait().expect("Failed to wait for UcxBasicRequest");
        } else if !self.alloc.direct_atomic_ops(&[self.remote_pe]) {
            self.alloc.wait_rma();
        }
        compare_exchange_result(*self.result, *self.current)
    }

    pub(crate) fn spawn(self) -> LamellarTask<Result<T, T>> {
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for UcxBasicAtomicCompareExchangeFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if !*this.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        } else if let Some(request) = this.request.take() {
            // UCX-DROP1: UCX writes the old value into `result` when the op completes, so a future dropped in flight
            // (after a Pending poll: a `select!`, a timeout, an aborted task) waits for it before `result` is freed
            // (the operand and compare values were copied when the op was posted). The wait is local: a fetch or
            // compare-and-swap completes without the target PE posting anything, so it cannot deadlock. A request
            // that `poll` already saw complete is resolved and returns at once; `block` took its request.
            let _ = request.wait();
        }
    }
}

impl<T> From<UcxBasicAtomicCompareExchangeFuture<T>> for AtomicCompareExchangeOpHandle<T> {
    fn from(f: UcxBasicAtomicCompareExchangeFuture<T>) -> AtomicCompareExchangeOpHandle<T> {
        AtomicCompareExchangeOpHandle {
            future: AtomicCompareExchangeFuture::UcxBasic(f),
        }
    }
}

impl<T: Remote + Send + PartialEq + 'static> Future for UcxBasicAtomicCompareExchangeFuture<T> {
    type Output = Result<T, T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        if let Some(request) = this.request.as_mut() {
            match request.poll_wait() {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx atomic compare exchange failed: {:?}", e),
            }
        } else if !this
            .alloc
            .direct_atomic_ops(std::slice::from_ref(&*this.remote_pe))
        {
            match this.alloc.poll_wait_rma(this.flush_state) {
                Poll::Pending => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => panic!("ucx atomic compare exchange failed: {:?}", e),
            }
        }
        Poll::Ready(compare_exchange_result(**this.result, **this.current))
    }
}

impl CommAllocAtomic for UcxBasicAlloc {
    fn atomic_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        UcxBasicAtomicFuture {
            alloc: self.clone(),
            remote_pes: vec![pe],
            offset,
            op,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }
    fn atomic_op_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) {
        UcxBasicAlloc::inner_atomic_op(self, pe, offset, true, &op, true);
    }
    fn atomic_op_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, pe: usize, offset: usize) {
        UcxBasicAlloc::inner_atomic_op(self, pe, offset, false, &op, false);
    }
    fn atomic_op_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        let pes = self.all_pes();
        UcxBasicAtomicFuture {
            alloc: self.clone(),
            remote_pes: pes,
            offset,
            op,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }
    fn atomic_op_all_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, offset: usize) {
        for pe in self.all_pes() {
            UcxBasicAlloc::inner_atomic_op(self, pe, offset, false, &op, false);
        }
    }

    fn atomic_fetch_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> AtomicFetchOpHandle<T> {
        UcxBasicAtomicFetchFuture {
            alloc: self.clone(),
            remote_pe: pe,
            offset,
            op: op,
            result: Box::new(unsafe { std::mem::zeroed() }),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }

    fn atomic_fetch_op_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> T {
        let mut result: T = unsafe { std::mem::zeroed() };
        UcxBasicAlloc::inner_atomic_fetch_op(
            self,
            pe,
            offset,
            true,
            &op,
            std::slice::from_mut(&mut result),
        );
        result
    }

    fn atomic_compare_exchange<T: Remote + PartialEq>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        current: T,
        new: T,
        pe: usize,
        offset: usize,
    ) -> AtomicCompareExchangeOpHandle<T> {
        UcxBasicAtomicCompareExchangeFuture {
            alloc: self.clone(),
            remote_pe: pe,
            offset,
            current: Box::pin(current),
            new,
            result: Box::new(new),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }

    fn atomic_compare_exchange_blocking<T: Remote + PartialEq>(
        &self,
        _scheduler: &Arc<Scheduler>,
        current: T,
        new: T,
        pe: usize,
        offset: usize,
    ) -> Result<T, T> {
        let mut result = new;
        UcxBasicAlloc::inner_atomic_compare_exchange_op(
            self,
            pe,
            offset,
            true,
            &raw const current,
            std::slice::from_mut(&mut result),
        );
        compare_exchange_result(result, current)
    }
}

impl CommAllocAtomic for OneSidedUcxBasicAlloc {
    fn atomic_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "atomic op called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        UcxBasicAtomicFuture {
            alloc: self.alloc.clone(),
            remote_pes: vec![pe],
            offset,
            op,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }
    fn atomic_op_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) {
        assert_eq!(
            pe, self.remote_pe,
            "atomic op called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        UcxBasicAlloc::inner_atomic_op(&self.alloc, pe, offset, true, &op, true);
    }
    fn atomic_op_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, pe: usize, offset: usize) {
        assert_eq!(
            pe, self.remote_pe,
            "atomic op called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        UcxBasicAlloc::inner_atomic_op(&self.alloc, pe, offset, false, &op, false);
    }
    fn atomic_op_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        self.atomic_op(scheduler, counters, op, self.remote_pe, offset)
    }
    fn atomic_op_all_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, offset: usize) {
        self.atomic_op_unmanaged(op, self.remote_pe, offset);
    }

    fn atomic_fetch_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> AtomicFetchOpHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "atomic fetch op called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        UcxBasicAtomicFetchFuture {
            alloc: self.alloc.clone(),
            remote_pe: pe,
            offset,
            op: op,
            result: Box::new(unsafe { std::mem::zeroed() }),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }

    fn atomic_fetch_op_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> T {
        assert_eq!(
            pe, self.remote_pe,
            "atomic fetch op called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut result: T = unsafe { std::mem::zeroed() };
        UcxBasicAlloc::inner_atomic_fetch_op(
            &self.alloc,
            pe,
            offset,
            true,
            &op,
            std::slice::from_mut(&mut result),
        );
        result
    }

    fn atomic_compare_exchange<T: Remote + PartialEq>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        current: T,
        new: T,
        pe: usize,
        offset: usize,
    ) -> AtomicCompareExchangeOpHandle<T> {
        assert_eq!(
            pe, self.remote_pe,
            "atomic compare exchange called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        UcxBasicAtomicCompareExchangeFuture {
            alloc: self.alloc.clone(),
            remote_pe: pe,
            offset,
            current: Box::pin(current),
            new,
            result: Box::new(new),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            request: None,
            flush_state: AllocFlushState::default(),
        }
        .into()
    }

    fn atomic_compare_exchange_blocking<T: Remote + PartialEq>(
        &self,
        _scheduler: &Arc<Scheduler>,
        current: T,
        new: T,
        pe: usize,
        offset: usize,
    ) -> Result<T, T> {
        assert_eq!(
            pe, self.remote_pe,
            "blocking atomic compare exchange called on OneSidedUcxBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut result = new;
        UcxBasicAlloc::inner_atomic_compare_exchange_op(
            &self.alloc,
            pe,
            offset,
            true,
            &raw const current,
            std::slice::from_mut(&mut result),
        );
        compare_exchange_result(result, current)
    }
}
