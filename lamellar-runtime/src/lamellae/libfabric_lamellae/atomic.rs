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
    fabric::{LibfabricAlloc, OneSidedLibfabricAlloc, Ticket, wait_tickets},
    rdma::{ProviderBuf, poll_all, report_drop_error, wait_in_flight},
};

use pin_project::{pin_project, pinned_drop};
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use tracing::trace;

// LF-ATOMOP1: what each posted pointer points into, and why it is still valid when the provider reads or writes it.
// The ticketed (future) paths below post without FI_INJECT, so the provider may use these buffers at any time until
// the op's completion is read from the CQ:
// - the operand of every op (non-fetch, fetch, and the `Read` placeholder): `op.src()`, inside the `Pin<Box<T>>` of the
//   future's `AtomicOp` (see the comment on `AtomicOp`);
// - a fetch's `result`, and a compare-exchange's `current`, `new` and `result`: boxes owned by the future;
// - the `fi_ioc`/`fi_rma_ioc`/`fi_msg_atomic` descriptors: stack temporaries of the `*_ticketed` call, which the
//   provider reads only during the post (rxm and cxi copy the operand out of them, or into a command, before
//   returning).
// `block()` moves the future into the `block_in_place` closure after posting, and these futures are `Unpin`, so an
// awaiting owner can move one between polls. A move copies only the box pointers; the buffers stay where they were
// posted. They are freed with the future, which is after completion: `block`/`poll` return only once every ticket is
// done, and `Drop` waits for the tickets first (`wait_in_flight`, LF-COLLDROP1). T-10: if that wait has to end before
// the op is settled (a dead peer), these buffers are leaked instead (`ProviderBuf`).
// The blocking and unmanaged paths (`*_inner`) post from stack temporaries, which is sound because a non-fetch op uses
// `fi_inject_atomic` (copied at post) and a blocking fetch or compare-exchange waits for completion before returning.

const ATOMIC: &str = "a libfabric atomic";
const DROP_ATOMIC: &str = "dropping a libfabric atomic that is still in flight";

fn compare_exchange_result<T: PartialEq>(old: T, current: T) -> Result<T, T> {
    if old == current { Ok(old) } else { Err(old) }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricAtomicFuture<T> {
    pub(crate) alloc: LibfabricAlloc,
    pub(super) remote_pes: Vec<usize>,
    pub(crate) offset: usize,
    pub(super) op: ProviderBuf<AtomicOp<T>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) tickets: Vec<Arc<Ticket>>,
}

impl<T: Send + 'static> LibfabricAtomicFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!(
            "performing atomic op: {:?} offset: {:?} ",
            self.op, self.offset
        );
        let mut tickets = Vec::with_capacity(self.remote_pes.len());
        for pe in &self.remote_pes {
            tickets.push(LibfabricAlloc::atomic_op_ticketed(
                &self.alloc,
                *pe,
                self.offset,
                &self.op,
            ));
        }
        self.tickets = tickets;
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        self.exec_op();
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            if let Err(e) = wait_tickets(&self.tickets, &self.alloc.ofi, ATOMIC) {
                // T-10: the provider may still read the operand
                if e.in_flight() {
                    self.op.leak();
                    self.tickets.clear();
                }
                panic!("{}", e.message(ATOMIC));
            }
        })
    }
    pub(crate) fn spawn(self) -> LamellarTask<()> {
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LibfabricAtomicFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if !*this.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        // LF-COLLDROP1: dropped while the atomic is in flight (a `select!`, a timeout, an aborted task), the provider may
        // still read its operand, freed right after this returns. Wait for it as the put/get futures do
        // (`wait_in_flight`): a one-sided operation completes without the other PEs posting anything. T-10: a wait
        // that ends with the op still in flight leaks the operand.
        if let Err(e) = wait_in_flight(this.tickets, &this.alloc.ofi, DROP_ATOMIC) {
            if e.in_flight() {
                this.op.leak();
            }
            report_drop_error(e, DROP_ATOMIC);
        }
    }
}

impl<T> From<LibfabricAtomicFuture<T>> for AtomicOpHandle<T> {
    fn from(f: LibfabricAtomicFuture<T>) -> AtomicOpHandle<T> {
        AtomicOpHandle {
            future: AtomicOpFuture::Libfabric(f),
        }
    }
}

impl<T: Send + 'static> Future for LibfabricAtomicFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        poll_all(&self.tickets, cx, ATOMIC)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricAtomicFetchFuture<T> {
    pub(crate) alloc: LibfabricAlloc,
    pub(super) remote_pe: usize,
    pub(crate) offset: usize,
    pub(super) op: ProviderBuf<AtomicOp<T>>,
    pub(crate) result: ProviderBuf<Box<T>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) ticket: Option<Arc<Ticket>>,
}

