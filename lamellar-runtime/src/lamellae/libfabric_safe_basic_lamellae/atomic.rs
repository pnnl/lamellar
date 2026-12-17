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
    fabric::{LibfabricSafeBasicAlloc, OneSidedLibfabricSafeBasicAlloc},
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
pub(crate) struct LibfabricSafeBasicAtomicFuture<T> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(super) remote_pes: Vec<usize>,
    pub(crate) offset: usize,
    pub(super) op: AtomicOp<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) wait_cnt: Option<usize>,
}

impl<T: Send + 'static> LibfabricSafeBasicAtomicFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!(
            "performing atomic op: {:?} offset: {:?} ",
            self.op, self.offset
        );
        for pe in &self.remote_pes {
            LibfabricSafeBasicAlloc::atomic_op_inner(
                &self.alloc,
                *pe,
                self.offset,
                &self.op,
                false,
            )
            .unwrap();
        }
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.wait_all().unwrap();
        })
    }
    pub(crate) fn spawn(self) -> LamellarTask<()> {
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LibfabricSafeBasicAtomicFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T> From<LibfabricSafeBasicAtomicFuture<T>> for AtomicOpHandle<T> {
    fn from(f: LibfabricSafeBasicAtomicFuture<T>) -> AtomicOpHandle<T> {
        AtomicOpHandle {
            future: AtomicOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Send + 'static> Future for LibfabricSafeBasicAtomicFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut wait_cnt = self.wait_cnt;
        self.alloc.ofi.try_wait(&mut wait_cnt);
        self.wait_cnt = wait_cnt;
        if self.wait_cnt.is_some() {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicAtomicFetchFuture<T> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(super) remote_pe: usize,
    pub(crate) offset: usize,
    pub(super) op: AtomicOp<T>,
    pub(crate) result: Box<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) wait_cnt: Option<usize>,
    /// LF-BASICDROP1: `block` or `poll` saw this op complete, so `Drop` need not wait for it
    pub(crate) completed: bool,
}

impl<T: Remote> LibfabricSafeBasicAtomicFetchFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let result_ptr = std::ptr::from_mut::<T>(self.result.as_mut());
        trace!(
            "performing atomic op: {:?} offset: {:?} result ptr: {:?} ",
            self.op, self.offset, result_ptr
        );
        LibfabricSafeBasicAlloc::atomic_fetch_op_inner(
            &self.alloc,
            self.remote_pe,
            self.offset,
            &self.op,
            std::slice::from_mut(self.result.as_mut()),
            false,
        )
        .unwrap();
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> T {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.wait_all().unwrap();
            self.completed = true;
            *self.result
        })
    }

    pub(crate) fn spawn(self) -> LamellarTask<T> {
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LibfabricSafeBasicAtomicFetchFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        // LF-BASICDROP1: dropped in flight (a `select!`, a timeout, an aborted task), the provider may still write
        // `result`, freed right after this returns. Wait for it: this backend has no per-op completion to park the
        // boxes on, and the wait is for this PE's one-sided ops only (the tx/rx counters), which complete without any
        // other PE posting anything, so it cannot deadlock. Not reached after `block`, or a `Ready` poll.
        if self.spawned && !self.completed {
            let _ = self.alloc.ofi.wait_all();
        }
    }
}

impl<T> From<LibfabricSafeBasicAtomicFetchFuture<T>> for AtomicFetchOpHandle<T> {
    fn from(f: LibfabricSafeBasicAtomicFetchFuture<T>) -> AtomicFetchOpHandle<T> {
        AtomicFetchOpHandle {
            future: AtomicFetchOpFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote> Future for LibfabricSafeBasicAtomicFetchFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut wait_cnt = self.wait_cnt;
        self.alloc.ofi.try_wait(&mut wait_cnt);
        self.wait_cnt = wait_cnt;
        if self.wait_cnt.is_some() {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        self.completed = true;
        Poll::Ready(*self.result)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricSafeBasicAtomicCompareExchangeFuture<T> {
    pub(crate) alloc: LibfabricSafeBasicAlloc,
    pub(super) remote_pe: usize,
    pub(crate) offset: usize,
    current: Pin<Box<T>>,
    new: Pin<Box<T>>,
    pub(crate) result: Box<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) wait_cnt: Option<usize>,
    /// LF-BASICDROP1: `block` or `poll` saw this op complete, so `Drop` need not wait for it
    pub(crate) completed: bool,
}

impl<T: Remote + PartialEq> LibfabricSafeBasicAtomicCompareExchangeFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        LibfabricSafeBasicAlloc::atomic_compare_exchange_op_inner(
            &self.alloc,
            self.remote_pe,
            self.offset,
            std::ptr::from_ref::<T>(self.current.as_ref().get_ref()),
            std::ptr::from_ref::<T>(self.new.as_ref().get_ref()),
            std::slice::from_mut(self.result.as_mut()),
            false,
        )
        .unwrap();
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Result<T, T> {
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.exec_op();
            self.alloc.ofi.wait_all().unwrap();
            self.completed = true;
            compare_exchange_result(*self.result, *self.current)
        })
    }

    pub(crate) fn spawn(self) -> LamellarTask<Result<T, T>> {
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LibfabricSafeBasicAtomicCompareExchangeFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        // LF-BASICDROP1: dropped in flight (a `select!`, a timeout, an aborted task), the provider may still write
        // `current`, `new` and `result`, freed right after this returns. Wait for it: this backend has no per-op completion to park the
        // boxes on, and the wait is for this PE's one-sided ops only (the tx/rx counters), which complete without any
        // other PE posting anything, so it cannot deadlock. Not reached after `block`, or a `Ready` poll.
        if self.spawned && !self.completed {
            let _ = self.alloc.ofi.wait_all();
        }
    }
}

