use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use pin_project::{pin_project, pinned_drop};

use crate::{
    AsLamellarBuffer, BroadcastInput, LamellarBuffer, LamellarTask, Remote, ScatterInput,
    active_messaging::AMCounters,
    lamellae::{
        AtomicOp, CommAllocAddr,
        collective::{
            CollectiveAllGatherIntoBufferOpFuture, CollectiveAllGatherIntoBufferOpHandle,
            CollectiveAllGatherOpFuture, CollectiveAllGatherOpHandle,
            CollectiveAllReduceInPlaceOpFuture, CollectiveAllReduceInPlaceOpHandle,
            CollectiveAllReduceIntoBufferOpFuture, CollectiveAllReduceIntoBufferOpHandle,
            CollectiveAllReduceOpFuture, CollectiveAllReduceOpHandle,
            CollectiveAllToAllIntoBufferOpFuture, CollectiveAllToAllIntoBufferOpHandle,
            CollectiveAllToAllOpFuture, CollectiveAllToAllOpHandle,
            CollectiveBroadcastIntoBufferOpFuture, CollectiveBroadcastIntoBufferOpHandle,
            CollectiveBroadcastOpFuture, CollectiveBroadcastOpHandle,
            CollectiveGatherIntoBufferOpFuture, CollectiveGatherIntoBufferOpHandle,
            CollectiveGatherOpFuture, CollectiveGatherOpHandle, CollectiveReduceIntoBufferOpFuture,
            CollectiveReduceIntoBufferOpHandle, CollectiveReduceOpFuture, CollectiveReduceOpHandle,
            CollectiveReduceScatterIntoBufferOpFuture, CollectiveReduceScatterIntoBufferOpHandle,
            CollectiveReduceScatterOpFuture, CollectiveReduceScatterOpHandle,
            CollectiveScatterIntoBufferOpFuture, CollectiveScatterIntoBufferOpHandle,
            CollectiveScatterOpFuture, CollectiveScatterOpHandle, CommAllocCollectiveAllGather,
            CommAllocCollectiveAllReduce, CommAllocCollectiveAllToAll,
            CommAllocCollectiveBroadcast, CommAllocCollectiveGather, CommAllocCollectiveReduce,
            CommAllocCollectiveReduceScatter, CommAllocCollectiveScatter, ReduceOp, RootOrBuffer,
            RootOrLamellarBuffer, RootSrcOrBuffer, RootSrcOrLamellarBuffer,
            RootSrcOrLamellarBufferInner, ScatterInputInner, local_reduce,
        },
        net_atomic_fetch_op,
        shmem_dist_emu_lamellae::fabric::ShmemDistEmuAlloc,
    },
    scheduler::Scheduler,
    warnings::RuntimeWarning,
};

/// Called once per iteration of every spin-wait in this file.  With the single-thread executor a PE has one thread, so a
/// PE spinning in a collective would never run the task that serves incoming messages, and a slower PE waiting for an
/// answer from it would never arrive at the collective.  `set_spin_progress` installs a callback that runs one scheduler
/// task per spin so that the PE keeps serving; without a callback the spin just yields.
static SPIN_PROGRESS: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

pub(crate) fn set_spin_progress(f: Box<dyn Fn() + Send + Sync>) {
    let _ = SPIN_PROGRESS.set(f);
}

#[inline]
fn spin_pause() {
    match SPIN_PROGRESS.get() {
        Some(f) => f(),
        None => std::thread::yield_now(),
    }
}

/// Every PE reduces all PEs' `len` elements into `out`, by reading its peers' data in place. Unlike `reduce_to_root`
/// this needs no atomic operations, so it works for any element type `local_reduce` knows, floats included, and every PE
/// folds the PEs in rank order, so all PEs get the same bits.
///
/// Protocol, on the allocation's shared barrier counter (0 on entry, 0 again on return): each PE publishes the index of its
/// input, bumps the counter (arrive), waits for the counter to reach `n`, reads and folds, and bumps it again (done). Only
/// PE 0 waits for the counter to reach `2n`; it then resets it, and the other PEs wait for that reset, which tells them
/// everyone is done. (Waiting for `2n` on every PE would race with the reset: a slow PE could poll after it and miss it.)
/// Nobody changes its input before then, and `before_return` runs at that point, for example to restore an input that was
/// staged.
fn all_reduce_pull<T: Remote>(
    alloc: &ShmemDistEmuAlloc,
    index: usize,
    len: usize,
    op: &ReduceOp,
    out: &mut [T],
    before_return: impl FnOnce(),
) {
    let (n, me) = (alloc.num_pes(), alloc.my_alloc_pe);
    alloc.coll_set_index(me, index);
    alloc.coll_inc_barrier();
    while alloc.coll_get_barrier() < n {
        spin_pause();
    }
    for pe in 0..n {
        let addr = alloc.pe_base_offset_rel(pe) + alloc.coll_index(pe) * std::mem::size_of::<T>();
        let src = unsafe { std::slice::from_raw_parts(addr as *const T, len) };
        if pe == 0 {
            out.copy_from_slice(src);
        } else {
            local_reduce(op, out, src);
        }
    }
    alloc.coll_inc_barrier();
    if me == 0 {
        while alloc.coll_get_barrier() < 2 * n {
            spin_pause();
        }
        before_return();
        alloc.coll_reset_barrier();
    } else {
        // our own `done` already put the counter above `n`, and only PE 0's reset brings it back below
        while alloc.coll_get_barrier() >= n {
            spin_pause();
        }
        before_return();
    }
}