impl<T: Remote> LibfabricAtomicFetchFuture<T> {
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
        self.ticket = Some(LibfabricAlloc::atomic_fetch_op_ticketed(
            &self.alloc,
            self.remote_pe,
            self.offset,
            &self.op,
            std::slice::from_mut(self.result.as_mut()),
        ));
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> T {
        self.exec_op();
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            if let Err(e) = wait_tickets(self.ticket.as_slice(), &self.alloc.ofi, ATOMIC) {
                // T-10: the provider may still read the operand and write the result
                if e.in_flight() {
                    self.op.leak();
                    self.result.leak();
                    let _ = self.ticket.take(); // so that `Drop` does not wait again
                }
                panic!("{}", e.message(ATOMIC));
            }
            **self.result
        })
    }

    pub(crate) fn spawn(self) -> LamellarTask<T> {
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LibfabricAtomicFetchFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if !*this.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        // LF-COLLDROP1: dropped while the atomic is in flight (a `select!`, a timeout, an aborted task), the provider may
        // still read its operand and `result`, freed right after this returns. Wait for it as the put/get futures do
        // (`wait_in_flight`): a one-sided operation completes without the other PEs posting anything. T-10: a wait
        // that ends with the op still in flight leaks them.
        if let Err(e) = wait_in_flight(this.ticket.as_slice(), &this.alloc.ofi, DROP_ATOMIC) {
            if e.in_flight() {
                this.op.leak();
                this.result.leak();
            }
            report_drop_error(e, DROP_ATOMIC);
        }
    }
}

impl<T> From<LibfabricAtomicFetchFuture<T>> for AtomicFetchOpHandle<T> {
    fn from(f: LibfabricAtomicFetchFuture<T>) -> AtomicFetchOpHandle<T> {
        AtomicFetchOpHandle {
            future: AtomicFetchOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricAtomicFetchFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        if poll_all(self.ticket.as_slice(), cx, ATOMIC).is_pending() {
            return Poll::Pending;
        }
        Poll::Ready(**self.result)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricAtomicCompareExchangeFuture<T> {
    pub(crate) alloc: LibfabricAlloc,
    pub(super) remote_pe: usize,
    pub(crate) offset: usize,
    current: ProviderBuf<Pin<Box<T>>>,
    new: ProviderBuf<Pin<Box<T>>>,
    pub(crate) result: ProviderBuf<Box<T>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) ticket: Option<Arc<Ticket>>,
}
impl<T: Remote + PartialEq> LibfabricAtomicCompareExchangeFuture<T> {
    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.ticket = Some(LibfabricAlloc::atomic_compare_exchange_op_ticketed(
            &self.alloc,
            self.remote_pe,
            self.offset,
            std::ptr::from_ref::<T>(self.current.as_ref().get_ref()),
            std::ptr::from_ref::<T>(self.new.as_ref().get_ref()),
            std::slice::from_mut(self.result.as_mut()),
        ));
        self.spawned = true;
    }

    pub(crate) fn block(mut self) -> Result<T, T> {
        self.exec_op();
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            if let Err(e) = wait_tickets(self.ticket.as_slice(), &self.alloc.ofi, ATOMIC) {
                // T-10: the provider may still read `current` and `new` and write the result
                if e.in_flight() {
                    self.current.leak();
                    self.new.leak();
                    self.result.leak();
                    let _ = self.ticket.take(); // so that `Drop` does not wait again
                }
                panic!("{}", e.message(ATOMIC));
            }
            compare_exchange_result(**self.result, **self.current)
        })
    }

    pub(crate) fn spawn(self) -> LamellarTask<Result<T, T>> {
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LibfabricAtomicCompareExchangeFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if !*this.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        // LF-COLLDROP1: dropped while the atomic is in flight (a `select!`, a timeout, an aborted task), the provider may
        // still read its `current`, `new` and `result`, freed right after this returns. Wait for it as the put/get futures do
        // (`wait_in_flight`): a one-sided operation completes without the other PEs posting anything. T-10: a wait
        // that ends with the op still in flight leaks them.
        if let Err(e) = wait_in_flight(this.ticket.as_slice(), &this.alloc.ofi, DROP_ATOMIC) {
            if e.in_flight() {
                this.current.leak();
                this.new.leak();
                this.result.leak();
            }
            report_drop_error(e, DROP_ATOMIC);
        }
    }
}

