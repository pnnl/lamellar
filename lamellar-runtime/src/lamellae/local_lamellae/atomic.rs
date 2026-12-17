use crate::{
    LamellarTask, Remote,
    active_messaging::AMCounters,
    lamellae::{
        CommAllocAtomic,
        comm::atomic::{
            AtomicCompareExchangeFuture, AtomicCompareExchangeOpHandle, AtomicFetchOpFuture,
            AtomicFetchOpHandle, AtomicOp, AtomicOpFuture, AtomicOpHandle,
        },
        local_lamellae::comm::LocalAlloc,
        net_atomic_compare_exchange, net_atomic_fetch_op, net_atomic_op,
    },
    warnings::RuntimeWarning,
};

use super::Scheduler;

use pin_project::{pin_project, pinned_drop};
use std::{
    future::Future,
    mem::MaybeUninit,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

#[pin_project(PinnedDrop)]
pub(crate) struct LocalAtomicFuture<T> {
    alloc: Arc<LocalAlloc>,
    offset: usize,
    pub(super) op: AtomicOp<T>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: 'static> LocalAtomicFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let dst = self.alloc.atomic_addr::<T>(self.offset);
        net_atomic_op(&self.op, &dst);
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        self.exec_op();
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.spawn_task(async {}, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LocalAtomicFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T> From<LocalAtomicFuture<T>> for AtomicOpHandle<T> {
    fn from(f: LocalAtomicFuture<T>) -> AtomicOpHandle<T> {
        AtomicOpHandle {
            future: AtomicOpFuture::Local(f),
        }
    }
}

impl<T: 'static> Future for LocalAtomicFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LocalAtomicFetchFuture<T> {
    alloc: Arc<LocalAlloc>,
    offset: usize,
    pub(super) op: AtomicOp<T>,
    pub(super) result: MaybeUninit<T>, // written by `net_atomic_fetch_op`; T: Copy so never needs dropping
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> LocalAtomicFetchFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let dst = self.alloc.atomic_addr::<T>(self.offset);
        net_atomic_fetch_op(&self.op, &dst, self.result.as_mut_ptr());

        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> T {
        self.exec_op();
        // SAFETY: `exec_op` ran `net_atomic_fetch_op`, which writes the old value to `result` (or panics).
        unsafe { self.result.assume_init() }
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<T> {
        self.exec_op();
        // SAFETY: as in `block`.
        let result = unsafe { self.result.assume_init() };
        let counters = self.counters.clone();
        self.scheduler
            .clone()
            .spawn_task(async move { result }, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LocalAtomicFetchFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T> From<LocalAtomicFetchFuture<T>> for AtomicFetchOpHandle<T> {
    fn from(f: LocalAtomicFetchFuture<T>) -> AtomicFetchOpHandle<T> {
        AtomicFetchOpHandle {
            future: AtomicFetchOpFuture::Local(f),
        }
    }
}

impl<T: Remote> Future for LocalAtomicFetchFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        // SAFETY: `result` was written by `exec_op`: just now, or by the call that set `spawned`.
        Poll::Ready(unsafe { self.result.assume_init() })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LocalAtomicCompareExchangeFuture<T> {
    alloc: Arc<LocalAlloc>,
    offset: usize,
    current: T,
    new: T,
    result: Option<Result<T, T>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> LocalAtomicCompareExchangeFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let dst = self.alloc.atomic_addr::<T>(self.offset);
        self.result = Some(net_atomic_compare_exchange(self.current, self.new, &dst));
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Result<T, T> {
        self.exec_op();
        self.result
            .take()
            .expect("compare_exchange result should be set")
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Result<T, T>> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(
            async move {
                self.result
                    .take()
                    .expect("compare_exchange result should be set")
            },
            counters,
        )
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LocalAtomicCompareExchangeFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T> From<LocalAtomicCompareExchangeFuture<T>> for AtomicCompareExchangeOpHandle<T> {
    fn from(f: LocalAtomicCompareExchangeFuture<T>) -> AtomicCompareExchangeOpHandle<T> {
        AtomicCompareExchangeOpHandle {
            future: AtomicCompareExchangeFuture::Local(f),
        }
    }
}

impl<T: Remote> Future for LocalAtomicCompareExchangeFuture<T> {
    type Output = Result<T, T>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        Poll::Ready(
            self.result
                .take()
                .expect("compare_exchange result should be set"),
        )
    }
}

impl CommAllocAtomic for Arc<LocalAlloc> {
    fn atomic_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        _pe: usize,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        LocalAtomicFuture {
            alloc: self.clone(),
            offset,
            op,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }
    fn atomic_op_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        _pe: usize,
        offset: usize,
    ) {
        let dst = self.atomic_addr::<T>(offset);
        net_atomic_op(&op, &dst);
    }
    fn atomic_op_unmanaged<T: Remote>(&self, op: AtomicOp<T>, _pe: usize, offset: usize) {
        let dst = self.atomic_addr::<T>(offset);
        net_atomic_op(&op, &dst);
    }
    fn atomic_op_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        LocalAtomicFuture {
            alloc: self.clone(),
            offset,
            op,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }
    fn atomic_op_all_unmanaged<T: Remote>(&self, op: AtomicOp<T>, offset: usize) {
        let dst = self.atomic_addr::<T>(offset);
        net_atomic_op(&op, &dst);
    }
    fn atomic_fetch_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        _pe: usize,
        offset: usize,
    ) -> AtomicFetchOpHandle<T> {
        LocalAtomicFetchFuture {
            alloc: self.clone(),
            offset,
            op,
            result: MaybeUninit::uninit(),
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }
    fn atomic_fetch_op_blocking<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        _pe: usize,
        offset: usize,
    ) -> T {
        let dst = self.atomic_addr::<T>(offset);
        let mut result = MaybeUninit::<T>::uninit();
        net_atomic_fetch_op(&op, &dst, result.as_mut_ptr());
        // SAFETY: `net_atomic_fetch_op` writes the old value to `result` (or panics).
        unsafe { result.assume_init() }
    }
    fn atomic_compare_exchange<T: Remote + PartialEq>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        current: T,
        new: T,
        _pe: usize,
        offset: usize,
    ) -> AtomicCompareExchangeOpHandle<T> {
        LocalAtomicCompareExchangeFuture {
            alloc: self.clone(),
            offset,
            current,
            new,
            result: None,
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
        }
        .into()
    }
    fn atomic_compare_exchange_blocking<T: Remote + PartialEq>(
        &self,
        _scheduler: &Arc<Scheduler>,
        current: T,
        new: T,
        _pe: usize,
        offset: usize,
    ) -> Result<T, T> {
        let dst = self.atomic_addr::<T>(offset);
        net_atomic_compare_exchange(current, new, &dst)
    }
}