impl<T> From<LibfabricSafeBasicAtomicCompareExchangeFuture<T>>
    for AtomicCompareExchangeOpHandle<T>
{
    fn from(
        f: LibfabricSafeBasicAtomicCompareExchangeFuture<T>,
    ) -> AtomicCompareExchangeOpHandle<T> {
        AtomicCompareExchangeOpHandle {
            future: AtomicCompareExchangeFuture::LibfabricSafeBasic(f),
        }
    }
}

impl<T: Remote + PartialEq> Future for LibfabricSafeBasicAtomicCompareExchangeFuture<T> {
    type Output = Result<T, T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        let mut wait_cnt = self.wait_cnt;
        self.alloc.ofi.try_wait(&mut wait_cnt);
        self.wait_cnt = wait_cnt;
        if self.wait_cnt.is_some() {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }

        self.completed = true;
        Poll::Ready(compare_exchange_result(*self.result, *self.current))
    }
}

impl CommAllocAtomic for LibfabricSafeBasicAlloc {
    fn atomic_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        LibfabricSafeBasicAtomicFuture {
            alloc: self.clone(),
            remote_pes: vec![pe],
            offset,
            op,
            spawned: false,
            wait_cnt: None,
            scheduler: scheduler.clone(),
            counters,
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
        LibfabricSafeBasicAlloc::atomic_op_inner(self, pe, offset, &op, true).unwrap();
    }
    fn atomic_op_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, pe: usize, offset: usize) {
        LibfabricSafeBasicAlloc::atomic_op_inner(self, pe, offset, &op, false).unwrap();
    }
    fn atomic_op_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        LibfabricSafeBasicAtomicFuture {
            alloc: self.clone(),
            remote_pes: self.all_pes(),
            offset,
            op,
            spawned: false,
            wait_cnt: None,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn atomic_op_all_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, offset: usize) {
        for pe in self.all_pes() {
            LibfabricSafeBasicAlloc::atomic_op_inner(self, pe, offset, &op, false).unwrap();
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
        LibfabricSafeBasicAtomicFetchFuture {
            alloc: self.clone(),
            remote_pe: pe,
            offset,
            op: op,
            result: Box::new(unsafe { std::mem::zeroed() }),
            spawned: false,
            wait_cnt: None,
            completed: false,
            scheduler: scheduler.clone(),
            counters,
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
        let mut_result_slice = std::slice::from_mut(&mut result);
        LibfabricSafeBasicAlloc::atomic_fetch_op_inner(
            self,
            pe,
            offset,
            &op,
            mut_result_slice,
            true,
        )
        .unwrap();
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
        LibfabricSafeBasicAtomicCompareExchangeFuture {
            alloc: self.clone(),
            remote_pe: pe,
            offset,
            current: Box::pin(current),
            new: Box::pin(new),
            result: Box::new(unsafe { std::mem::zeroed() }),
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            wait_cnt: None,
            completed: false,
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
        let mut result: T = unsafe { std::mem::zeroed() };
        LibfabricSafeBasicAlloc::atomic_compare_exchange_op_inner(
            self,
            pe,
            offset,
            &raw const current,
            &raw const new,
            std::slice::from_mut(&mut result),
            true,
        )
        .unwrap();
        compare_exchange_result(result, current)
    }
}

impl CommAllocAtomic for OneSidedLibfabricSafeBasicAlloc {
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
            "atomic op called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricSafeBasicAtomicFuture {
            alloc: self.alloc.clone(),
            remote_pes: vec![pe],
            offset,
            op,
            spawned: false,
            wait_cnt: None,
            scheduler: scheduler.clone(),
            counters,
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
            "atomic op called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricSafeBasicAlloc::atomic_op_inner(&self.alloc, pe, offset, &op, true).unwrap();
    }

    fn atomic_op_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, pe: usize, offset: usize) {
        assert_eq!(
            pe, self.remote_pe,
            "atomic op called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricSafeBasicAlloc::atomic_op_inner(&self.alloc, pe, offset, &op, false).unwrap();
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
            "atomic fetch op called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricSafeBasicAtomicFetchFuture {
            alloc: self.alloc.clone(),
            remote_pe: pe,
            offset,
            op: op,
            result: Box::new(unsafe { std::mem::zeroed() }),
            spawned: false,
            wait_cnt: None,
            completed: false,
            scheduler: scheduler.clone(),
            counters,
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
            "blocking atomic fetch op called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut result: T = unsafe { std::mem::zeroed() };
        let mut_result_slice = std::slice::from_mut(&mut result);
        LibfabricSafeBasicAlloc::atomic_fetch_op_inner(
            &self.alloc,
            pe,
            offset,
            &op,
            mut_result_slice,
            true,
        )
        .unwrap();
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
            "atomic compare exchange called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricSafeBasicAtomicCompareExchangeFuture {
            alloc: self.alloc.clone(),
            remote_pe: pe,
            offset,
            current: Box::pin(current),
            new: Box::pin(new),
            result: Box::new(unsafe { std::mem::zeroed() }),
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            wait_cnt: None,
            completed: false,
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
            "blocking atomic compare exchange called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut result: T = unsafe { std::mem::zeroed() };
        LibfabricSafeBasicAlloc::atomic_compare_exchange_op_inner(
            &self.alloc,
            pe,
            offset,
            &raw const current,
            &raw const new,
            std::slice::from_mut(&mut result),
            true,
        )
        .unwrap();
        compare_exchange_result(result, current)
    }
}