impl<T> From<LibfabricAtomicCompareExchangeFuture<T>> for AtomicCompareExchangeOpHandle<T> {
    fn from(f: LibfabricAtomicCompareExchangeFuture<T>) -> AtomicCompareExchangeOpHandle<T> {
        AtomicCompareExchangeOpHandle {
            future: AtomicCompareExchangeFuture::Libfabric(f),
        }
    }
}

impl<T: Remote + PartialEq> Future for LibfabricAtomicCompareExchangeFuture<T> {
    type Output = Result<T, T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        if poll_all(self.ticket.as_slice(), cx, ATOMIC).is_pending() {
            return Poll::Pending;
        }
        Poll::Ready(compare_exchange_result(**self.result, **self.current))
    }
}

impl CommAllocAtomic for LibfabricAlloc {
    fn atomic_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        LibfabricAtomicFuture {
            alloc: self.clone(),
            remote_pes: vec![pe],
            offset,
            op: ProviderBuf::new(op),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            tickets: Vec::new(),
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
        LibfabricAlloc::atomic_op_inner(self, pe, offset, &op, true);
    }
    fn atomic_op_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, pe: usize, offset: usize) {
        LibfabricAlloc::atomic_op_inner(self, pe, offset, &op, false);
    }
    fn atomic_op_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        LibfabricAtomicFuture {
            alloc: self.clone(),
            remote_pes: self.all_pes(),
            offset,
            op: ProviderBuf::new(op),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            tickets: Vec::new(),
        }
        .into()
    }
    fn atomic_op_all_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, offset: usize) {
        for pe in self.all_pes() {
            LibfabricAlloc::atomic_op_inner(self, pe, offset, &op, false);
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
        LibfabricAtomicFetchFuture {
            alloc: self.clone(),
            remote_pe: pe,
            offset,
            op: ProviderBuf::new(op),
            result: ProviderBuf::new(Box::new(unsafe { std::mem::zeroed() })),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            ticket: None,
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
        LibfabricAlloc::atomic_fetch_op_inner(self, pe, offset, &op, mut_result_slice, true);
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
        LibfabricAtomicCompareExchangeFuture {
            alloc: self.clone(),
            remote_pe: pe,
            offset,
            current: ProviderBuf::new(Box::pin(current)),
            new: ProviderBuf::new(Box::pin(new)),
            result: ProviderBuf::new(Box::new(unsafe { std::mem::zeroed() })),
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            ticket: None,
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
        LibfabricAlloc::atomic_compare_exchange_op_inner(
            self,
            pe,
            offset,
            &raw const current,
            &raw const new,
            std::slice::from_mut(&mut result),
            true,
        );
        compare_exchange_result(result, current)
    }
}

impl CommAllocAtomic for OneSidedLibfabricAlloc {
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
            "atomic op called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricAtomicFuture {
            alloc: self.alloc.clone(),
            remote_pes: vec![pe],
            offset,
            op: ProviderBuf::new(op),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            tickets: Vec::new(),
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
        LibfabricAlloc::atomic_op_inner(&self.alloc, pe, offset, &op, true);
    }

    fn atomic_op_unmanaged<T: Remote + 'static>(&self, op: AtomicOp<T>, pe: usize, offset: usize) {
        assert_eq!(
            pe, self.remote_pe,
            "atomic op called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricAlloc::atomic_op_inner(&self.alloc, pe, offset, &op, false);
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
            "atomic fetch op called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricAtomicFetchFuture {
            alloc: self.alloc.clone(),
            remote_pe: pe,
            offset,
            op: ProviderBuf::new(op),
            result: ProviderBuf::new(Box::new(unsafe { std::mem::zeroed() })),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            ticket: None,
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
            "blocking atomic fetch op called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut result: T = unsafe { std::mem::zeroed() };
        let mut_result_slice = std::slice::from_mut(&mut result);
        LibfabricAlloc::atomic_fetch_op_inner(&self.alloc, pe, offset, &op, mut_result_slice, true);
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
            "atomic compare exchange called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricAtomicCompareExchangeFuture {
            alloc: self.alloc.clone(),
            remote_pe: pe,
            offset,
            current: ProviderBuf::new(Box::pin(current)),
            new: ProviderBuf::new(Box::pin(new)),
            result: ProviderBuf::new(Box::new(unsafe { std::mem::zeroed() })),
            scheduler: scheduler.clone(),
            counters,
            spawned: false,
            ticket: None,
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
            "blocking atomic compare exchange called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut result: T = unsafe { std::mem::zeroed() };
        LibfabricAlloc::atomic_compare_exchange_op_inner(
            &self.alloc,
            pe,
            offset,
            &raw const current,
            &raw const new,
            std::slice::from_mut(&mut result),
            true,
        );
        compare_exchange_result(result, current)
    }
}
