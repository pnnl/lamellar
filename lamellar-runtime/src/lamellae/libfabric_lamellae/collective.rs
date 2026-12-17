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

use super::{
    Scheduler,
    fabric::{LibfabricAlloc, Ticket},
};

use pin_project::{pin_project, pinned_drop};
use std::{
    future::Future,
    mem::{ManuallyDrop, MaybeUninit},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

/// C2: the result of an all-reduce or all-gather that returns a new `Vec`. It is `len` elements of uninitialised
/// storage, the spare capacity of a `Vec::with_capacity(len)` of length 0, which the collective fills. Before, the
/// `Vec` was zero-filled element by element first (`len * num_pes` elements for an all-gather), only for the provider
/// to overwrite every byte. No `T` is read from it, or exposed, before the collective has completed: the provider
/// writes it through the raw pointer of [`Self::slots`], and [`Self::take`] gives the `Vec` its length only after the
/// completion wait. (It is the `Scratch` pattern of the rofi_c backend.)
pub(crate) struct CollResult<T> {
    vec: Vec<T>,
    len: usize,
}

impl<T> CollResult<T> {
    fn new(len: usize) -> Self {
        Self {
            vec: Vec::with_capacity(len),
            len,
        }
    }

    /// The storage the collective writes: exactly `len` uninitialised slots.
    fn slots(&mut self) -> &mut [MaybeUninit<T>] {
        // `with_capacity(len)` holds at least `len` elements
        &mut self.vec.spare_capacity_mut()[..self.len]
    }

    /// The `len` elements the collective wrote, as a `Vec`; an empty `Vec` if they were already taken.
    ///
    /// # Safety
    ///
    /// The collective that writes [`Self::slots`] has completed (a failed one panics in the CQ progress path instead of
    /// completing) and it writes all `len` elements on this PE, each with a valid `T` (an all-reduce writes `len`
    /// reduced elements, an all-gather `len` = `count * num_pes` gathered ones, on every PE).
    unsafe fn take(&mut self) -> Vec<T> {
        // SAFETY: the contract above is `take_filled_vec`'s: `vec` holds `len` elements of capacity (or was taken, and
        // `take_filled_vec` then returns the empty `Vec` left behind), all written by the completed collective.
        unsafe { crate::lamellae::comm::rdma::take_filled_vec(&mut self.vec, self.len) }
    }
}

/// LF-COLLDROP1: whether this future's collective may still be using its buffers.
///
/// Once a collective is posted, the provider reads its source (in `alloc`) and writes its destination (the future's
/// result, target or into-buffer) until the collective's completion entry is read from the CQ. A future can be dropped
/// before that: an awaited one dropped after its first poll (a `select!`, a timeout, a cancelled task), and a blocking
/// one whose wait unwinds from a panic. Freeing the buffers then would let the provider write into freed memory.
///
/// So every future keeps its buffers in `ManuallyDrop` fields and hands them to [`Self::release`] in its `Drop`:
/// - [`Self::Idle`] (never posted, or its completion was observed by `block`/`poll`): they are dropped there.
/// - [`Self::Ticketed`] (posted with a completion ticket: always on the async path, and on the blocking path with
///   `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT=own`): they move, with a clone of `alloc`, into the ticket
///   (`Ticket::park_until_done`). The ticket's `progress()` completion takes them back and queues them for a drop
///   outside the CQ lock (`CommGroup::drain_deferred`, run by the next collective wait, `wait_all` or `quiesce`).
/// - [`Self::Untracked`] (posted on the null context by a blocking wait in the default `fence` mode, where this
///   collective's completion cannot be told apart from any other's): reached only when that wait unwinds (or the post
///   itself panicked), so they are leaked.
///
/// `Drop` never waits for the collective, unlike rofi_c's: a wait there needs the other PEs to post the matching
/// collective, which they may only do after this PE goes on (an active message it sends after the drop), or never
/// (a CQ error being unwound), and a drop can run on the thread that has to make that progress.
///
/// The accounting of C1/C2 is unchanged: a ticketed collective still counts in `coll_cnt_issued`/`coll_cnt_completed`
/// (`TicketCtx::leak_coll`), so `poll_wait_for_collectives`, `quiesce` and `collective_in_flight` see it as before;
/// the blocking `fence` path is still posted on the null context, so its cost is unchanged.
#[derive(Default)]
pub(crate) enum CollInFlight {
    #[default]
    Idle,
    Ticketed(Arc<Ticket>),
    Untracked,
}

impl CollInFlight {
    /// The collective is about to be posted with `ticket` (`None`: the null context). Recorded before the post, so a
    /// post that panics half way errs on the side of keeping the buffers.
    fn issued(&mut self, ticket: Option<&Arc<Ticket>>) {
        *self = match ticket {
            Some(ticket) => Self::Ticketed(ticket.clone()),
            None => Self::Untracked,
        };
    }

    /// The ticket a blocking collective waits with (`OptOfi::wait_blocking_collective`).
    /// - Not posted yet (`posted` false): C1's, `Some` only with `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT=own`; `block` then
    ///   posts with it.
    /// - Already posted by `poll` (OP-REPOST1: a handle polled once and then blocked on): `block` does not post again.
    ///   With `own` it waits for the ticket `poll` posted with; in the default `fence` mode it returns `None`, so the
    ///   wait is the `quiesce` of every blocking collective, which covers this one (a ticketed collective still counts
    ///   in `coll_cnt_issued`) and keeps the fence over earlier puts and gets.
    fn block_ticket(&self, alloc: &LibfabricAlloc, posted: bool) -> Option<Arc<Ticket>> {
        if !posted {
            // C1: the ticket is `Some` only with LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT=own
            return alloc.ofi.blocking_collective_ticket();
        }
        match self {
            Self::Ticketed(ticket) if crate::env_var::libfabric_collective_wait_own() => {
                Some(ticket.clone())
            }
            _ => None,
        }
    }

    /// `block` or `poll` observed the collective's completion: the provider is done with the buffers.
    fn completed(&mut self) {
        *self = Self::Idle;
    }

    /// Disposes of the future's buffers `keep` from its `Drop` (see the type's docs). Never waits.
    fn release<K: Send + 'static>(&mut self, alloc: &LibfabricAlloc, keep: K) {
        match std::mem::take(self) {
            Self::Idle => drop(keep),
            Self::Ticketed(ticket) if ticket.is_done() => drop(keep),
            // the source is in `alloc`, so a clone of it is kept too
            Self::Ticketed(ticket) => ticket.park_until_done(Box::new((alloc.clone(), keep))),
            // leaked: never dropped, so never freed while the provider may still write it
            Self::Untracked => {
                let _leaked = ManuallyDrop::new((alloc.clone(), keep));
            }
        }
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveAllReduceFuture<T: Remote> {
    pub(crate) alloc: LibfabricAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: ManuallyDrop<CollResult<T>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote> LibfabricCollectiveAllReduceFuture<T> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        LibfabricAlloc::allreduce_uninit(
            &self.alloc,
            &self.op,
            src,
            self.result.slots(),
            false,
            ticket,
        );

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Vec<T> {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
            // SAFETY: `wait_blocking_collective` returned, so this collective has completed: with no ticket it waited for
            // every collective issued so far, this one included; with one, this collective's ticket was completed from
            // its own successful CQ entry. An all-reduce writes all `len` result elements.
            unsafe { self.result.take() }
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricCollectiveAllReduceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveAllReduceFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `result` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.result) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote> From<LibfabricCollectiveAllReduceFuture<T>> for CollectiveAllReduceOpHandle<T> {
    fn from(f: LibfabricCollectiveAllReduceFuture<T>) -> CollectiveAllReduceOpHandle<T> {
        CollectiveAllReduceOpHandle {
            future: CollectiveAllReduceOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricCollectiveAllReduceFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        // SAFETY: `poll_wait_for_collectives` was ready, so every collective issued so far, this one included, has
        // completed, and an all-reduce writes all `len` result elements.
        Poll::Ready(unsafe { self.result.take() })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveAllReduceIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: LibfabricAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: ManuallyDrop<LamellarBuffer<T, B>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricCollectiveAllReduceIntoBufferFuture<T, B> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        LibfabricAlloc::allreduce_inner(
            &self.alloc,
            &self.op,
            src,
            self.result.as_mut_slice(),
            false,
            ticket,
        );

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricCollectiveAllReduceIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveAllReduceIntoBufferFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `result` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.result) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LibfabricCollectiveAllReduceIntoBufferFuture<T, B>>
    for CollectiveAllReduceIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricCollectiveAllReduceIntoBufferFuture<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        CollectiveAllReduceIntoBufferOpHandle {
            future: CollectiveAllReduceIntoBufferOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricCollectiveAllReduceIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveAllReduceInPlaceFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: LibfabricAlloc,
    pub(super) op: ReduceOp,
    pub(crate) result: ManuallyDrop<LamellarBuffer<T, B>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
    phantom: std::marker::PhantomData<T>,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricCollectiveAllReduceInPlaceFuture<T, B> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        // println!(
        //     "performing collective reduce op: {:?} in place ",
        //     self.op,
        // );

        LibfabricAlloc::allreduce_inplace_inner::<T>(
            &self.alloc,
            &self.op,
            self.result.as_mut_slice(),
            false,
            ticket,
        );

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricCollectiveAllReduceInPlaceFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveAllReduceInPlaceFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `result` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.result) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LibfabricCollectiveAllReduceInPlaceFuture<T, B>>
    for CollectiveAllReduceInPlaceOpHandle<T, B>
{
    fn from(
        f: LibfabricCollectiveAllReduceInPlaceFuture<T, B>,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        CollectiveAllReduceInPlaceOpHandle {
            future: CollectiveAllReduceInPlaceOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for LibfabricCollectiveAllReduceInPlaceFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveReduceFuture<T: Remote> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(super) op: ReduceOp,
    pub(crate) target: ManuallyDrop<RootOrBuffer<T>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote> LibfabricCollectiveReduceFuture<T> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };

        LibfabricAlloc::reduce_inner(
            &self.alloc,
            &self.op,
            src,
            self.target.as_mut_slice(),
            false,
            ticket,
        );

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
            match &mut *self.target {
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
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricCollectiveReduceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveReduceFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `target` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.target) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote> From<LibfabricCollectiveReduceFuture<T>> for CollectiveReduceOpHandle<T> {
    fn from(f: LibfabricCollectiveReduceFuture<T>) -> CollectiveReduceOpHandle<T> {
        CollectiveReduceOpHandle {
            future: CollectiveReduceOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricCollectiveReduceFuture<T> {
    type Output = Option<Vec<T>>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        match &mut *self.target {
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
pub(crate) struct LibfabricCollectiveReduceIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(super) op: ReduceOp,
    pub(crate) target: ManuallyDrop<RootOrLamellarBuffer<T, B>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricCollectiveReduceIntoBufferFuture<T, B> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };

        LibfabricAlloc::reduce_inner(
            &self.alloc,
            &self.op,
            src,
            self.target.as_mut_slice(),
            false,
            ticket,
        );

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricCollectiveReduceIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveReduceIntoBufferFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `target` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.target) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LibfabricCollectiveReduceIntoBufferFuture<T, B>>
    for CollectiveReduceIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricCollectiveReduceIntoBufferFuture<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        CollectiveReduceIntoBufferOpHandle {
            future: CollectiveReduceIntoBufferOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for LibfabricCollectiveReduceIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveReduceInPlaceFuture<T> {
    pub(crate) alloc: LibfabricAlloc,
    pub(super) op: ReduceOp,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    root_pe: Option<usize>,
    phantom: std::marker::PhantomData<T>,
}

// impl<T: Remote> LibfabricCollectiveReduceInPlaceFuture<T> {
//     fn exec_op(&mut self) {
//         println!(
//             "performing collective reduce op: {:?} in place ",
//             self.op,
//         );

//         LibfabricAlloc::reduce_inplace_inner::<T>(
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
//         self.alloc.ofi.quiesce();
//     }

//     pub(crate) fn spawn(self) -> LamellarTask<()> {
//         self.exec_op();

//         let mut counters = Vec::new();
//         std::mem::swap(&mut counters, &mut self.counters);
//         self.scheduler.clone().spawn_task(self, counters)
//     }
// }

#[pinned_drop]
impl<T> PinnedDrop for LibfabricCollectiveReduceInPlaceFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveReduceInPlaceFuture").print();
        }
    }
}

// TODO: reduce_in_place never wired up for any backend, CollectiveReduceInPlaceOpHandle/Future commented out in comm/collective.rs
// impl<T> From<LibfabricCollectiveReduceInPlaceFuture<T>> for CollectiveReduceInPlaceOpHandle<T> {
//     fn from(f: LibfabricCollectiveReduceInPlaceFuture<T>) -> CollectiveReduceInPlaceOpHandle<T> {
//         CollectiveReduceInPlaceOpHandle {
//             future: CollectiveReduceInPlaceOpFuture::Libfabric(f),
//         }
//     }
// }

impl<T: Remote> Future for LibfabricCollectiveReduceInPlaceFuture<T> {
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

impl CommAllocCollectiveAllReduce for LibfabricAlloc {
    fn reduce_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        op: ReduceOp,
    ) -> CollectiveAllReduceOpHandle<T> {
        LibfabricCollectiveAllReduceFuture {
            alloc: self.clone(),
            op: op,
            index,
            len,
            result: ManuallyDrop::new(CollResult::new(len)),
            spawned: false,
            inflight: CollInFlight::Idle,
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
        LibfabricCollectiveAllReduceIntoBufferFuture {
            alloc: self.clone(),
            op: op,
            index,
            len,
            result: ManuallyDrop::new(dst),
            spawned: false,
            inflight: CollInFlight::Idle,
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
        LibfabricCollectiveAllReduceInPlaceFuture {
            alloc: self.clone(),
            op: op,
            result: ManuallyDrop::new(source_and_dst),
            spawned: false,
            inflight: CollInFlight::Idle,
            scheduler: scheduler.clone(),
            counters,
            phantom: std::marker::PhantomData,
        }
        .into()
    }
}

impl CommAllocCollectiveReduce for LibfabricAlloc {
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
        LibfabricCollectiveReduceFuture {
            alloc: self.clone(),
            index,
            len,
            op: op,
            target: ManuallyDrop::new(target),
            spawned: false,
            inflight: CollInFlight::Idle,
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
        LibfabricCollectiveReduceIntoBufferFuture {
            alloc: self.clone(),
            op: op,
            index,
            len,
            target: ManuallyDrop::new(root_or_buffer),
            spawned: false,
            inflight: CollInFlight::Idle,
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
    //     LibfabricCollectiveReduceInPlaceFuture {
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
pub(crate) struct LibfabricCollectiveAllGatherFuture<T: Remote> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: ManuallyDrop<CollResult<T>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote> LibfabricCollectiveAllGatherFuture<T> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        //println!(
        //     "performing collective gather result ptr: {:?} ",
        //     result_ptr
        // );
        LibfabricAlloc::allgather_uninit(&self.alloc, src, self.result.slots(), false, ticket);

        // println!(
        //     "collective all gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Vec<T> {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
            // SAFETY: `wait_blocking_collective` returned, so this collective has completed: with no ticket it waited for
            // every collective issued so far, this one included; with one, this collective's ticket was completed from
            // its own successful CQ entry. An all-gather writes all `len * num_pes` result elements.
            unsafe { self.result.take() }
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricCollectiveAllGatherFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveAllGatherFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `result` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.result) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote> From<LibfabricCollectiveAllGatherFuture<T>> for CollectiveAllGatherOpHandle<T> {
    fn from(f: LibfabricCollectiveAllGatherFuture<T>) -> CollectiveAllGatherOpHandle<T> {
        CollectiveAllGatherOpHandle {
            future: CollectiveAllGatherOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricCollectiveAllGatherFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        // SAFETY: `poll_wait_for_collectives` was ready, so every collective issued so far, this one included, has
        // completed, and an all-gather writes all `len * num_pes` result elements.
        Poll::Ready(unsafe { self.result.take() })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveAllGatherIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: ManuallyDrop<LamellarBuffer<T, B>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricCollectiveAllGatherIntoBufferFuture<T, B> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        LibfabricAlloc::allgather_inner(
            &self.alloc,
            src,
            self.result.as_mut_slice(),
            false,
            ticket,
        );

        // println!(
        //     "collective gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricCollectiveAllGatherIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveAllGatherIntoBufferFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `result` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.result) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LibfabricCollectiveAllGatherIntoBufferFuture<T, B>>
    for CollectiveAllGatherIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricCollectiveAllGatherIntoBufferFuture<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B> {
        CollectiveAllGatherIntoBufferOpHandle {
            future: CollectiveAllGatherIntoBufferOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricCollectiveAllGatherIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveGatherFuture<T: Remote> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) target: ManuallyDrop<RootOrBuffer<T>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote> LibfabricCollectiveGatherFuture<T> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };

        LibfabricAlloc::gather_inner(&self.alloc, src, self.target.as_mut_slice(), false, ticket);

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
            match &mut *self.target {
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
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricCollectiveGatherFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveGatherFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `target` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.target) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote> From<LibfabricCollectiveGatherFuture<T>> for CollectiveGatherOpHandle<T> {
    fn from(f: LibfabricCollectiveGatherFuture<T>) -> CollectiveGatherOpHandle<T> {
        CollectiveGatherOpHandle {
            future: CollectiveGatherOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricCollectiveGatherFuture<T> {
    type Output = Option<Vec<T>>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        match &mut *self.target {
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
pub(crate) struct LibfabricCollectiveGatherIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) target: ManuallyDrop<RootOrLamellarBuffer<T, B>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricCollectiveGatherIntoBufferFuture<T, B> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };

        LibfabricAlloc::gather_inner(&self.alloc, src, self.target.as_mut_slice(), false, ticket);

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricCollectiveGatherIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveGatherIntoBufferFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `target` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.target) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LibfabricCollectiveGatherIntoBufferFuture<T, B>>
    for CollectiveGatherIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricCollectiveGatherIntoBufferFuture<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B> {
        CollectiveGatherIntoBufferOpHandle {
            future: CollectiveGatherIntoBufferOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for LibfabricCollectiveGatherIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveAllToAllFuture<T: Remote> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: ManuallyDrop<Vec<T>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote> LibfabricCollectiveAllToAllFuture<T> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        // let result_ptr = self.result.as_mut_ptr();
        // println!(
        //     "performing collective gather result ptr: {:?} ",
        //     result_ptr
        // );
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        LibfabricAlloc::alltoall_inner(&self.alloc, src, &mut self.result, false, ticket);

        // println!(
        //     "collective all gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Vec<T> {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
            let mut res = Vec::new();
            std::mem::swap(&mut *self.result, &mut res);
            res
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricCollectiveAllToAllFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveAllToAllFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `result` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.result) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote> From<LibfabricCollectiveAllToAllFuture<T>> for CollectiveAllToAllOpHandle<T> {
    fn from(f: LibfabricCollectiveAllToAllFuture<T>) -> CollectiveAllToAllOpHandle<T> {
        CollectiveAllToAllOpHandle {
            future: CollectiveAllToAllOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricCollectiveAllToAllFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        let mut res = Vec::new();
        std::mem::swap(&mut *self.result, &mut res);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveAllToAllIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: ManuallyDrop<LamellarBuffer<T, B>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricCollectiveAllToAllIntoBufferFuture<T, B> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        let src = unsafe { &self.alloc.as_slice()[self.index..self.index + self.len] };
        LibfabricAlloc::alltoall_inner(&self.alloc, src, self.result.as_mut_slice(), false, ticket);
        // println!(
        //     "collective gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricCollectiveAllToAllIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveAllToAllIntoBufferFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `result` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.result) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LibfabricCollectiveAllToAllIntoBufferFuture<T, B>>
    for CollectiveAllToAllIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricCollectiveAllToAllIntoBufferFuture<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B> {
        CollectiveAllToAllIntoBufferOpHandle {
            future: CollectiveAllToAllIntoBufferOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricCollectiveAllToAllIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveBroadcastFuture<T: Remote> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) target: ManuallyDrop<RootSrcOrBuffer<T>>,
    pub(crate) len: usize,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote> LibfabricCollectiveBroadcastFuture<T> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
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
        LibfabricAlloc::broadcast_inner(
            &self.alloc,
            // SAFETY: `alloc_elems` is this PE's live allocation; the root's window is this broadcast's source, which
            // nothing else references or writes while it runs.
            unsafe { self.target.as_mut_slice(alloc_elems, self.len) },
            false,
            ticket,
        );

        // println!(
        //     "collective broadcast initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Option<Vec<T>> {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
            match &mut *self.target {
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
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricCollectiveBroadcastFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveBroadcastFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `target` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.target) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote> From<LibfabricCollectiveBroadcastFuture<T>> for CollectiveBroadcastOpHandle<T> {
    fn from(f: LibfabricCollectiveBroadcastFuture<T>) -> CollectiveBroadcastOpHandle<T> {
        CollectiveBroadcastOpHandle {
            future: CollectiveBroadcastOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricCollectiveBroadcastFuture<T> {
    type Output = Option<Vec<T>>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        match &mut *self.target {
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
pub(crate) struct LibfabricCollectiveBroadcastIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) target: ManuallyDrop<RootSrcOrLamellarBufferInner<T, B>>,
    pub(crate) len: usize,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricCollectiveBroadcastIntoBufferFuture<T, B> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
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
        LibfabricAlloc::broadcast_inner(
            &self.alloc,
            // SAFETY: `alloc_elems` is this PE's live allocation; the root's window is this broadcast's source, which
            // nothing else references or writes while it runs.
            unsafe { self.target.as_mut_slice(alloc_elems, self.len) },
            false,
            ticket,
        );
        // println!(
        //     "collective gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricCollectiveBroadcastIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveBroadcastIntoBufferFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `target` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.target) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LibfabricCollectiveBroadcastIntoBufferFuture<T, B>>
    for CollectiveBroadcastIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricCollectiveBroadcastIntoBufferFuture<T, B>,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B> {
        CollectiveBroadcastIntoBufferOpHandle {
            future: CollectiveBroadcastIntoBufferOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricCollectiveBroadcastIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveScatterFuture<T: Remote> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) len: usize,
    pub(crate) result: ManuallyDrop<Vec<T>>,
    src_or_root_pe: ScatterInputInner,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote> LibfabricCollectiveScatterFuture<T> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        let alloc_slice = unsafe { self.alloc.as_slice() };
        // let result_ptr = self.result.as_mut_ptr();
        // println!(
        //     "performing collective broadcast result ptr: {:?} ",
        //     result_ptr
        // );
        LibfabricAlloc::scatter_inner(
            &self.alloc,
            &mut self.result,
            self.src_or_root_pe.as_slice(alloc_slice, self.len),
            false,
            ticket,
        );

        // println!(
        //     "collective scatter initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Vec<T> {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
            let mut res = Vec::new();
            std::mem::swap(&mut *self.result, &mut res);
            res
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricCollectiveScatterFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveScatterFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `result` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.result) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote> From<LibfabricCollectiveScatterFuture<T>> for CollectiveScatterOpHandle<T> {
    fn from(f: LibfabricCollectiveScatterFuture<T>) -> CollectiveScatterOpHandle<T> {
        CollectiveScatterOpHandle {
            future: CollectiveScatterOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricCollectiveScatterFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        let mut res = Vec::new();
        std::mem::swap(&mut *self.result, &mut res);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveScatterIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    pub(crate) alloc: LibfabricAlloc,
    pub(crate) len: usize,
    src_or_root_pe: ScatterInputInner,
    pub(crate) result: ManuallyDrop<LamellarBuffer<T, B>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricCollectiveScatterIntoBufferFuture<T, B> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        let alloc_slice = unsafe { self.alloc.as_slice() };
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        LibfabricAlloc::scatter_inner(
            &self.alloc,
            self.result.as_mut_slice(),
            self.src_or_root_pe.as_slice(alloc_slice, self.len),
            false,
            ticket,
        );

        // println!(
        //     "collective gather initiated",
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricCollectiveScatterIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveScatterIntoBufferFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `result` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.result) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LibfabricCollectiveScatterIntoBufferFuture<T, B>>
    for CollectiveScatterIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricCollectiveScatterIntoBufferFuture<T, B>,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B> {
        CollectiveScatterIntoBufferOpHandle {
            future: CollectiveScatterIntoBufferOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricCollectiveScatterIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        Poll::Ready(())
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveReduceScatterFuture<T: Remote> {
    pub(crate) alloc: LibfabricAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: ManuallyDrop<Vec<T>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote> LibfabricCollectiveReduceScatterFuture<T> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        let alloc_slice = unsafe { self.alloc.as_slice() };
        let src = &alloc_slice[self.index..self.index + self.len];
        // let result_ptr = self.result.as_mut_ptr();
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        LibfabricAlloc::reduce_scatter_inner(
            &self.alloc,
            &self.op,
            src,
            &mut self.result,
            false,
            ticket,
        );

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) -> Vec<T> {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
            let mut res = Vec::new();
            std::mem::swap(&mut *self.result, &mut res);
            res
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricCollectiveReduceScatterFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveReduceScatterFuture").print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `result` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.result) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote> From<LibfabricCollectiveReduceScatterFuture<T>>
    for CollectiveReduceScatterOpHandle<T>
{
    fn from(f: LibfabricCollectiveReduceScatterFuture<T>) -> CollectiveReduceScatterOpHandle<T> {
        CollectiveReduceScatterOpHandle {
            future: CollectiveReduceScatterOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricCollectiveReduceScatterFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        let mut res = Vec::new();
        std::mem::swap(&mut *self.result, &mut res);
        Poll::Ready(res)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricCollectiveReduceScatterIntoBufferFuture<
    T: Remote,
    B: AsLamellarBuffer<T>,
> {
    pub(crate) alloc: LibfabricAlloc,
    pub(super) op: ReduceOp,
    pub(crate) index: usize,
    pub(crate) len: usize,
    pub(crate) result: ManuallyDrop<LamellarBuffer<T, B>>,
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) counters: Option<Arc<[Arc<AMCounters>]>>,
    pub(crate) spawned: bool,
    pub(crate) inflight: CollInFlight,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricCollectiveReduceScatterIntoBufferFuture<T, B> {
    fn exec_op(&mut self, ticket: Option<Arc<Ticket>>) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        self.inflight.issued(ticket.as_ref());
        let alloc_slice = unsafe { self.alloc.as_slice() };
        let src = &alloc_slice[self.index..self.index + self.len];
        // println!(
        //     "performing collective reduce op: {:?} result ptr: {:?} ",
        //     self.op,
        //     result_ptr
        // );
        LibfabricAlloc::reduce_scatter_inner(
            &self.alloc,
            &self.op,
            src,
            crate::lamellae::collective::reduce_scatter_dst(
                self.result.as_mut_slice(),
                self.len,
                self.alloc.num_pes(),
            ),
            false,
            ticket,
        );

        // println!(
        //     "collective reduce op: {:?} initiated",
        //     self.op,
        // );
        self.spawned = true;
    }
    pub(crate) fn block(mut self) {
        // OP-REPOST1: when `poll` already posted the collective, wait for that one (`exec_op` posts at most once)
        let ticket = self.inflight.block_ticket(&self.alloc, self.spawned);
        self.exec_op(ticket.clone());
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            self.alloc.ofi.wait_blocking_collective(ticket.as_deref());
            self.inflight.completed();
        })
    }

    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        // Issue the collective now, from the calling thread: collectives match across PEs by the order they are issued,
        // so leaving this to the task's first poll lets concurrently spawned collectives reach the fabric in a
        // different order on each PE (which hangs or mismatches them).
        self.exec_op(Some(Ticket::new()));
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop
    for LibfabricCollectiveReduceScatterIntoBufferFuture<T, B>
{
    fn drop(self: Pin<&mut Self>) {
        if !self.spawned {
            RuntimeWarning::DroppedHandle("a LibfabricCollectiveReduceScatterIntoBufferFuture")
                .print();
        }
        let this = self.project();
        // SAFETY: `drop` runs once, and `result` is not used after this
        let keep = unsafe { ManuallyDrop::take(this.result) };
        this.inflight.release(this.alloc, keep);
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LibfabricCollectiveReduceScatterIntoBufferFuture<T, B>>
    for CollectiveReduceScatterIntoBufferOpHandle<T, B>
{
    fn from(
        f: LibfabricCollectiveReduceScatterIntoBufferFuture<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        CollectiveReduceScatterIntoBufferOpHandle {
            future: CollectiveReduceScatterIntoBufferOpFuture::Libfabric(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future
    for LibfabricCollectiveReduceScatterIntoBufferFuture<T, B>
{
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op(Some(Ticket::new()));
        }
        match self.alloc.ofi.poll_wait_for_collectives() {
            Poll::Pending => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(()) => {}
        }
        self.inflight.completed();
        Poll::Ready(())
    }
}

impl CommAllocCollectiveAllGather for LibfabricAlloc {
    fn gather_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllGatherOpHandle<T> {
        LibfabricCollectiveAllGatherFuture {
            alloc: self.clone(),
            index,
            len,
            result: ManuallyDrop::new(CollResult::new(len * self.num_pes())),
            spawned: false,
            inflight: CollInFlight::Idle,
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
        LibfabricCollectiveAllGatherIntoBufferFuture {
            alloc: self.clone(),
            index,
            len,
            result: ManuallyDrop::new(dst),
            spawned: false,
            inflight: CollInFlight::Idle,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveGather for LibfabricAlloc {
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
        LibfabricCollectiveGatherFuture {
            alloc: self.clone(),
            index,
            len,
            target: ManuallyDrop::new(target),
            spawned: false,
            inflight: CollInFlight::Idle,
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
        LibfabricCollectiveGatherIntoBufferFuture {
            alloc: self.clone(),
            index,
            len,
            target: ManuallyDrop::new(root_or_buffer),
            spawned: false,
            inflight: CollInFlight::Idle,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveAllToAll for LibfabricAlloc {
    fn alltoall<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllToAllOpHandle<T> {
        LibfabricCollectiveAllToAllFuture {
            alloc: self.clone(),
            index,
            len,
            result: ManuallyDrop::new(
                (0..len * self.num_pes())
                    .map(|_| unsafe { std::mem::zeroed() })
                    .collect(),
            ),
            spawned: false,
            inflight: CollInFlight::Idle,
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
        LibfabricCollectiveAllToAllIntoBufferFuture {
            alloc: self.clone(),
            index,
            len,
            result: ManuallyDrop::new(dst),
            spawned: false,
            inflight: CollInFlight::Idle,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveBroadcast for LibfabricAlloc {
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

        LibfabricCollectiveBroadcastFuture {
            alloc: self.clone(),
            target: ManuallyDrop::new(target),
            len,
            spawned: false,
            inflight: CollInFlight::Idle,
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
        LibfabricCollectiveBroadcastIntoBufferFuture {
            alloc: self.clone(),
            target: ManuallyDrop::new(root_or_buffer.into()),
            len,
            spawned: false,
            inflight: CollInFlight::Idle,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveScatter for LibfabricAlloc {
    fn scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterOpHandle<T> {
        LibfabricCollectiveScatterFuture {
            alloc: self.clone(),
            len,
            src_or_root_pe: src_or_root_pe.into(),
            result: ManuallyDrop::new((0..len).map(|_| unsafe { std::mem::zeroed() }).collect()),
            spawned: false,
            inflight: CollInFlight::Idle,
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
        LibfabricCollectiveScatterIntoBufferFuture {
            alloc: self.clone(),
            len,
            result: ManuallyDrop::new(result),
            src_or_root_pe: src_or_root_pe.into(),
            spawned: false,
            inflight: CollInFlight::Idle,
            scheduler: scheduler.clone(),
            counters,
        }
        .into()
    }
}

impl CommAllocCollectiveReduceScatter for LibfabricAlloc {
    fn reduce_scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        LibfabricCollectiveReduceScatterFuture {
            alloc: self.clone(),
            op: op,
            index,
            len,
            result: ManuallyDrop::new(
                (0..len / self.num_pes())
                    .map(|_| unsafe { std::mem::zeroed() })
                    .collect(),
            ),
            spawned: false,
            inflight: CollInFlight::Idle,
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
        LibfabricCollectiveReduceScatterIntoBufferFuture {
            alloc: self.clone(),
            op: op,
            index,
            len,
            result: ManuallyDrop::new(dst),
            spawned: false,
            inflight: CollInFlight::Idle,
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

    //     LibfabricCollectiveAllReduceInPlaceFuture {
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
