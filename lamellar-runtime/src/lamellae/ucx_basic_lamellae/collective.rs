use crate::{
    AsLamellarBuffer,
    LamellarBuffer,
    LamellarTask,
    Remote,
    active_messaging::AMCounters,
    lamellae::{
        collective::{
            BroadcastInput, CollectiveAllGatherIntoBufferOpFuture,
            CollectiveAllGatherIntoBufferOpHandle, CollectiveAllGatherOpFuture,
            CollectiveAllGatherOpHandle, CollectiveAllReduceInPlaceOpFuture,
            CollectiveAllReduceInPlaceOpHandle, CollectiveAllReduceIntoBufferOpFuture,
            CollectiveAllReduceIntoBufferOpHandle, CollectiveAllReduceOpFuture,
            CollectiveAllReduceOpHandle, CollectiveAllToAllIntoBufferOpFuture,
            CollectiveAllToAllIntoBufferOpHandle, CollectiveAllToAllOpFuture,
            CollectiveAllToAllOpHandle, CollectiveBroadcastIntoBufferOpFuture,
            CollectiveBroadcastIntoBufferOpHandle, CollectiveBroadcastOpFuture,
            CollectiveBroadcastOpHandle, CollectiveGatherIntoBufferOpFuture,
            CollectiveGatherIntoBufferOpHandle, CollectiveGatherOpFuture, CollectiveGatherOpHandle,
            CollectiveReduceIntoBufferOpFuture, CollectiveReduceIntoBufferOpHandle,
            CollectiveReduceOpFuture, CollectiveReduceOpHandle,
            CollectiveReduceScatterIntoBufferOpFuture, CollectiveReduceScatterIntoBufferOpHandle,
            CollectiveReduceScatterOpFuture, CollectiveReduceScatterOpHandle,
            CollectiveScatterIntoBufferOpFuture, CollectiveScatterIntoBufferOpHandle,
            CollectiveScatterOpFuture, CollectiveScatterOpHandle, CommAllocCollectiveAllGather,
            CommAllocCollectiveAllReduce, CommAllocCollectiveAllToAll,
            CommAllocCollectiveBroadcast, CommAllocCollectiveGather, CommAllocCollectiveReduce,
            CommAllocCollectiveReduceScatter, CommAllocCollectiveScatter, ReduceOp, RootOrBuffer,
            RootOrLamellarBuffer, RootSrcOrBuffer, RootSrcOrLamellarBuffer,
            RootSrcOrLamellarBufferInner, ScatterInput, ScatterInputInner,
        },
        ucx_basic_lamellae::ucc::UccRequest,
    },
    // memregion::MemregionRdmaInputInner,
    scheduler::Scheduler,
    warnings::RuntimeWarning,
};

use super::fabric::UcxBasicAlloc;
use pin_project::{pin_project, pinned_drop};
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveAllReduceFuture<T: Remote> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote> UcxBasicCollectiveAllReduceFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        let req = self
            .alloc
            .allreduce_inner(&self.op, src, &mut self.result, false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
        let mut res = Vec::new();
        std::mem::swap(&mut self.result, &mut res);
        res
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for UcxBasicCollectiveAllReduceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveAllReduceFuture").print();
        }
    }
}

impl<T: Remote> Future for UcxBasicCollectiveAllReduceFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective allreduce failed: {:?}", e),
        }
        let mut res = Vec::new();
        std::mem::swap(this.result, &mut res);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveAllReduceIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxBasicCollectiveAllReduceIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        let req = self
            .alloc
            .allreduce_inner(&self.op, src, self.result.as_mut_slice(), false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for UcxBasicCollectiveAllReduceIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveAllReduceIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for UcxBasicCollectiveAllReduceIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective allreduce into buffer failed: {:?}", e),
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveAllReduceInPlaceFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxBasicCollectiveAllReduceInPlaceFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let req = self
            .alloc
            .allreduce_inplace_inner(&self.op, self.result.as_mut_slice(), false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for UcxBasicCollectiveAllReduceInPlaceFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveAllReduceInPlaceFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for UcxBasicCollectiveAllReduceInPlaceFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective allreduce in place failed: {:?}", e),
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveReduceFuture<T: Remote> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(super) op: ReduceOp,
    pub(crate) target: RootOrBuffer<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote> UcxBasicCollectiveReduceFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        let req = self
            .alloc
            .reduce_inner(&self.op, src, self.target.as_mut_slice(), false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
        match &mut self.target {
            RootOrBuffer::Root(res) => {
                let mut out = Vec::new();
                std::mem::swap(&mut out, res);
                Some(out)
            }
            RootOrBuffer::NotRoot(_) => None,
        }
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Option<Vec<T>>> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for UcxBasicCollectiveReduceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveReduceFuture").print();
        }
    }
}

