use crate::{
    LamellarTask, Remote,
    active_messaging::AMCounters,
    lamellae::{
        CommAllocAddr, CommAllocAtomic,
        comm::atomic::{
            AtomicCompareExchangeFuture, AtomicCompareExchangeOpHandle, AtomicFetchOpFuture,
            AtomicFetchOpHandle, AtomicOp, AtomicOpFuture, AtomicOpHandle,
        },
        net_atomic_compare_exchange, net_atomic_fetch_op, net_atomic_op,
        shmem_dist_emu_lamellae::fabric::{OneSidedShmemDistEmuAlloc, ShmemDistEmuAlloc},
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
pub(crate) struct ShmemDistEmuAtomicFuture<T> {
    pub(super) op: AtomicOp<T>,
    pub(super) dst: Vec<CommAllocAddr>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: 'static> ShmemDistEmuAtomicFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        for dst in &self.dst {
            net_atomic_op(&self.op, dst);
        }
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
impl<T> PinnedDrop for ShmemDistEmuAtomicFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T> From<ShmemDistEmuAtomicFuture<T>> for AtomicOpHandle<T> {
    fn from(f: ShmemDistEmuAtomicFuture<T>) -> AtomicOpHandle<T> {
        AtomicOpHandle {
            future: AtomicOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: 'static> Future for ShmemDistEmuAtomicFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.exec_op();
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuAtomicFetchFuture<T> {
    pub(super) op: AtomicOp<T>,
    pub(super) dst: CommAllocAddr,
    pub(super) result: MaybeUninit<T>, // written by `net_atomic_fetch_op`; T: Copy so never needs dropping
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemDistEmuAtomicFetchFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        net_atomic_fetch_op(&self.op, &self.dst, self.result.as_mut_ptr());
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> T {
        self.exec_op();
        // SAFETY: `net_atomic_fetch_op` wrote the old value to `result` (or panicked), now or in an earlier poll.
        unsafe { self.result.assume_init() }
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<T> {
        self.exec_op();
        // SAFETY: `net_atomic_fetch_op` wrote the old value to `result` (or panicked), now or in an earlier poll.
        let result = unsafe { self.result.assume_init() };
        let counters = self.counters.clone();
        self.scheduler
            .clone()
            .spawn_task(async move { result }, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for ShmemDistEmuAtomicFetchFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T> From<ShmemDistEmuAtomicFetchFuture<T>> for AtomicFetchOpHandle<T> {
    fn from(f: ShmemDistEmuAtomicFetchFuture<T>) -> AtomicFetchOpHandle<T> {
        AtomicFetchOpHandle {
            future: AtomicFetchOpFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuAtomicFetchFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.exec_op();
        // SAFETY: `result` was written by `net_atomic_fetch_op`: just now, or by the call that set `spawned`.
        Poll::Ready(unsafe { self.result.assume_init() })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct ShmemDistEmuAtomicCompareExchangeFuture<T> {
    pub(super) dst: CommAllocAddr,
    current: T,
    new: T,
    result: Option<Result<T, T>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
}

impl<T: Remote> ShmemDistEmuAtomicCompareExchangeFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.result = Some(net_atomic_compare_exchange(
            self.current,
            self.new,
            &self.dst,
        ));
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
impl<T> PinnedDrop for ShmemDistEmuAtomicCompareExchangeFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
    }
}

impl<T> From<ShmemDistEmuAtomicCompareExchangeFuture<T>> for AtomicCompareExchangeOpHandle<T> {
    fn from(f: ShmemDistEmuAtomicCompareExchangeFuture<T>) -> AtomicCompareExchangeOpHandle<T> {
        AtomicCompareExchangeOpHandle {
            future: AtomicCompareExchangeFuture::ShmemDistEmu(f),
        }
    }
}

impl<T: Remote> Future for ShmemDistEmuAtomicCompareExchangeFuture<T> {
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

impl CommAllocAtomic for ShmemDistEmuAlloc {
    fn atomic_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        // println!("atomic_op called on ShmemDistEmuAlloc for pe: {} {:?}", pe, self);
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.pe_base_offset(pe);
        let remote_dst_addr = remote_dst_base + offset;
        ShmemDistEmuAtomicFuture {
            op,
            dst: vec![CommAllocAddr(remote_dst_addr)],
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn atomic_op_blocking<T: Remote + 'static>(
        &self,
        _scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.pe_base_offset(pe);
        let remote_dst_addr = remote_dst_base + offset;
        net_atomic_op(&op, &CommAllocAddr(remote_dst_addr));
    }
    fn atomic_op_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, pe: usize, offset: usize) {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.pe_base_offset(pe);
        let remote_dst_addr = remote_dst_base + offset;
        net_atomic_op(&op, &CommAllocAddr(remote_dst_addr));
    }
    fn atomic_op_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_addrs: Vec<CommAllocAddr> = (0..self.num_pes())
            .map(|pe| {
                let remote_dst_base = self.pe_base_offset_rel(pe);
                CommAllocAddr(remote_dst_base + offset)
            })
            .collect();
        ShmemDistEmuAtomicFuture {
            op,
            dst: remote_dst_addrs,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn atomic_op_all_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, offset: usize) {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        for pe in 0..self.num_pes() {
            let remote_dst_base = self.pe_base_offset_rel(pe);
            let remote_dst_addr = remote_dst_base + offset;
            net_atomic_op(&op, &CommAllocAddr(remote_dst_addr));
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
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.pe_base_offset(pe);
        let remote_dst_addr = remote_dst_base + offset;
        ShmemDistEmuAtomicFetchFuture {
            op,
            dst: CommAllocAddr(remote_dst_addr),
            result: MaybeUninit::uninit(),
            spawned: false,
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
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.pe_base_offset(pe);
        let remote_dst_addr = remote_dst_base + offset;
        let mut result = MaybeUninit::<T>::uninit();
        net_atomic_fetch_op(&op, &CommAllocAddr(remote_dst_addr), result.as_mut_ptr());
        // SAFETY: `net_atomic_fetch_op` writes the old value to `result` (or panics).
        unsafe { result.assume_init() }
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
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.pe_base_offset(pe);
        let remote_dst_addr = remote_dst_base + offset;
        ShmemDistEmuAtomicCompareExchangeFuture {
            dst: CommAllocAddr(remote_dst_addr),
            current,
            new,
            result: None,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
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
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.pe_base_offset(pe);
        let remote_dst_addr = remote_dst_base + offset;
        net_atomic_compare_exchange(current, new, &CommAllocAddr(remote_dst_addr))
    }
}

impl CommAllocAtomic for OneSidedShmemDistEmuAlloc {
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
            "atomic op called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.start();
        let remote_dst_addr = remote_dst_base + offset;
        ShmemDistEmuAtomicFuture {
            op,
            dst: vec![CommAllocAddr(remote_dst_addr)],
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
    fn atomic_op_blocking<T: Remote + 'static>(
        &self,
        _scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) {
        assert_eq!(
            pe, self.remote_pe,
            "atomic op called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.start();
        let remote_dst_addr = remote_dst_base + offset;
        net_atomic_op(&op, &CommAllocAddr(remote_dst_addr));
    }
    fn atomic_op_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, pe: usize, offset: usize) {
        assert_eq!(
            pe, self.remote_pe,
            "atomic op called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.start();
        let remote_dst_addr = remote_dst_base + offset;
        net_atomic_op(&op, &CommAllocAddr(remote_dst_addr));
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
        self.atomic_op_unmanaged(op, self.remote_pe, offset)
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
            "atomic fetch op called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.start();
        let remote_dst_addr = remote_dst_base + offset;
        ShmemDistEmuAtomicFetchFuture {
            op,
            dst: CommAllocAddr(remote_dst_addr),
            result: MaybeUninit::uninit(),
            spawned: false,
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
            "blocking atomic fetch op called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_base = self.start();
        let remote_dst_addr = remote_dst_base + offset;
        let mut result = MaybeUninit::<T>::uninit();
        net_atomic_fetch_op(&op, &CommAllocAddr(remote_dst_addr), result.as_mut_ptr());
        // SAFETY: `net_atomic_fetch_op` writes the old value to `result` (or panics).
        unsafe { result.assume_init() }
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
            "atomic compare exchange called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_addr = self.start() + offset;
        ShmemDistEmuAtomicCompareExchangeFuture {
            dst: CommAllocAddr(remote_dst_addr),
            current,
            new,
            result: None,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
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
            "blocking atomic compare exchange called on OneSidedShmemDistEmuAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_dst_addr = self.start() + offset;
        net_atomic_compare_exchange(current, new, &CommAllocAddr(remote_dst_addr))
    }
}