fn reduce_to_root<T: Remote>(
    root: usize,
    alloc: &ShmemDistEmuAlloc,
    result: Option<&mut [T]>,
    index: usize,
    len: usize,
    op: &ReduceOp,
) -> Option<usize> {
    let alloc_slice = unsafe { alloc.as_mut_slice() };
    let my_slice = &mut alloc_slice[index..index + len];

    if alloc.my_alloc_pe == root {
        alloc.coll_set_index(root, index);
        alloc.coll_inc_barrier();

        while alloc.coll_get_barrier() < alloc.num_pes() {
            spin_pause();
        }

        if let Some(result) = result {
            result.copy_from_slice(my_slice);
        }
        None
    } else {
        while alloc.coll_get_barrier() == 0 {
            spin_pause();
        }

        let remote_dst_address =
            alloc.pe_base_offset_rel(root) + alloc.coll_index(root) * std::mem::size_of::<T>();
        for (i, s) in my_slice.iter().enumerate() {
            let remote_dest = CommAllocAddr(remote_dst_address + i * std::mem::size_of::<T>());
            let atomic_op = reduce_to_atomic_op::<T>(*s, op);
            let mut old: T = unsafe { std::mem::zeroed() };
            net_atomic_fetch_op(&atomic_op, &remote_dest, &raw mut old);
        }
        alloc.coll_inc_barrier();

        Some(remote_dst_address)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveAllReduceFuture<T: Remote> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

fn reduce_to_atomic_op<T>(val: T, op: &ReduceOp) -> AtomicOp<T> {
    match op {
        ReduceOp::Min => AtomicOp::FetchMin(Box::pin(val)),
        ReduceOp::Max => AtomicOp::FetchMax(Box::pin(val)),
        ReduceOp::Sum => AtomicOp::FetchSum(Box::pin(val)),
        ReduceOp::Prod => AtomicOp::FetchProd(Box::pin(val)),
        ReduceOp::BitOr => AtomicOp::FetchBitOr(Box::pin(val)),
        ReduceOp::BitXor => AtomicOp::FetchBitXor(Box::pin(val)),
        ReduceOp::BitAnd => AtomicOp::FetchBitAnd(Box::pin(val)),
    }
}

impl<T: Remote> ShmemDistEmuCollectiveAllReduceFuture<T> {
    fn exec_op(&mut self) {
        all_reduce_pull(
            &self.alloc,
            self.index,
            self.len,
            &self.op,
            &mut self.result[..],
            || {},
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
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
impl<T: Remote> PinnedDrop for ShmemDistEmuCollectiveAllReduceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveAllReduceFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemDistEmuCollectiveAllReduceFuture<T>> for CollectiveAllReduceOpHandle<T> {
    fn from(f: ShmemDistEmuCollectiveAllReduceFuture<T>) -> CollectiveAllReduceOpHandle<T> {
        CollectiveAllReduceOpHandle {
            future: CollectiveAllReduceOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuCollectiveAllReduceFuture<T> {
    type Output = Vec<T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut res = Vec::new();
        std::mem::swap(&mut self.result, &mut res);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveAllReduceIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>>
{
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemDistEmuCollectiveAllReduceIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        all_reduce_pull(
            &self.alloc,
            self.index,
            self.len,
            &self.op,
            self.result.as_mut_slice(),
            || {},
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemDistEmuCollectiveAllReduceIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveAllReduceIntoBufferFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemDistEmuCollectiveAllReduceIntoBufferFuture<T, B>>
    for CollectiveAllReduceIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemDistEmuCollectiveAllReduceIntoBufferFuture<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        CollectiveAllReduceIntoBufferOpHandle {
            future: CollectiveAllReduceIntoBufferOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for ShmemDistEmuCollectiveAllReduceIntoBufferFuture<T, B>
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveAllReduceInPlaceFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(super) op: ReduceOp,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    phantom: std::marker::PhantomData<T>,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemDistEmuCollectiveAllReduceInPlaceFuture<T, B> {
    fn exec_op(&mut self) {
        let len = self.result.len();
        assert!(
            len * std::mem::size_of::<T>() <= self.alloc.num_bytes(),
            "reduce_all_in_place buffer ({} bytes) exceeds shmem collective scratch capacity ({} bytes)",
            len * std::mem::size_of::<T>(),
            self.alloc.num_bytes(),
        );
        // stage the caller's (possibly off-alloc) buffer through this alloc's own shmem-backed scratch region, since
        // only the alloc's own memory is visible to the other PEs; the region's previous contents are put back once
        // every PE has finished reading
        let alloc_slice = unsafe { self.alloc.as_mut_slice() };
        let my_slice = &mut alloc_slice[0..len];
        let saved: Vec<T> = my_slice.to_vec();
        my_slice.copy_from_slice(self.result.as_slice());
        all_reduce_pull(
            &self.alloc,
            0,
            len,
            &self.op,
            self.result.as_mut_slice(),
            || my_slice.copy_from_slice(&saved),
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemDistEmuCollectiveAllReduceInPlaceFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveAllReduceInPlaceFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemDistEmuCollectiveAllReduceInPlaceFuture<T, B>>
    for CollectiveAllReduceInPlaceOpHandle<T, B>
{
    fn from(
        f: ShmemDistEmuCollectiveAllReduceInPlaceFuture<T, B>,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        CollectiveAllReduceInPlaceOpHandle {
            future: CollectiveAllReduceInPlaceOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for ShmemDistEmuCollectiveAllReduceInPlaceFuture<T, B>
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveReduceFuture<T: Remote> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(super) op: ReduceOp,
    pub(crate) target: RootOrBuffer<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemDistEmuCollectiveReduceFuture<T> {
    fn exec_op(&mut self) {
        let alloc_slice = unsafe { self.alloc.as_mut_slice() };
        let my_slice = &mut alloc_slice[self.index..self.index + self.len];
        let mut to_replace: Vec<T> = (0..my_slice.len())
            .map(|_| unsafe { std::mem::zeroed() })
            .collect();
        to_replace.copy_from_slice(my_slice);
        match &mut self.target {
            RootOrBuffer::Root(result) => {
                let _ = reduce_to_root(
                    self.alloc.my_alloc_pe,
                    &self.alloc,
                    Some(&mut result[..]),
                    self.index,
                    self.len,
                    &self.op,
                );
                self.alloc.coll_inc_barrier();
                while self.alloc.coll_get_barrier() < 2 * self.alloc.num_pes() {
                    spin_pause();
                }
                self.alloc.coll_reset_barrier();
                my_slice.copy_from_slice(&to_replace);
            }
            RootOrBuffer::NotRoot(root) => {
                let _ =
                    reduce_to_root::<T>(*root, &self.alloc, None, self.index, self.len, &self.op);
                while self.alloc.coll_get_barrier() < self.alloc.num_pes() {
                    spin_pause();
                }
                self.alloc.coll_inc_barrier();

                while self.alloc.coll_get_barrier() >= self.alloc.num_pes() {
                    spin_pause();
                }
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        self.exec_op();
        match &mut self.target {
            RootOrBuffer::Root(r) => {
                let mut res = Vec::new();
                std::mem::swap(&mut res, r);
                Some(res)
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
impl<T: Remote> PinnedDrop for ShmemDistEmuCollectiveReduceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveReduceFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemDistEmuCollectiveReduceFuture<T>> for CollectiveReduceOpHandle<T> {
    fn from(f: ShmemDistEmuCollectiveReduceFuture<T>) -> CollectiveReduceOpHandle<T> {
        CollectiveReduceOpHandle {
            future: CollectiveReduceOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuCollectiveReduceFuture<T> {
    type Output = Option<Vec<T>>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match &mut self.target {
            RootOrBuffer::Root(r) => {
                let mut res = Vec::new();
                std::mem::swap(&mut res, r);
                Poll::Ready(Some(res))
            }
            RootOrBuffer::NotRoot(_) => Poll::Ready(None),
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveReduceIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(super) op: ReduceOp,
    pub(crate) target: RootOrLamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemDistEmuCollectiveReduceIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        let alloc_slice = unsafe { self.alloc.as_mut_slice() };
        let my_slice = &mut alloc_slice[self.index..self.index + self.len];
        let mut to_replace: Vec<T> = (0..my_slice.len())
            .map(|_| unsafe { std::mem::zeroed() })
            .collect();
        to_replace.copy_from_slice(my_slice);
        match &mut self.target {
            RootOrLamellarBuffer::Root(result) => {
                let _ = reduce_to_root(
                    self.alloc.my_alloc_pe,
                    &self.alloc,
                    Some(result.as_mut_slice()),
                    self.index,
                    self.len,
                    &self.op,
                );
                self.alloc.coll_inc_barrier();
                while self.alloc.coll_get_barrier() < 2 * self.alloc.num_pes() {
                    spin_pause();
                }
                self.alloc.coll_reset_barrier();
                my_slice.copy_from_slice(&to_replace);
            }
            RootOrLamellarBuffer::NotRoot(root) => {
                let _ =
                    reduce_to_root::<T>(*root, &self.alloc, None, self.index, self.len, &self.op);
                while self.alloc.coll_get_barrier() < self.alloc.num_pes() {
                    spin_pause();
                }
                self.alloc.coll_inc_barrier();

                while self.alloc.coll_get_barrier() >= self.alloc.num_pes() {
                    spin_pause();
                }
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemDistEmuCollectiveReduceIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveReduceIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemDistEmuCollectiveReduceIntoBufferFuture<T, B>>
    for CollectiveReduceIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemDistEmuCollectiveReduceIntoBufferFuture<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        CollectiveReduceIntoBufferOpHandle {
            future: CollectiveReduceIntoBufferOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for ShmemDistEmuCollectiveReduceIntoBufferFuture<T, B>
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}
fn gather<T: Remote>(
    root: usize,
    alloc: &ShmemDistEmuAlloc,
    result: Option<&mut [T]>,
    index: usize,
    len: usize,
) {
    alloc.coll_set_index(alloc.my_alloc_pe, index);
    alloc.coll_inc_barrier();
    while alloc.coll_get_barrier() < alloc.num_pes() {
        spin_pause();
    }

    if let Some(result) = result {
        for pe in 0..alloc.num_pes() {
            let remote_src_address =
                alloc.pe_base_offset_rel(pe) + alloc.coll_index(pe) * std::mem::size_of::<T>();
            let remote_src_slice =
                unsafe { std::slice::from_raw_parts(remote_src_address as *const T, len) };
            result[(pe * len)..((pe + 1) * len)].copy_from_slice(remote_src_slice);
        }
    }

    alloc.coll_inc_barrier();

    if alloc.my_alloc_pe == root {
        while alloc.coll_get_barrier() < 2 * alloc.num_pes() {
            spin_pause();
        }
        alloc.coll_reset_barrier();
    } else {
        while alloc.coll_get_barrier() >= alloc.num_pes() {
            spin_pause();
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveAllGatherFuture<T: Remote> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemDistEmuCollectiveAllGatherFuture<T> {
    fn exec_op(&mut self) {
        gather(0, &self.alloc, Some(&mut self.result), self.index, self.len);
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);

        res
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemDistEmuCollectiveAllGatherFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveAllGatherFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemDistEmuCollectiveAllGatherFuture<T>> for CollectiveAllGatherOpHandle<T> {
    fn from(f: ShmemDistEmuCollectiveAllGatherFuture<T>) -> CollectiveAllGatherOpHandle<T> {
        CollectiveAllGatherOpHandle {
            future: CollectiveAllGatherOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuCollectiveAllGatherFuture<T> {
    type Output = Vec<T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveAllGatherIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>>
{
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemDistEmuCollectiveAllGatherIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        gather(
            0,
            &self.alloc,
            Some(self.result.as_mut_slice()),
            self.index,
            self.len,
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemDistEmuCollectiveAllGatherIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveAllGatherIntoBufferFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemDistEmuCollectiveAllGatherIntoBufferFuture<T, B>>
    for CollectiveAllGatherIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemDistEmuCollectiveAllGatherIntoBufferFuture<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B> {
        CollectiveAllGatherIntoBufferOpHandle {
            future: CollectiveAllGatherIntoBufferOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for ShmemDistEmuCollectiveAllGatherIntoBufferFuture<T, B>
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveGatherFuture<T: Remote> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) target: RootOrBuffer<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemDistEmuCollectiveGatherFuture<T> {
    fn exec_op(&mut self) {
        match &mut self.target {
            RootOrBuffer::Root(result) => {
                gather(
                    self.alloc.my_alloc_pe,
                    &self.alloc,
                    Some(result.as_mut_slice()),
                    self.index,
                    self.len,
                );
            }
            RootOrBuffer::NotRoot(root) => {
                gather::<T>(*root, &self.alloc, None, self.index, self.len);
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        self.exec_op();
        match &mut self.target {
            RootOrBuffer::Root(r) => {
                let mut res = Vec::new();
                std::mem::swap(&mut res, r);
                Some(res)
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
impl<T: Remote> PinnedDrop for ShmemDistEmuCollectiveGatherFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveGatherFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemDistEmuCollectiveGatherFuture<T>> for CollectiveGatherOpHandle<T> {
    fn from(f: ShmemDistEmuCollectiveGatherFuture<T>) -> CollectiveGatherOpHandle<T> {
        CollectiveGatherOpHandle {
            future: CollectiveGatherOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuCollectiveGatherFuture<T> {
    type Output = Option<Vec<T>>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        match &mut self.target {
            RootOrBuffer::Root(r) => {
                let mut res = Vec::new();
                std::mem::swap(&mut res, r);
                Poll::Ready(Some(res))
            }
            RootOrBuffer::NotRoot(_) => Poll::Ready(None),
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveGatherIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) target: RootOrLamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemDistEmuCollectiveGatherIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        match &mut self.target {
            RootOrLamellarBuffer::Root(result) => {
                gather(
                    self.alloc.my_alloc_pe,
                    &self.alloc,
                    Some(result.as_mut_slice()),
                    self.index,
                    self.len,
                );
            }
            RootOrLamellarBuffer::NotRoot(root) => {
                gather::<T>(*root, &self.alloc, None, self.index, self.len);
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemDistEmuCollectiveGatherIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveGatherIntoBufferFuture").print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemDistEmuCollectiveGatherIntoBufferFuture<T, B>>
    for CollectiveGatherIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemDistEmuCollectiveGatherIntoBufferFuture<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B> {
        CollectiveGatherIntoBufferOpHandle {
            future: CollectiveGatherIntoBufferOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for ShmemDistEmuCollectiveGatherIntoBufferFuture<T, B>
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveAllToAllFuture<T: Remote> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemDistEmuCollectiveAllToAllFuture<T> {
    fn exec_op(&mut self) {
        gather(0, &self.alloc, Some(&mut self.result), self.index, self.len);
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        res
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemDistEmuCollectiveAllToAllFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveAllToAllFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemDistEmuCollectiveAllToAllFuture<T>> for CollectiveAllToAllOpHandle<T> {
    fn from(f: ShmemDistEmuCollectiveAllToAllFuture<T>) -> CollectiveAllToAllOpHandle<T> {
        CollectiveAllToAllOpHandle {
            future: CollectiveAllToAllOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuCollectiveAllToAllFuture<T> {
    type Output = Vec<T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveAllToAllIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>>
{
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemDistEmuCollectiveAllToAllIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        gather(
            0,
            &self.alloc,
            Some(self.result.as_mut_slice()),
            self.index,
            self.len,
        );
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemDistEmuCollectiveAllToAllIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveAllToAllIntoBufferFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemDistEmuCollectiveAllToAllIntoBufferFuture<T, B>>
    for CollectiveAllToAllIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemDistEmuCollectiveAllToAllIntoBufferFuture<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B> {
        CollectiveAllToAllIntoBufferOpHandle {
            future: CollectiveAllToAllIntoBufferOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for ShmemDistEmuCollectiveAllToAllIntoBufferFuture<T, B>
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveBroadcastFuture<T: Remote> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) target: RootSrcOrBuffer<T>,
    pub(crate) len: usize,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

fn broadcast_root_side(alloc: &ShmemDistEmuAlloc, root_index: usize, _len: usize) {
    alloc.coll_set_index(alloc.my_alloc_pe, root_index);
    alloc.coll_inc_barrier();
    while alloc.coll_get_barrier() < alloc.num_pes() {
        spin_pause();
    }
    alloc.coll_inc_barrier();
    while alloc.coll_get_barrier() < 2 * alloc.num_pes() {
        spin_pause();
    }

    alloc.coll_reset_barrier();
}

fn broadcast_non_root_side<T: Remote>(
    alloc: &ShmemDistEmuAlloc,
    root_index: usize,
    len: usize,
    res: &mut [T],
) {
    while alloc.coll_get_barrier() == 0 {
        spin_pause();
    }

    let remote_src_address = alloc.pe_base_offset_rel(root_index)
        + alloc.coll_index(root_index) * std::mem::size_of::<T>();

    let remote_src_slice =
        unsafe { std::slice::from_raw_parts(remote_src_address as *const T, len) };
    res.copy_from_slice(remote_src_slice);
    alloc.coll_inc_barrier();
    while alloc.coll_get_barrier() < alloc.num_pes() {
        spin_pause();
    }
    alloc.coll_inc_barrier();

    while alloc.coll_get_barrier() >= alloc.num_pes() {
        spin_pause();
    }
}

impl<T: Remote> ShmemDistEmuCollectiveBroadcastFuture<T> {
    fn exec_op(&mut self) {
        match self.target {
            RootSrcOrBuffer::Root(index) => {
                broadcast_root_side(&self.alloc, index, self.len);
            }
            RootSrcOrBuffer::NotRoot(ref mut res, root) => {
                broadcast_non_root_side(&self.alloc, root, self.len, res.as_mut_slice());
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        self.exec_op();
        match &mut self.target {
            RootSrcOrBuffer::Root(_) => None,
            RootSrcOrBuffer::NotRoot(items, _) => {
                let mut res = Vec::new();
                std::mem::swap(items, &mut res);
                Some(res)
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
impl<T: Remote> PinnedDrop for ShmemDistEmuCollectiveBroadcastFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveBroadcastFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemDistEmuCollectiveBroadcastFuture<T>> for CollectiveBroadcastOpHandle<T> {
    fn from(f: ShmemDistEmuCollectiveBroadcastFuture<T>) -> CollectiveBroadcastOpHandle<T> {
        CollectiveBroadcastOpHandle {
            future: CollectiveBroadcastOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuCollectiveBroadcastFuture<T> {
    type Output = Option<Vec<T>>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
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
pub(crate) struct ShmemDistEmuCollectiveBroadcastIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>>
{
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) target: RootSrcOrLamellarBufferInner<T, B>,
    pub(crate) len: usize,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemDistEmuCollectiveBroadcastIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        match self.target {
            RootSrcOrLamellarBufferInner::Root(index) => {
                broadcast_root_side(&self.alloc, index, self.len);
            }
            RootSrcOrLamellarBufferInner::NotRoot(ref mut res, root) => {
                broadcast_non_root_side(&self.alloc, root, self.len, res.as_mut_slice());
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemDistEmuCollectiveBroadcastIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveBroadcastIntoBufferFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemDistEmuCollectiveBroadcastIntoBufferFuture<T, B>>
    for CollectiveBroadcastIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemDistEmuCollectiveBroadcastIntoBufferFuture<T, B>,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B> {
        CollectiveBroadcastIntoBufferOpHandle {
            future: CollectiveBroadcastIntoBufferOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for ShmemDistEmuCollectiveBroadcastIntoBufferFuture<T, B>
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

fn scatter_root_side<T: Remote>(
    alloc: &ShmemDistEmuAlloc,
    index: usize,
    len: usize,
    res: &mut [T],
) {
    let alloc_slice = unsafe { alloc.as_mut_slice() };
    // the root is a receiver too: it takes the chunk for its own rank, like the other PEs
    let own = index + alloc.my_alloc_pe * len;
    let my_slice = &mut alloc_slice[own..own + len];
    res.copy_from_slice(my_slice);
    alloc.coll_set_index(alloc.my_alloc_pe, index);
    alloc.coll_inc_barrier();
    while alloc.coll_get_barrier() < alloc.num_pes() {
        spin_pause();
    }
    alloc.coll_inc_barrier();
    while alloc.coll_get_barrier() < 2 * alloc.num_pes() {
        spin_pause();
    }

    alloc.coll_reset_barrier();
}

fn scatter_non_root_side<T: Remote>(
    alloc: &ShmemDistEmuAlloc,
    root_index: usize,
    len: usize,
    res: &mut [T],
) {
    while alloc.coll_get_barrier() == 0 {
        spin_pause();
    }

    let remote_src_address = alloc.pe_base_offset_rel(root_index)
        + alloc.coll_index(root_index) * std::mem::size_of::<T>();

    let remote_src_slice = unsafe {
        std::slice::from_raw_parts(remote_src_address as *const T, len * alloc.num_pes())
    };
    res.copy_from_slice(&remote_src_slice[alloc.my_alloc_pe * len..(alloc.my_alloc_pe + 1) * len]);
    alloc.coll_inc_barrier();
    while alloc.coll_get_barrier() < alloc.num_pes() {
        spin_pause();
    }
    alloc.coll_inc_barrier();

    while alloc.coll_get_barrier() >= alloc.num_pes() {
        spin_pause();
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveScatterFuture<T: Remote> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    src_or_root_pe: ScatterInputInner,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemDistEmuCollectiveScatterFuture<T> {
    fn exec_op(&mut self) {
        match self.src_or_root_pe {
            ScatterInputInner::Root(index) => {
                scatter_root_side(&self.alloc, index, self.len, &mut self.result);
            }
            ScatterInputInner::NotRoot(root) => {
                scatter_non_root_side(&self.alloc, root, self.len, &mut self.result);
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        res
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemDistEmuCollectiveScatterFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveScatterFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemDistEmuCollectiveScatterFuture<T>> for CollectiveScatterOpHandle<T> {
    fn from(f: ShmemDistEmuCollectiveScatterFuture<T>) -> CollectiveScatterOpHandle<T> {
        CollectiveScatterOpHandle {
            future: CollectiveScatterOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuCollectiveScatterFuture<T> {
    type Output = Vec<T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveScatterIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(crate) len: usize,
    src_or_root_pe: ScatterInputInner,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemDistEmuCollectiveScatterIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        match self.src_or_root_pe {
            ScatterInputInner::Root(index) => {
                scatter_root_side(&self.alloc, index, self.len, self.result.as_mut_slice());
            }
            ScatterInputInner::NotRoot(root) => {
                scatter_non_root_side(&self.alloc, root, self.len, self.result.as_mut_slice());
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemDistEmuCollectiveScatterIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveScatterIntoBufferFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<ShmemDistEmuCollectiveScatterIntoBufferFuture<T, B>>
    for CollectiveScatterIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemDistEmuCollectiveScatterIntoBufferFuture<T, B>,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B> {
        CollectiveScatterIntoBufferOpHandle {
            future: CollectiveScatterIntoBufferOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for ShmemDistEmuCollectiveScatterIntoBufferFuture<T, B>
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveReduceScatterFuture<T: Remote> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: Vec<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemDistEmuCollectiveReduceScatterFuture<T> {
    fn exec_op(&mut self) {
        let alloc_slice = unsafe { self.alloc.as_mut_slice() };
        let my_slice = &mut alloc_slice[self.index..self.index + self.len];
        let mut to_replace: Vec<T> = (0..my_slice.len())
            .map(|_| unsafe { std::mem::zeroed() })
            .collect();
        to_replace.copy_from_slice(my_slice);
        let chunk_size = self.len / self.alloc.num_pes();
        let remote_dst_address =
            reduce_to_root::<T>(0, &self.alloc, None, self.index, self.len, &self.op);
        if self.alloc.my_alloc_pe == 0 {
            self.result.copy_from_slice(
                &my_slice[self.alloc.my_alloc_pe * chunk_size
                    ..(self.alloc.my_alloc_pe + 1) * chunk_size],
            );
            self.alloc.coll_inc_barrier();

            while self.alloc.coll_get_barrier() != 2 * self.alloc.num_pes() {
                spin_pause();
            }

            self.alloc.coll_reset_barrier();
            my_slice.copy_from_slice(&to_replace);
        } else {
            while self.alloc.coll_get_barrier() < self.alloc.num_pes() {
                spin_pause();
            }

            let remote_dst_slice = unsafe {
                std::slice::from_raw_parts(remote_dst_address.unwrap() as *const T, self.len)
            };

            self.result.copy_from_slice(
                &remote_dst_slice[self.alloc.my_alloc_pe * chunk_size
                    ..(self.alloc.my_alloc_pe + 1) * chunk_size],
            );
            self.alloc.coll_inc_barrier();
            while self.alloc.coll_get_barrier() >= self.alloc.num_pes() {
                spin_pause();
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_op();
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        res
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for ShmemDistEmuCollectiveReduceScatterFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveReduceScatterFuture").print();
        }
    }
}

impl<T: Remote> From<ShmemDistEmuCollectiveReduceScatterFuture<T>>
    for CollectiveReduceScatterOpHandle<T>
{
    fn from(f: ShmemDistEmuCollectiveReduceScatterFuture<T>) -> CollectiveReduceScatterOpHandle<T> {
        CollectiveReduceScatterOpHandle {
            future: CollectiveReduceScatterOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuCollectiveReduceScatterFuture<T> {
    type Output = Vec<T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut res = Vec::new();
        std::mem::swap(&mut res, &mut self.result);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuCollectiveReduceScatterIntoBufferFuture<
    T: Remote,
    B: AsLamellarBuffer<T>,
> {
    pub(crate) alloc: ShmemDistEmuAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: LamellarBuffer<T, B>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote, B: AsLamellarBuffer<T>> ShmemDistEmuCollectiveReduceScatterIntoBufferFuture<T, B> {
    fn exec_op(&mut self) {
        let alloc_slice = unsafe { self.alloc.as_mut_slice() };
        let my_slice = &mut alloc_slice[self.index..self.index + self.len];
        let mut to_replace: Vec<T> = (0..my_slice.len())
            .map(|_| unsafe { std::mem::zeroed() })
            .collect();
        let chunk_size = self.len / self.alloc.num_pes();
        to_replace.copy_from_slice(my_slice);
        let remote_dst_address =
            reduce_to_root::<T>(0, &self.alloc, None, self.index, self.len, &self.op);
        if self.alloc.my_alloc_pe == 0 {
            crate::lamellae::collective::reduce_scatter_dst(
                self.result.as_mut_slice(),
                self.len,
                self.alloc.num_pes(),
            )
            .copy_from_slice(
                &my_slice[self.alloc.my_alloc_pe * chunk_size
                    ..(self.alloc.my_alloc_pe + 1) * chunk_size],
            );
            self.alloc.coll_inc_barrier();

            while self.alloc.coll_get_barrier() != 2 * self.alloc.num_pes() {
                spin_pause();
            }

            self.alloc.coll_reset_barrier();
            my_slice.copy_from_slice(&to_replace);
        } else {
            while self.alloc.coll_get_barrier() < self.alloc.num_pes() {
                spin_pause();
            }

            let remote_dst_slice = unsafe {
                std::slice::from_raw_parts(remote_dst_address.unwrap() as *const T, self.len)
            };
            crate::lamellae::collective::reduce_scatter_dst(
                self.result.as_mut_slice(),
                self.len,
                self.alloc.num_pes(),
            )
            .copy_from_slice(
                &remote_dst_slice[self.alloc.my_alloc_pe * chunk_size
                    ..(self.alloc.my_alloc_pe + 1) * chunk_size],
            );
            self.alloc.coll_inc_barrier();
            while self.alloc.coll_get_barrier() >= self.alloc.num_pes() {
                spin_pause();
            }
        }
        self.spawned = true;
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();

        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for ShmemDistEmuCollectiveReduceScatterIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a ShmemDistEmuCollectiveReduceScatterIntoBufferFuture")
                .print();
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>>
    From<ShmemDistEmuCollectiveReduceScatterIntoBufferFuture<T, B>>
    for CollectiveReduceScatterIntoBufferOpHandle<T, B>
{
    fn from(
        f: ShmemDistEmuCollectiveReduceScatterIntoBufferFuture<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        CollectiveReduceScatterIntoBufferOpHandle {
            future: CollectiveReduceScatterIntoBufferOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for ShmemDistEmuCollectiveReduceScatterIntoBufferFuture<T, B>
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

impl CommAllocCollectiveAllReduce for ShmemDistEmuAlloc {
    fn reduce_all<T: crate::Remote>(
        &self,
        scheduler: &std::sync::Arc<crate::scheduler::Scheduler>,
        counters: Option<std::sync::Arc<[std::sync::Arc<crate::active_messaging::AMCounters>]>>,
        index: usize,
        len: usize,
        op: crate::lamellae::collective::ReduceOp,
    ) -> crate::lamellae::collective::CollectiveAllReduceOpHandle<T> {
        ShmemDistEmuCollectiveAllReduceFuture {
            alloc: self.clone(),
            op,
            index,
            len,
            result: (0..len).map(|_| unsafe { std::mem::zeroed() }).collect(),
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }

    fn reduce_all_into_buffer<T: crate::Remote, B: crate::AsLamellarBuffer<T>>(
        &self,
        scheduler: &std::sync::Arc<crate::scheduler::Scheduler>,
        counters: Option<std::sync::Arc<[std::sync::Arc<crate::active_messaging::AMCounters>]>>,
        index: usize,
        len: usize,
        op: crate::lamellae::collective::ReduceOp,
        dst: crate::LamellarBuffer<T, B>,
    ) -> crate::lamellae::collective::CollectiveAllReduceIntoBufferOpHandle<T, B> {
        ShmemDistEmuCollectiveAllReduceIntoBufferFuture {
            alloc: self.clone(),
            op,
            index,
            len,
            result: dst,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }

    fn reduce_all_in_place<T: crate::Remote, B: crate::AsLamellarBuffer<T>>(
        &self, // TODO: This should probably take a multiple reference to self.
        scheduler: &std::sync::Arc<crate::scheduler::Scheduler>,
        counters: Option<std::sync::Arc<[std::sync::Arc<crate::active_messaging::AMCounters>]>>,
        src_and_dst: crate::LamellarBuffer<T, B>,
        op: crate::lamellae::collective::ReduceOp,
    ) -> crate::lamellae::collective::CollectiveAllReduceInPlaceOpHandle<T, B> {
        ShmemDistEmuCollectiveAllReduceInPlaceFuture {
            alloc: self.clone(),
            op,
            result: src_and_dst,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            phantom: std::marker::PhantomData,
        }
        .into()
    }
}

impl CommAllocCollectiveReduce for ShmemDistEmuAlloc {
    fn reduce<T: crate::Remote>(
        &self,
        scheduler: &std::sync::Arc<crate::scheduler::Scheduler>,
        counters: Option<std::sync::Arc<[std::sync::Arc<crate::active_messaging::AMCounters>]>>,
        op: crate::lamellae::collective::ReduceOp,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> crate::lamellae::collective::CollectiveReduceOpHandle<T> {
        let target = if root_pe != self.my_alloc_pe {
            RootOrBuffer::NotRoot(root_pe)
        } else {
            RootOrBuffer::Root((0..len).map(|_| unsafe { std::mem::zeroed() }).collect())
        };
        ShmemDistEmuCollectiveReduceFuture {
            alloc: self.clone(),
            index,
            len,
            op,
            target,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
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
        root_or_buffer: crate::lamellae::collective::RootOrLamellarBuffer<T, B>,
    ) -> crate::lamellae::collective::CollectiveReduceIntoBufferOpHandle<T, B> {
        ShmemDistEmuCollectiveReduceIntoBufferFuture {
            alloc: self.clone(),
            index,
            len,
            op,
            target: root_or_buffer,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }
}

impl CommAllocCollectiveBroadcast for ShmemDistEmuAlloc {
    fn broadcast<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_pe: BroadcastInput,
        len: usize,
    ) -> CollectiveBroadcastOpHandle<T> {
        let target = match src_or_pe {
            BroadcastInput::Root(index) => RootSrcOrBuffer::Root(index),
            BroadcastInput::NotRoot(root) => RootSrcOrBuffer::NotRoot(
                (0..len).map(|_| unsafe { std::mem::zeroed() }).collect(),
                root,
            ),
        };
        ShmemDistEmuCollectiveBroadcastFuture {
            alloc: self.clone(),
            target,
            len,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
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
        ShmemDistEmuCollectiveBroadcastIntoBufferFuture {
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

impl CommAllocCollectiveGather for ShmemDistEmuAlloc {
    fn gather<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveGatherOpHandle<T> {
        let target = if root_pe != self.my_alloc_pe {
            RootOrBuffer::NotRoot(root_pe)
        } else {
            RootOrBuffer::Root(
                (0..len * self.num_pes())
                    .map(|_| unsafe { std::mem::zeroed() })
                    .collect(),
            )
        };
        ShmemDistEmuCollectiveGatherFuture {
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
        ShmemDistEmuCollectiveGatherIntoBufferFuture {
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

impl CommAllocCollectiveAllGather for ShmemDistEmuAlloc {
    fn gather_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllGatherOpHandle<T> {
        ShmemDistEmuCollectiveAllGatherFuture {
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
        ShmemDistEmuCollectiveAllGatherIntoBufferFuture {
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

impl CommAllocCollectiveAllToAll for ShmemDistEmuAlloc {
    fn alltoall<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllToAllOpHandle<T> {
        ShmemDistEmuCollectiveAllToAllFuture {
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
        ShmemDistEmuCollectiveAllToAllIntoBufferFuture {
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

impl CommAllocCollectiveScatter for ShmemDistEmuAlloc {
    fn scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterOpHandle<T> {
        ShmemDistEmuCollectiveScatterFuture {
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
        ShmemDistEmuCollectiveScatterIntoBufferFuture {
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

impl CommAllocCollectiveReduceScatter for ShmemDistEmuAlloc {
    fn reduce_scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        ShmemDistEmuCollectiveReduceScatterFuture {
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
        ShmemDistEmuCollectiveReduceScatterIntoBufferFuture {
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
}