impl<T: Remote> Future for UcxBasicCollectiveReduceFuture<T> {
    type Output = Option<Vec<T>>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective reduce failed: {:?}", e),
        }
        match this.target {
            RootOrBuffer::Root(res) => {
                let mut out = Vec::new();
                std::mem::swap(&mut out, res);
                Poll::Ready(Some(out))
            }
            RootOrBuffer::NotRoot(_) => Poll::Ready(None),
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveReduceIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(super) op: ReduceOp,
    pub(crate) target: RootOrLamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxBasicCollectiveReduceIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        let req = self
            .alloc
            .reduce_inner(&self.op, src, self.target.as_mut_slice(), false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for UcxBasicCollectiveReduceIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveReduceIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for UcxBasicCollectiveReduceIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective reduce into buffer failed: {:?}", e),
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveReduceInPlaceFuture<T> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    phantom: std::marker::PhantomData<T>,
}

impl<T: Remote> UcxBasicCollectiveReduceInPlaceFuture<T> {
    #[expect(dead_code)] // WIP: reduce-in-place not yet wired up in ucx
    pub(crate) fn block(mut self) {
        self.spawned = true;
    }

    #[expect(dead_code)] // WIP: reduce-in-place not yet wired up in ucx
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.spawned = true;
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for UcxBasicCollectiveReduceInPlaceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveReduceInPlaceFuture").print();
        }
    }
}

impl<T: Remote> Future for UcxBasicCollectiveReduceInPlaceFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.spawned = true;
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveAllGatherFuture<T: Remote> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote> UcxBasicCollectiveAllGatherFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        let req = self
            .alloc
            .allgather_inner(src, &mut self.result, false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
        let mut out = Vec::new();
        std::mem::swap(&mut out, &mut self.result);
        out
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for UcxBasicCollectiveAllGatherFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveAllGatherFuture").print();
        }
    }
}

impl<T: Remote> Future for UcxBasicCollectiveAllGatherFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective allgather failed: {:?}", e),
        }
        let mut out = Vec::new();
        std::mem::swap(&mut out, this.result);
        Poll::Ready(out)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveAllGatherIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxBasicCollectiveAllGatherIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        let req = self
            .alloc
            .allgather_inner(src, self.result.as_mut_slice(), false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for UcxBasicCollectiveAllGatherIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveAllGatherIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for UcxBasicCollectiveAllGatherIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective allgather into buffer failed: {:?}", e),
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveGatherFuture<T: Remote> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) target: RootOrBuffer<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote> UcxBasicCollectiveGatherFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        let req = self
            .alloc
            .gather_inner(src, self.target.as_mut_slice(), false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
        match &mut self.target {
            RootOrBuffer::Root(res) => {
                let mut out = Vec::new();
                std::mem::swap(&mut out, res);
                Some(out)
            }
            RootOrBuffer::NotRoot(_) => None,
        }
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Option<Vec<T>>> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for UcxBasicCollectiveGatherFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveGatherFuture").print();
        }
    }
}

