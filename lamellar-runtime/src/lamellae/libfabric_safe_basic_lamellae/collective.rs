use crate::{
    AsLamellarBuffer, LamellarBuffer, LamellarTask, Remote,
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
            CommAllocCollectiveReduceScatter, CommAllocCollectiveScatter, RootOrBuffer,
            RootOrLamellarBuffer, RootSrcOrBuffer, RootSrcOrLamellarBuffer,
            RootSrcOrLamellarBufferInner, ScatterInput, ScatterInputInner,
        },
        comm::collective::ReduceOp,
    },
    warnings::RuntimeWarning,
};

use super::{Scheduler, fabric::LibfabricSafeBasicAlloc};

use pin_project::{pin_project, pinned_drop};
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveAllReduceFuture<T: Remote> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> LibfabricSafeBasicCollectiveAllReduceFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        LibfabricSafeBasicAlloc::allreduce_inner(
            &self.alloc,
            &self.op,
            src,
            &mut self.result,
            false,
        )
        .unwrap();

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Vec<T> {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
            let mut res = Vec::new();
            std::mem::swap(&mut self.result, &mut res);
            res
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricSafeBasicCollectiveAllReduceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveAllReduceFuture").print();
        }
    }
}

impl<T: Remote> From<LibfabricSafeBasicCollectiveAllReduceFuture<T>>
    for CollectiveAllReduceOpHandle<T>
{
    fn from(f: LibfabricSafeBasicCollectiveAllReduceFuture<T>) -> CollectiveAllReduceOpHandle<T> {
        CollectiveAllReduceOpHandle {
            future: CollectiveAllReduceOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicCollectiveAllReduceFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        let mut res = Vec::new();
        std::mem::swap(&mut self.result, &mut res);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveAllReduceIntoBufferFuture<
    T: Remote,
    B: AsLamellarBuffer<T>,
> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    LibfabricSafeBasicCollectiveAllReduceIntoBufferFuture<T, B>
{
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        LibfabricSafeBasicAlloc::allreduce_inner(
            &self.alloc,
            &self.op,
            src,
            self.result.as_mut_slice(),
            false,
        )
        .unwrap();

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricSafeBasicCollectiveAllReduceIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle(
                "a LibfabricSafeBasicCollectiveAllReduceIntoBufferFuture",
            )
            .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    From<LibfabricSafeBasicCollectiveAllReduceIntoBufferFuture<T, B>>
    for CollectiveAllReduceIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricSafeBasicCollectiveAllReduceIntoBufferFuture<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        CollectiveAllReduceIntoBufferOpHandle {
            future: CollectiveAllReduceIntoBufferOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricSafeBasicCollectiveAllReduceIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveAllReduceInPlaceFuture<
    T: Remote,
    B: AsLamellarBuffer<T>,
> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    phantom: std::marker::PhantomData<T>,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricSafeBasicCollectiveAllReduceInPlaceFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        // println!(
        //     "performing collective reduce op: {:?} in place ",
        //     self.op,
        // );

        LibfabricSafeBasicAlloc::allreduce_inplace_inner::<T>(
            &self.alloc,
            &self.op,
            self.result.as_mut_slice(),
            false,
        )
        .unwrap();

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricSafeBasicCollectiveAllReduceInPlaceFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveAllReduceInPlaceFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    From<LibfabricSafeBasicCollectiveAllReduceInPlaceFuture<T, B>>
    for CollectiveAllReduceInPlaceOpHandle<T, B>
{
    fn from(
        f: LibfabricSafeBasicCollectiveAllReduceInPlaceFuture<T, B>,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        CollectiveAllReduceInPlaceOpHandle {
            future: CollectiveAllReduceInPlaceOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricSafeBasicCollectiveAllReduceInPlaceFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveReduceFuture<T: Remote> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(super) op: ReduceOp,
    pub(crate) target: RootOrBuffer<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> LibfabricSafeBasicCollectiveReduceFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };

        LibfabricSafeBasicAlloc::reduce_inner(
            &self.alloc,
            &self.op,
            src,
            self.target.as_mut_slice(),
            false,
        )
        .unwrap();

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
            match &mut self.target {
                RootOrBuffer::Root(res) => {
                    let mut res_vec = Vec::new();
                    std::mem::swap(&mut res_vec, res);
                    Some(res_vec)
                }
                RootOrBuffer::NotRoot(_) => None,
            }
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Option<Vec<T>>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricSafeBasicCollectiveReduceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveReduceFuture").print();
        }
    }
}

impl<T: Remote> From<LibfabricSafeBasicCollectiveReduceFuture<T>> for CollectiveReduceOpHandle<T> {
    fn from(f: LibfabricSafeBasicCollectiveReduceFuture<T>) -> CollectiveReduceOpHandle<T> {
        CollectiveReduceOpHandle {
            future: CollectiveReduceOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicCollectiveReduceFuture<T> {
    type Output = Option<Vec<T>>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        match &mut self.target {
            RootOrBuffer::Root(res) => {
                let mut res_vec = Vec::new();
                std::mem::swap(&mut res_vec, res);
                Poll::Ready(Some(res_vec))
            }
            RootOrBuffer::NotRoot(_) => Poll::Ready(None),
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveReduceIntoBufferFuture<
    T: Remote,
    B: AsLamellarBuffer<T>,
> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(super) op: ReduceOp,
    pub(crate) target: RootOrLamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricSafeBasicCollectiveReduceIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };

        LibfabricSafeBasicAlloc::reduce_inner(
            &self.alloc,
            &self.op,
            src,
            self.target.as_mut_slice(),
            false,
        )
        .unwrap();

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricSafeBasicCollectiveReduceIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveReduceIntoBufferFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    From<LibfabricSafeBasicCollectiveReduceIntoBufferFuture<T, B>>
    for CollectiveReduceIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricSafeBasicCollectiveReduceIntoBufferFuture<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        CollectiveReduceIntoBufferOpHandle {
            future: CollectiveReduceIntoBufferOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricSafeBasicCollectiveReduceIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveReduceInPlaceFuture<T> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    root_pe: Option<usize>,
    phantom: std::marker::PhantomData<T>,
}

// impl<T: Remote> LibfabricSafeBasicCollectiveReduceInPlaceFuture<T> {
//     fn exec_op(&mut self) {
//         println!(
//             "performing collective reduce op: {:?} in place ",
//             self.op,
//         );

//         LibfabricSafeBasicAlloc::reduce_inplace_inner::<T>(
//             &self.alloc,
//             &self.op,
//             self.root_pe.clone(),
//             false,
//         )
//         .unwrap();
//
//         println!(
//             "collective reduce op: {:?} initiated",
//             self.op,
//         );
//         self.spawned = true;
//     }
//     pub(crate) fn block(self) {
//         self.exec_op();
//         self.alloc.ofi.quiesce().unwrap();
//     }

//     pub(crate) fn spawn(self) -> LamellarTask<()> {
//         self.exec_op();

//         let mut counters = Vec::new();
//         std::mem::swap(&mut counters, &mut self.counters);
//         self.scheduler.clone().spawn_task(self, counters)
//     }
// }

#[pinned_drop]
impl<T> PinnedDrop for LibfabricSafeBasicCollectiveReduceInPlaceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveReduceInPlaceFuture")
                .print();
        }
    }
}

// TODO: reduce_in_place never wired up for any backend, CollectiveReduceInPlaceOpHandle/Future commented out in comm/collective.rs
// impl<T> From<LibfabricSafeBasicCollectiveReduceInPlaceFuture<T>> for CollectiveReduceInPlaceOpHandle<T> {
//     fn from(f: LibfabricSafeBasicCollectiveReduceInPlaceFuture<T>) -> CollectiveReduceInPlaceOpHandle<T> {
//         CollectiveReduceInPlaceOpHandle {
//             future: CollectiveReduceInPlaceOpFuture::LibfabricSafeBasic(f),
//         }
//     }
// }

impl<T: Remote> Future for LibfabricSafeBasicCollectiveReduceInPlaceFuture<T> {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // if !self.spawned { // TODO: FIX
        //     self.exec_op();
        // }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        Poll::Ready(())
    }
}

impl CommAllocCollectiveAllReduce for LibfabricSafeBasicAlloc {
    fn reduce_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        op: ReduceOp,
    ) -> CollectiveAllReduceOpHandle<T> {
        LibfabricSafeBasicCollectiveAllReduceFuture {
            alloc: self.clone(),
            op: op,
            index,
            len,
            result: (0..len).map(|_| unsafe { std::mem::zeroed() }).collect(),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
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
        LibfabricSafeBasicCollectiveAllReduceIntoBufferFuture {
            alloc: self.clone(),
            op: op,
            index,
            len,
            result: dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn reduce_all_in_place<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        source_and_dst: LamellarBuffer<T, B>,
        op: ReduceOp,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        LibfabricSafeBasicCollectiveAllReduceInPlaceFuture {
            alloc: self.clone(),
            op: op,
            result: source_and_dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            phantom: std::marker::PhantomData,
        }
        .into()
    }
}

impl CommAllocCollectiveReduce for LibfabricSafeBasicAlloc {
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
        LibfabricSafeBasicCollectiveReduceFuture {
            alloc: self.clone(),
            index,
            len,
            op: op,
            target,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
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
        LibfabricSafeBasicCollectiveReduceIntoBufferFuture {
            alloc: self.clone(),
            op: op,
            index,
            len,
            target: root_or_buffer,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    // fn reduce_in_place<T: Remote>( // TODO: Fix
    //     &self,
    //     scheduler: &Arc<Scheduler>,
    //     counters: Option<Arc<[Arc<AMCounters>]>>,
    //     op: ReduceOp,
    //     root_pe: usize,
    // ) -> CollectiveReduceInPlaceOpHandle<T> {
    //     let root =  if root_pe != self.ofi.my_pe {
    //         Some(root_pe)
    //     }
    //     else {
    //         None
    //     };
    //     LibfabricSafeBasicCollectiveReduceInPlaceFuture {
    //         alloc: self.clone(),
    //         op: op,
    //         spawned: false,
    //         scheduler: scheduler.clone(),
    //         counters,
    //         root_pe: root,
    //         phantom: std::marker::PhantomData,
    //     }.into()
    // }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveAllGatherFuture<T: Remote> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> LibfabricSafeBasicCollectiveAllGatherFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        //println!(
        //     "performing collective gather result ptr: {:?} ",
        //     result_ptr
        // );
        LibfabricSafeBasicAlloc::allgather_inner(&self.alloc, src, &mut self.result, false)
            .unwrap();

        // println!(
        //     "collective all gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Vec<T> {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
            let mut res = Vec::new();
            std::mem::swap(&mut self.result, &mut res);
            res
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricSafeBasicCollectiveAllGatherFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveAllGatherFuture").print();
        }
    }
}

impl<T: Remote> From<LibfabricSafeBasicCollectiveAllGatherFuture<T>>
    for CollectiveAllGatherOpHandle<T>
{
    fn from(f: LibfabricSafeBasicCollectiveAllGatherFuture<T>) -> CollectiveAllGatherOpHandle<T> {
        CollectiveAllGatherOpHandle {
            future: CollectiveAllGatherOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicCollectiveAllGatherFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        let mut res = Vec::new();
        std::mem::swap(&mut self.result, &mut res);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveAllGatherIntoBufferFuture<
    T: Remote,
    B: AsLamellarBuffer<T>,
> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    LibfabricSafeBasicCollectiveAllGatherIntoBufferFuture<T, B>
{
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        LibfabricSafeBasicAlloc::allgather_inner(
            &self.alloc,
            src,
            self.result.as_mut_slice(),
            false,
        )
        .unwrap();

        // println!(
        //     "collective gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricSafeBasicCollectiveAllGatherIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle(
                "a LibfabricSafeBasicCollectiveAllGatherIntoBufferFuture",
            )
            .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    From<LibfabricSafeBasicCollectiveAllGatherIntoBufferFuture<T, B>>
    for CollectiveAllGatherIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricSafeBasicCollectiveAllGatherIntoBufferFuture<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B> {
        CollectiveAllGatherIntoBufferOpHandle {
            future: CollectiveAllGatherIntoBufferOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricSafeBasicCollectiveAllGatherIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveGatherFuture<T: Remote> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) target: RootOrBuffer<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> LibfabricSafeBasicCollectiveGatherFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };

        LibfabricSafeBasicAlloc::gather_inner(&self.alloc, src, self.target.as_mut_slice(), false)
            .unwrap();

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
            match &mut self.target {
                RootOrBuffer::Root(res) => {
                    let mut res_vec = Vec::new();
                    std::mem::swap(&mut res_vec, res);
                    Some(res_vec)
                }
                RootOrBuffer::NotRoot(_) => None,
            }
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Option<Vec<T>>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricSafeBasicCollectiveGatherFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveGatherFuture").print();
        }
    }
}

impl<T: Remote> From<LibfabricSafeBasicCollectiveGatherFuture<T>> for CollectiveGatherOpHandle<T> {
    fn from(f: LibfabricSafeBasicCollectiveGatherFuture<T>) -> CollectiveGatherOpHandle<T> {
        CollectiveGatherOpHandle {
            future: CollectiveGatherOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicCollectiveGatherFuture<T> {
    type Output = Option<Vec<T>>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        match &mut self.target {
            RootOrBuffer::Root(res) => {
                let mut res_vec = Vec::new();
                std::mem::swap(&mut res_vec, res);
                Poll::Ready(Some(res_vec))
            }
            RootOrBuffer::NotRoot(_) => Poll::Ready(None),
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveGatherIntoBufferFuture<
    T: Remote,
    B: AsLamellarBuffer<T>,
> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) target: RootOrLamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricSafeBasicCollectiveGatherIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };

        LibfabricSafeBasicAlloc::gather_inner(&self.alloc, src, self.target.as_mut_slice(), false)
            .unwrap();

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricSafeBasicCollectiveGatherIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveGatherIntoBufferFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    From<LibfabricSafeBasicCollectiveGatherIntoBufferFuture<T, B>>
    for CollectiveGatherIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricSafeBasicCollectiveGatherIntoBufferFuture<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B> {
        CollectiveGatherIntoBufferOpHandle {
            future: CollectiveGatherIntoBufferOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricSafeBasicCollectiveGatherIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveAllToAllFuture<T: Remote> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> LibfabricSafeBasicCollectiveAllToAllFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        // let result_ptr = self.result.as_mut_ptr();
        // println!(
        //     "performing collective gather result ptr: {:?} ",
        //     result_ptr
        // );
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        LibfabricSafeBasicAlloc::alltoall_inner(&self.alloc, src, &mut self.result, false).unwrap();

        // println!(
        //     "collective all gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Vec<T> {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
            let mut res = Vec::new();
            std::mem::swap(&mut self.result, &mut res);
            res
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricSafeBasicCollectiveAllToAllFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveAllToAllFuture").print();
        }
    }
}

impl<T: Remote> From<LibfabricSafeBasicCollectiveAllToAllFuture<T>>
    for CollectiveAllToAllOpHandle<T>
{
    fn from(f: LibfabricSafeBasicCollectiveAllToAllFuture<T>) -> CollectiveAllToAllOpHandle<T> {
        CollectiveAllToAllOpHandle {
            future: CollectiveAllToAllOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicCollectiveAllToAllFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        let mut res = Vec::new();
        std::mem::swap(&mut self.result, &mut res);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveAllToAllIntoBufferFuture<
    T: Remote,
    B: AsLamellarBuffer<T>,
> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricSafeBasicCollectiveAllToAllIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        LibfabricSafeBasicAlloc::alltoall_inner(
            &self.alloc,
            src,
            self.result.as_mut_slice(),
            false,
        )
        .unwrap();
        // println!(
        //     "collective gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricSafeBasicCollectiveAllToAllIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveAllToAllIntoBufferFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    From<LibfabricSafeBasicCollectiveAllToAllIntoBufferFuture<T, B>>
    for CollectiveAllToAllIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricSafeBasicCollectiveAllToAllIntoBufferFuture<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B> {
        CollectiveAllToAllIntoBufferOpHandle {
            future: CollectiveAllToAllIntoBufferOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricSafeBasicCollectiveAllToAllIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveBroadcastFuture<T: Remote> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) target: RootSrcOrBuffer<T>,
    pub(crate) len: usize,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> LibfabricSafeBasicCollectiveBroadcastFuture<T> {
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
        // let result_ptr = self.result.as_mut_ptr();
        // println!(
        //     "performing collective broadcast result ptr: {:?} ",
        //     result_ptr
        // );
        LibfabricSafeBasicAlloc::broadcast_inner(
            &self.alloc,
            // SAFETY: `alloc_elems` is this PE's live allocation; the root's window is this broadcast's source, which
            // nothing else references or writes while it runs.
            unsafe { self.target.as_mut_slice(alloc_elems, self.len) },
            false,
        )
        .unwrap();

        // println!(
        //     "collective broadcast initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
            match &mut self.target {
                RootSrcOrBuffer::Root(_) => None,
                RootSrcOrBuffer::NotRoot(items, _) => {
                    let mut res = Vec::new();
                    std::mem::swap(items, &mut res);
                    Some(res)
                }
            }
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Option<Vec<T>>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricSafeBasicCollectiveBroadcastFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveBroadcastFuture").print();
        }
    }
}

impl<T: Remote> From<LibfabricSafeBasicCollectiveBroadcastFuture<T>>
    for CollectiveBroadcastOpHandle<T>
{
    fn from(f: LibfabricSafeBasicCollectiveBroadcastFuture<T>) -> CollectiveBroadcastOpHandle<T> {
        CollectiveBroadcastOpHandle {
            future: CollectiveBroadcastOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicCollectiveBroadcastFuture<T> {
    type Output = Option<Vec<T>>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        match &mut self.target {
            RootSrcOrBuffer::Root(_) => Poll::Ready(None),
            RootSrcOrBuffer::NotRoot(items, _) => {
                let mut res = Vec::new();
                std::mem::swap(items, &mut res);
                Poll::Ready(Some(res))
            }
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveBroadcastIntoBufferFuture<
    T: Remote,
    B: AsLamellarBuffer<T>,
> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) target: RootSrcOrLamellarBufferInner<T, B>,
    pub(crate) len: usize,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    LibfabricSafeBasicCollectiveBroadcastIntoBufferFuture<T, B>
{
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
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        LibfabricSafeBasicAlloc::broadcast_inner(
            &self.alloc,
            // SAFETY: `alloc_elems` is this PE's live allocation; the root's window is this broadcast's source, which
            // nothing else references or writes while it runs.
            unsafe { self.target.as_mut_slice(alloc_elems, self.len) },
            false,
        )
        .unwrap();
        // println!(
        //     "collective gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricSafeBasicCollectiveBroadcastIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle(
                "a LibfabricSafeBasicCollectiveBroadcastIntoBufferFuture",
            )
            .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    From<LibfabricSafeBasicCollectiveBroadcastIntoBufferFuture<T, B>>
    for CollectiveBroadcastIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricSafeBasicCollectiveBroadcastIntoBufferFuture<T, B>,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B> {
        CollectiveBroadcastIntoBufferOpHandle {
            future: CollectiveBroadcastIntoBufferOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricSafeBasicCollectiveBroadcastIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveScatterFuture<T: Remote> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    src_or_root_pe: ScatterInputInner,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> LibfabricSafeBasicCollectiveScatterFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let alloc_slice = unsafe { self.alloc.as_slice() };
        // let result_ptr = self.result.as_mut_ptr();
        // println!(
        //     "performing collective broadcast result ptr: {:?} ",
        //     result_ptr
        // );
        LibfabricSafeBasicAlloc::scatter_inner(
            &self.alloc,
            &mut self.result,
            self.src_or_root_pe.as_slice(alloc_slice, self.len),
            false,
        )
        .unwrap();

        // println!(
        //     "collective scatter initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Vec<T> {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
            let mut res = Vec::new();
            std::mem::swap(&mut self.result, &mut res);
            res
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricSafeBasicCollectiveScatterFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveScatterFuture").print();
        }
    }
}

impl<T: Remote> From<LibfabricSafeBasicCollectiveScatterFuture<T>>
    for CollectiveScatterOpHandle<T>
{
    fn from(f: LibfabricSafeBasicCollectiveScatterFuture<T>) -> CollectiveScatterOpHandle<T> {
        CollectiveScatterOpHandle {
            future: CollectiveScatterOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicCollectiveScatterFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        let mut res = Vec::new();
        std::mem::swap(&mut self.result, &mut res);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveScatterIntoBufferFuture<
    T: Remote,
    B: AsLamellarBuffer<T>,
> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(crate) len: usize,
    src_or_root_pe: ScatterInputInner,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricSafeBasicCollectiveScatterIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let alloc_slice = unsafe { self.alloc.as_slice() };
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        LibfabricSafeBasicAlloc::scatter_inner(
            &self.alloc,
            self.result.as_mut_slice(),
            self.src_or_root_pe.as_slice(alloc_slice, self.len),
            false,
        )
        .unwrap();

        // println!(
        //     "collective gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricSafeBasicCollectiveScatterIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveScatterIntoBufferFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    From<LibfabricSafeBasicCollectiveScatterIntoBufferFuture<T, B>>
    for CollectiveScatterIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricSafeBasicCollectiveScatterIntoBufferFuture<T, B>,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B> {
        CollectiveScatterIntoBufferOpHandle {
            future: CollectiveScatterIntoBufferOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricSafeBasicCollectiveScatterIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveReduceScatterFuture<T: Remote> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> LibfabricSafeBasicCollectiveReduceScatterFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let alloc_slice = unsafe { self.alloc.as_slice() };
        let src = &alloc_slice[self.index..self.index + self.len];
        // let result_ptr = self.result.as_mut_ptr();
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        LibfabricSafeBasicAlloc::reduce_scatter_inner(
            &self.alloc,
            &self.op,
            src,
            &mut self.result,
            false,
        )
        .unwrap();

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Vec<T> {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
            let mut res = Vec::new();
            std::mem::swap(&mut self.result, &mut res);
            res
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricSafeBasicCollectiveReduceScatterFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricSafeBasicCollectiveReduceScatterFuture")
                .print();
        }
    }
}

impl<T: Remote> From<LibfabricSafeBasicCollectiveReduceScatterFuture<T>>
    for CollectiveReduceScatterOpHandle<T>
{
    fn from(
        f: LibfabricSafeBasicCollectiveReduceScatterFuture<T>,
    ) -> CollectiveReduceScatterOpHandle<T> {
        CollectiveReduceScatterOpHandle {
            future: CollectiveReduceScatterOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicCollectiveReduceScatterFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        let mut res = Vec::new();
        std::mem::swap(&mut self.result, &mut res);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicCollectiveReduceScatterIntoBufferFuture<
    T: Remote,
    B: AsLamellarBuffer<T>,
> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    LibfabricSafeBasicCollectiveReduceScatterIntoBufferFuture<T, B>
{
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let alloc_slice = unsafe { self.alloc.as_slice() };
        let src = &alloc_slice[self.index..self.index + self.len];
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        LibfabricSafeBasicAlloc::reduce_scatter_inner(
            &self.alloc,
            &self.op,
            src,
            crate::lamellae::collective::reduce_scatter_dst(
                self.result.as_mut_slice(),
                self.len,
                self.alloc.num_pes(),
            ),
            false,
        )
        .unwrap();

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.quiesce().unwrap();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricSafeBasicCollectiveReduceScatterIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle(
                "a LibfabricSafeBasicCollectiveReduceScatterIntoBufferFuture",
            )
            .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    From<LibfabricSafeBasicCollectiveReduceScatterIntoBufferFuture<T, B>>
    for CollectiveReduceScatterIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricSafeBasicCollectiveReduceScatterIntoBufferFuture<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        CollectiveReduceScatterIntoBufferOpHandle {
            future: CollectiveReduceScatterIntoBufferOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricSafeBasicCollectiveReduceScatterIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        Poll::Ready(())
    }
}

impl CommAllocCollectiveAllGather for LibfabricSafeBasicAlloc {
    fn gather_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllGatherOpHandle<T> {
        LibfabricSafeBasicCollectiveAllGatherFuture {
            alloc: self.clone(),
            index,
            len,
            result: (0..len * self.num_pes())
                .map(|_| unsafe { std::mem::zeroed() })
                .collect(),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn gather_all_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B> {
        LibfabricSafeBasicCollectiveAllGatherIntoBufferFuture {
            alloc: self.clone(),
            index,
            len,
            result: dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveGather for LibfabricSafeBasicAlloc {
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
                (0..len * self.num_pes())
                    .map(|_| unsafe { std::mem::zeroed() })
                    .collect(),
            )
        };
        LibfabricSafeBasicCollectiveGatherFuture {
            alloc: self.clone(),
            index,
            len,
            target,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn gather_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B> {
        LibfabricSafeBasicCollectiveGatherIntoBufferFuture {
            alloc: self.clone(),
            index,
            len,
            target: root_or_buffer,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveAllToAll for LibfabricSafeBasicAlloc {
    fn alltoall<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllToAllOpHandle<T> {
        LibfabricSafeBasicCollectiveAllToAllFuture {
            alloc: self.clone(),
            index,
            len,
            result: (0..len * self.num_pes())
                .map(|_| unsafe { std::mem::zeroed() })
                .collect(),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn alltoall_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        dst: LamellarBuffer<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B> {
        LibfabricSafeBasicCollectiveAllToAllIntoBufferFuture {
            alloc: self.clone(),
            index,
            len,
            result: dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveBroadcast for LibfabricSafeBasicAlloc {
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

        LibfabricSafeBasicCollectiveBroadcastFuture {
            alloc: self.clone(),
            target,
            len,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn broadcast_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        root_or_buffer: RootSrcOrLamellarBuffer<T, B>,
        len: usize,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B> {
        LibfabricSafeBasicCollectiveBroadcastIntoBufferFuture {
            alloc: self.clone(),
            target: root_or_buffer.into(),
            len,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveScatter for LibfabricSafeBasicAlloc {
    fn scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterOpHandle<T> {
        LibfabricSafeBasicCollectiveScatterFuture {
            alloc: self.clone(),
            len,
            src_or_root_pe: src_or_root_pe.into(),
            result: (0..len).map(|_| unsafe { std::mem::zeroed() }).collect(),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn scatter_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        result: LamellarBuffer<T, B>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B> {
        LibfabricSafeBasicCollectiveScatterIntoBufferFuture {
            alloc: self.clone(),
            len,
            result: result,
            src_or_root_pe: src_or_root_pe.into(),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveReduceScatter for LibfabricSafeBasicAlloc {
    fn reduce_scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        LibfabricSafeBasicCollectiveReduceScatterFuture {
            alloc: self.clone(),
            op: op,
            index,
            len,
            result: (0..len / self.num_pes())
                .map(|_| unsafe { std::mem::zeroed() })
                .collect(),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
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
        LibfabricSafeBasicCollectiveReduceScatterIntoBufferFuture {
            alloc: self.clone(),
            op: op,
            index,
            len,
            result: dst,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    // fn reduce_scatter_in_place<T: Remote, B: AsLamellarBuffer<T>>(
    //     &self,
    //     scheduler: &Arc<Scheduler>,
    //     counters: Option<Arc<[Arc<AMCounters>]>>,
    //     source_and_dst: LamellarBuffer<T, B>,
    //     op: ReduceOp,
    // ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {

    //     LibfabricSafeBasicCollectiveAllReduceInPlaceFuture {
    //         alloc: self.clone(),
    //         op: op,
    //         result: source_and_dst,
    //         spawned: false,
    //         scheduler: scheduler.clone(),
    //         counters,
    //         phantom: std::marker::PhantomData,
    //     }.into()
    // }
}