impl<T: Remote> Future for UcxBasicCollectiveGatherFuture<T> {
    type Output = Option<Vec<T>>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective gather failed: {:?}", e),
        }
        match this.target {
            RootOrBuffer::Root(res) => {
                let mut out = Vec::new();
                std::mem::swap(&mut out, res);
                Poll::Ready(Some(out))
            }
            RootOrBuffer::NotRoot(_) => Poll::Ready(None),
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveGatherIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) target: RootOrLamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxBasicCollectiveGatherIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        let req = self
            .alloc
            .gather_inner(src, self.target.as_mut_slice(), false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for UcxBasicCollectiveGatherIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveGatherIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for UcxBasicCollectiveGatherIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective gather into buffer failed: {:?}", e),
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveAllToAllFuture<T: Remote> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote> UcxBasicCollectiveAllToAllFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        let req = self
            .alloc
            .alltoall_inner(src, &mut self.result, false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
        let mut out = Vec::new();
        std::mem::swap(&mut out, &mut self.result);
        out
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for UcxBasicCollectiveAllToAllFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveAlToAllFuture").print();
        }
    }
}

impl<T: Remote> Future for UcxBasicCollectiveAllToAllFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective alltoall failed: {:?}", e),
        }
        let mut out = Vec::new();
        std::mem::swap(&mut out, this.result);
        Poll::Ready(out)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveAllToAllIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxBasicCollectiveAllToAllIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        let req = self
            .alloc
            .alltoall_inner(src, self.result.as_mut_slice(), false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for UcxBasicCollectiveAllToAllIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveAllToAllIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for UcxBasicCollectiveAllToAllIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective alltoall into buffer failed: {:?}", e),
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveBroadcastFuture<T: Remote> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) target: RootSrcOrBuffer<T>,
    pub(crate) len: usize,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote> UcxBasicCollectiveBroadcastFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        // Only the root's source window is borrowed (see `as_mut_slice`), not the whole allocation, which peers may be
        // writing by RDMA meanwhile.
        let alloc_elems = std::ptr::slice_from_raw_parts_mut(
            self.alloc.start() as *mut T,
            self.alloc.num_bytes() / std::mem::size_of::<T>(),
        );
        // SAFETY: `alloc_elems` is this PE's live allocation; the root's window is this broadcast's source, which
        // nothing else references or writes while it runs.
        let target = unsafe { self.target.as_mut_slice(alloc_elems, self.len) };
        let req = self.alloc.broadcast_inner(target, false).unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
        match &mut self.target {
            RootSrcOrBuffer::Root(_) => None,
            RootSrcOrBuffer::NotRoot(items, _) => {
                let mut out = Vec::new();
                std::mem::swap(items, &mut out);
                Some(out)
            }
        }
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Option<Vec<T>>> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for UcxBasicCollectiveBroadcastFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveBroadcastFuture").print();
        }
    }
}

impl<T: Remote> Future for UcxBasicCollectiveBroadcastFuture<T> {
    type Output = Option<Vec<T>>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective broadcast failed: {:?}", e),
        }
        match this.target {
            RootSrcOrBuffer::Root(_) => Poll::Ready(None),
            RootSrcOrBuffer::NotRoot(items, _) => {
                let mut out = Vec::new();
                std::mem::swap(items, &mut out);
                Poll::Ready(Some(out))
            }
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveBroadcastIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) target: RootSrcOrLamellarBufferInner<T, B>,
    pub(crate) len: usize,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxBasicCollectiveBroadcastIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        // Only the root's source window is borrowed (see `as_mut_slice`), not the whole allocation, which peers may be
        // writing by RDMA meanwhile.
        let alloc_elems = std::ptr::slice_from_raw_parts_mut(
            self.alloc.start() as *mut T,
            self.alloc.num_bytes() / std::mem::size_of::<T>(),
        );
        // SAFETY: `alloc_elems` is this PE's live allocation; the root's window is this broadcast's source, which
        // nothing else references or writes while it runs.
        let target = unsafe { self.target.as_mut_slice(alloc_elems, self.len) };
        let req = self.alloc.broadcast_inner(target, false).unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for UcxBasicCollectiveBroadcastIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveBroadcastIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for UcxBasicCollectiveBroadcastIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective broadcast into buffer failed: {:?}", e),
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveScatterFuture<T: Remote> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    src_or_root_pe: ScatterInputInner,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote> UcxBasicCollectiveScatterFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let alloc_slice = unsafe { self.alloc.as_slice() };
        let req = self
            .alloc
            .scatter_inner(
                &mut self.result,
                self.src_or_root_pe.as_slice(alloc_slice, self.len),
                false,
            )
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
        let mut out = Vec::new();
        std::mem::swap(&mut out, &mut self.result);
        out
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for UcxBasicCollectiveScatterFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveScatterFuture").print();
        }
    }
}

impl<T: Remote> Future for UcxBasicCollectiveScatterFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective scatter failed: {:?}", e),
        }
        let mut out = Vec::new();
        std::mem::swap(&mut out, this.result);
        Poll::Ready(out)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveScatterIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(crate) len: usize,
    src_or_root_pe: ScatterInputInner,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxBasicCollectiveScatterIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let alloc_slice = unsafe { self.alloc.as_slice() };
        let req = self
            .alloc
            .scatter_inner(
                self.result.as_mut_slice(),
                self.src_or_root_pe.as_slice(alloc_slice, self.len),
                false,
            )
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for UcxBasicCollectiveScatterIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveScatterIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for UcxBasicCollectiveScatterIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective scatter into buffer failed: {:?}", e),
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveReduceScatterFuture<T: Remote> {
    pub(crate) alloc: UcxBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote> UcxBasicCollectiveReduceScatterFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let alloc_slice = unsafe { self.alloc.as_slice() };
        let src = &alloc_slice[self.index..self.index + self.len];
        let req = self
            .alloc
            .reduce_scatter_inner(&self.op, src, &mut self.result, false)
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
        let mut out = Vec::new();
        std::mem::swap(&mut out, &mut self.result);
        out
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for UcxBasicCollectiveReduceScatterFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveReduceScatterFuture").print();
        }
    }
}

impl<T: Remote> Future for UcxBasicCollectiveReduceScatterFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => panic!("ucx collective reduce_scatter failed: {:?}", e),
        }
        let mut out = Vec::new();
        std::mem::swap(&mut out, this.result);
        Poll::Ready(out)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct UcxBasicCollectiveReduceScatterIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>>
{
    pub(crate) alloc: UcxBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    req: Option<UccRequest>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> UcxBasicCollectiveReduceScatterIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let alloc_slice = unsafe { self.alloc.as_slice() };
        let src = &alloc_slice[self.index..self.index + self.len];
        let req = self
            .alloc
            .reduce_scatter_inner(
                &self.op,
                src,
                crate::lamellae::collective::reduce_scatter_dst(
                    self.result.as_mut_slice(),
                    self.len,
                    self.alloc.num_pes,
                ),
                false,
            )
            .unwrap();
        self.req = req;
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        self.alloc
            .wait_ucc_request(self.req.as_ref().unwrap())
            .unwrap();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for UcxBasicCollectiveReduceScatterIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a UcxBasicCollectiveReduceScatterIntoBufferFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for UcxBasicCollectiveReduceScatterIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let this = self.project();
        match this.alloc.poll_wait_ucc_request(this.req.as_ref().unwrap()) {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => {
                panic!("ucx collective reduce_scatter into buffer failed: {:?}", e)
            }
        }
        Poll::Ready(())
    }
}

impl CommAllocCollectiveAllReduce for UcxBasicAlloc {
    fn reduce_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        op: ReduceOp,
    ) -> CollectiveAllReduceOpHandle<T> {
        CollectiveAllReduceOpHandle {
            future: CollectiveAllReduceOpFuture::UcxBasic(UcxBasicCollectiveAllReduceFuture {
                alloc: self.clone(),
                op,
                index,
                len,
                result: (0..len).map(|_| unsafe { std::mem::zeroed() }).collect(),
                scheduler: scheduler.clone(),
                counters,
                spawned: false,
                req: None,
            }),
        }
    }

    fn reduce_all_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        op: ReduceOp,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        CollectiveAllReduceIntoBufferOpHandle {
            future: CollectiveAllReduceIntoBufferOpFuture::UcxBasic(
                UcxBasicCollectiveAllReduceIntoBufferFuture {
                    alloc: self.clone(),
                    op,
                    index,
                    len,
                    result: dst,
                    scheduler: scheduler.clone(),
                    counters,
                    req: None,
                    spawned: false,
                },
            ),
        }
    }

    fn reduce_all_in_place<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        source_and_dst: LamellarBuffer<T, B>,
        op: ReduceOp,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        CollectiveAllReduceInPlaceOpHandle {
            future: CollectiveAllReduceInPlaceOpFuture::UcxBasic(
                UcxBasicCollectiveAllReduceInPlaceFuture {
                    alloc: self.clone(),
                    op,
                    result: source_and_dst,
                    scheduler: scheduler.clone(),
                    counters,
                    req: None,
                    spawned: false,
                },
            ),
        }
    }
}

impl CommAllocCollectiveReduce for UcxBasicAlloc {
    fn reduce<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T> {
        let target = if root_pe != self.team_pe() {
            RootOrBuffer::NotRoot(root_pe)
        } else {
            RootOrBuffer::Root((0..len).map(|_| unsafe { std::mem::zeroed() }).collect())
        };
        CollectiveReduceOpHandle {
            future: CollectiveReduceOpFuture::UcxBasic(UcxBasicCollectiveReduceFuture {
                alloc: self.clone(),
                index,
                len,
                op,
                target,
                scheduler: scheduler.clone(),
                counters,
                req: None,
                spawned: false,
            }),
        }
    }

    fn reduce_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        CollectiveReduceIntoBufferOpHandle {
            future: CollectiveReduceIntoBufferOpFuture::UcxBasic(
                UcxBasicCollectiveReduceIntoBufferFuture {
                    alloc: self.clone(),
                    index,
                    len,
                    op,
                    target: root_or_buffer,
                    scheduler: scheduler.clone(),
                    counters,
                    req: None,
                    spawned: false,
                },
            ),
        }
    }
}

impl CommAllocCollectiveAllGather for UcxBasicAlloc {
    fn gather_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllGatherOpHandle<T> {
        CollectiveAllGatherOpHandle {
            future: CollectiveAllGatherOpFuture::UcxBasic(UcxBasicCollectiveAllGatherFuture {
                alloc: self.clone(),
                index,
                len,
                result: (0..len * self.num_pes)
                    .map(|_| unsafe { std::mem::zeroed() })
                    .collect(),
                scheduler: scheduler.clone(),
                counters,
                req: None,
                spawned: false,
            }),
        }
    }

    fn gather_all_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B> {
        CollectiveAllGatherIntoBufferOpHandle {
            future: CollectiveAllGatherIntoBufferOpFuture::UcxBasic(
                UcxBasicCollectiveAllGatherIntoBufferFuture {
                    alloc: self.clone(),
                    index,
                    len,
                    result: dst,
                    scheduler: scheduler.clone(),
                    counters,
                    req: None,
                    spawned: false,
                },
            ),
        }
    }
}

impl CommAllocCollectiveGather for UcxBasicAlloc {
    fn gather<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveGatherOpHandle<T> {
        let target = if root_pe != self.team_pe() {
            RootOrBuffer::NotRoot(root_pe)
        } else {
            RootOrBuffer::Root(
                (0..len * self.num_pes)
                    .map(|_| unsafe { std::mem::zeroed() })
                    .collect(),
            )
        };

        CollectiveGatherOpHandle {
            future: CollectiveGatherOpFuture::UcxBasic(UcxBasicCollectiveGatherFuture {
                alloc: self.clone(),
                index,
                len,
                target,
                scheduler: scheduler.clone(),
                counters,
                req: None,
                spawned: false,
            }),
        }
    }

    fn gather_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B> {
        CollectiveGatherIntoBufferOpHandle {
            future: CollectiveGatherIntoBufferOpFuture::UcxBasic(
                UcxBasicCollectiveGatherIntoBufferFuture {
                    alloc: self.clone(),
                    index,
                    len,
                    target: root_or_buffer,
                    scheduler: scheduler.clone(),
                    counters,
                    req: None,
                    spawned: false,
                },
            ),
        }
    }
}

impl CommAllocCollectiveAllToAll for UcxBasicAlloc {
    fn alltoall<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllToAllOpHandle<T> {
        CollectiveAllToAllOpHandle {
            future: CollectiveAllToAllOpFuture::UcxBasic(UcxBasicCollectiveAllToAllFuture {
                alloc: self.clone(),
                index,
                result: (0..len * self.num_pes)
                    .map(|_| unsafe { std::mem::zeroed() })
                    .collect(),
                len,
                scheduler: scheduler.clone(),
                counters,
                req: None,
                spawned: false,
            }),
        }
    }

    fn alltoall_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B> {
        CollectiveAllToAllIntoBufferOpHandle {
            future: CollectiveAllToAllIntoBufferOpFuture::UcxBasic(
                UcxBasicCollectiveAllToAllIntoBufferFuture {
                    alloc: self.clone(),
                    index,
                    len,
                    result: dst,
                    scheduler: scheduler.clone(),
                    counters,
                    req: None,
                    spawned: false,
                },
            ),
        }
    }
}

impl CommAllocCollectiveBroadcast for UcxBasicAlloc {
    fn broadcast<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_pe: BroadcastInput,
        len: usize,
    ) -> CollectiveBroadcastOpHandle<T> {
        let target = match src_or_pe {
            BroadcastInput::Root(index) => RootSrcOrBuffer::Root(index),
            BroadcastInput::NotRoot(root_pe) => RootSrcOrBuffer::NotRoot(
                (0..len).map(|_| unsafe { std::mem::zeroed() }).collect(),
                root_pe,
            ),
        };

        CollectiveBroadcastOpHandle {
            future: CollectiveBroadcastOpFuture::UcxBasic(UcxBasicCollectiveBroadcastFuture {
                alloc: self.clone(),
                target,
                len,
                scheduler: scheduler.clone(),
                counters,
                req: None,
                spawned: false,
            }),
        }
    }

    fn broadcast_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        root_or_buffer: RootSrcOrLamellarBuffer<T, B>,
        len: usize,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B> {
        CollectiveBroadcastIntoBufferOpHandle {
            future: CollectiveBroadcastIntoBufferOpFuture::UcxBasic(
                UcxBasicCollectiveBroadcastIntoBufferFuture {
                    alloc: self.clone(),
                    target: root_or_buffer.into(),
                    len,
                    scheduler: scheduler.clone(),
                    counters,
                    req: None,
                    spawned: false,
                },
            ),
        }
    }
}

impl CommAllocCollectiveScatter for UcxBasicAlloc {
    fn scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterOpHandle<T> {
        CollectiveScatterOpHandle {
            future: CollectiveScatterOpFuture::UcxBasic(UcxBasicCollectiveScatterFuture {
                alloc: self.clone(),
                len,
                result: (0..len).map(|_| unsafe { std::mem::zeroed() }).collect(),
                src_or_root_pe: src_or_root_pe.into(),
                scheduler: scheduler.clone(),
                counters,
                req: None,
                spawned: false,
            }),
        }
    }

    fn scatter_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        result: LamellarBuffer<T, B>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B> {
        CollectiveScatterIntoBufferOpHandle {
            future: CollectiveScatterIntoBufferOpFuture::UcxBasic(
                UcxBasicCollectiveScatterIntoBufferFuture {
                    alloc: self.clone(),
                    len,
                    src_or_root_pe: src_or_root_pe.into(),
                    result,
                    scheduler: scheduler.clone(),
                    counters,
                    req: None,
                    spawned: false,
                },
            ),
        }
    }
}

impl CommAllocCollectiveReduceScatter for UcxBasicAlloc {
    fn reduce_scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        CollectiveReduceScatterOpHandle {
            future: CollectiveReduceScatterOpFuture::UcxBasic(
                UcxBasicCollectiveReduceScatterFuture {
                    alloc: self.clone(),
                    op,
                    index,
                    len,
                    result: (0..len / self.num_pes)
                        .map(|_| unsafe { std::mem::zeroed() })
                        .collect(),
                    scheduler: scheduler.clone(),
                    counters,
                    req: None,
                    spawned: false,
                },
            ),
        }
    }

    fn reduce_scatter_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        CollectiveReduceScatterIntoBufferOpHandle {
            future: CollectiveReduceScatterIntoBufferOpFuture::UcxBasic(
                UcxBasicCollectiveReduceScatterIntoBufferFuture {
                    alloc: self.clone(),
                    op,
                    index,
                    len,
                    result: dst,
                    scheduler: scheduler.clone(),
                    counters,
                    spawned: false,
                    req: None,
                },
            ),
        }
    }
}
