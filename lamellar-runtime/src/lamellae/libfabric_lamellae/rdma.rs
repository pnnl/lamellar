use std::{
    mem::{ManuallyDrop, MaybeUninit},
    ops::{Deref, DerefMut},
    pin::Pin,
    sync::Arc,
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

use super::{
    Scheduler,
    fabric::{
        LibfabricAlloc, OneSidedLibfabricAlloc, OpMr, OptOfi, Staging, Ticket, TicketWaitError,
        wait_tickets,
    },
};

/// T-10: a future's buffer that the provider may read or write while the future's op is in flight (a source, an
/// operand, a destination). Dropped with the future as usual, unless [`Self::leak`] was called: then it is never freed,
/// which is what a future does with such buffers when its wait has to end before the op is settled (a dead peer, see
/// `fabric::wait_tickets`). The job has failed by then; a leak is the only safe way out.
pub(crate) struct ProviderBuf<T> {
    inner: ManuallyDrop<T>,
    leaked: bool,
}

impl<T> ProviderBuf<T> {
    pub(super) fn new(inner: T) -> Self {
        Self {
            inner: ManuallyDrop::new(inner),
            leaked: false,
        }
    }

    pub(super) fn leak(&mut self) {
        self.leaked = true;
    }
}

impl<T> Deref for ProviderBuf<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T> DerefMut for ProviderBuf<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for ProviderBuf<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl<T> Drop for ProviderBuf<T> {
    fn drop(&mut self) {
        if !self.leaked {
            // SAFETY: dropped once, here; `inner` is not used afterwards.
            unsafe { ManuallyDrop::drop(&mut self.inner) };
        }
    }
}

/// T-10: leaks a staging block whose op may still be in flight (see [`ProviderBuf`]); it never goes back to its pool.
pub(super) fn leak_staging(staging: &mut Option<Staging>) {
    if let Some(staging) = staging.take() {
        std::mem::forget(staging);
    }
}

/// Blocks on every ticket in `tickets`, for the synchronous `block()` paths. T-10: `Err` when the wait ended before
/// every op completed (see [`wait_tickets`]); the caller leaks its buffers if [`TicketWaitError::in_flight`] and then
/// panics with [`TicketWaitError::message`].
fn block_all(tickets: &[Arc<Ticket>], ofi: &OptOfi, what: &str) -> Result<(), TicketWaitError> {
    wait_tickets(tickets, ofi, what)
}

/// Drop guard for futures dropped mid-op (select/timeout/task abort): the NIC may still be
/// reading/writing this future's `result`/`dst`/`staging`/boxed source, which are freed
/// right after `drop` returns. Blocks (self-progressing) until every ticket is settled; free
/// when the op already completed normally.
///
/// T-10: before, this spun for good when an op could not complete (it had failed during a panic, or its peer had died).
/// Now it returns `Err` as [`wait_tickets`] does: when an op completed in error (reported by whoever read the error),
/// when this thread reads a CQ error, or, with `ROFI_WAIT_TIMEOUT_MS` set, when a peer fails the liveness check
/// (the peer-failure policy of barriers and active message waits, ROFI-B2-LAM1). The `Drop` then leaks its buffers if
/// the error says some op is still in flight, and reports it with [`report_drop_error`].
pub(super) fn wait_in_flight(
    tickets: &[Arc<Ticket>],
    ofi: &OptOfi,
    what: &str,
) -> Result<(), TicketWaitError> {
    if tickets.iter().all(|t| t.is_settled()) {
        return Ok(());
    }
    wait_tickets(tickets, ofi, what)
}

/// T-10: how a future's `Drop` reports a wait that ended early, after it has leaked any buffers still in flight. An op
/// that completed in error was already reported where its error entry was read, and its buffers are free: nothing to
/// do. Anything else panics with the message, unless the thread is already panicking (a panic in a `Drop` during
/// unwinding aborts the process), which prints it instead.
pub(super) fn report_drop_error(e: TicketWaitError, what: &str) {
    if matches!(e, TicketWaitError::Failed) {
        return;
    }
    let msg = e.message(what);
    if std::thread::panicking() {
        eprintln!("{msg}");
    } else {
        panic!("{msg}");
    }
}

/// Polls every ticket in `tickets`. Registers `cx`'s waker on the first not-yet-settled ticket
/// found (re-checking after registration to catch a completion that raced the check) and
/// returns `Pending` if any ticket is outstanding, else `Ready(())`. Not all tickets need a
/// waker registered on every call — whichever one wakes us will cause `poll` to be called
/// again, and this scan restarts from the front each time. T-10: panics once every ticket is
/// settled and one of the ops failed (its error was reported where it was read), instead of
/// staying `Pending` for good.
pub(super) fn poll_all(tickets: &[Arc<Ticket>], cx: &mut Context<'_>, what: &str) -> Poll<()> {
    for t in tickets {
        if !t.is_settled() && !t.register_waker(cx.waker()) {
            return Poll::Pending;
        }
    }
    if tickets.iter().any(|t| t.is_failed()) {
        panic!("{}", TicketWaitError::Failed.message(what));
    }
    Poll::Ready(())
}

const PUT: &str = "a libfabric put";
const GET: &str = "a libfabric get";
const DROP_PUT: &str = "dropping a libfabric put that is still in flight";
const DROP_GET: &str = "dropping a libfabric get that is still in flight";

// By-value sources are boxed: the ticketed fi_writemsg reads the source at DMA time,
// after `exec_op` returns, and the future itself is moved (into `block_in_place` /
// `spawn_task`) while the op is in flight -- an inline `T` would leave the NIC reading a
// stale stack/moved-from copy.
pub(super) enum AllocOp<T: Remote> {
    Put(usize, Box<T>),
    PutBuf(usize, MemregionRdmaInputInner<T>),
    PutAll(Vec<usize>, Box<T>),
    PutAllBuf(Vec<usize>, MemregionRdmaInputInner<T>),
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricPutFuture<T: Remote> {
    my_pe: usize,
    alloc: LibfabricAlloc,
    offset: usize,
    op: ProviderBuf<AllocOp<T>>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    /// Registered copy of an unregistered source that is too large for the inject
    /// path (see `OptOfi::staging_alloc`). Every ticket for this PUT must be
    /// confirmed done (via `tickets`) before this is dropped, since it is the
    /// buffer the RMA is actually reading from.
    staging: Option<Staging>,
    tickets: Vec<Arc<Ticket>>,
}

impl<T: Remote> LibfabricPutFuture<T> {
    fn inner_put(&self, pe: usize, src: &[T]) -> Vec<Arc<Ticket>> {
        trace!(
            "putting src: {:x} dst: {:x} len: {} num bytes {}",
            src.as_ptr() as usize,
            self.alloc.start() + self.offset,
            src.len(),
            std::mem::size_of_val(src)
        );
        // SAFETY: the contract of the `CommAllocRdma::put*` call that created this future (range, access, sources);
        // `src` is the caller's source or `self.staging`, and both outlive the returned tickets (see `staging`).
        unsafe { LibfabricAlloc::inner_put_ticketed(&self.alloc, pe, self.offset, src) }
    }

    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        let (src, registered): (&[T], bool) = match &*self.op {
            AllocOp::Put(_, src) | AllocOp::PutAll(_, src) => (std::slice::from_ref(&**src), false),
            AllocOp::PutBuf(_, src) | AllocOp::PutAllBuf(_, src) => {
                // SAFETY: this PutBuf/PutAllBuf input is not written until this put completes: the `CommAllocRdma::put_*buffer`
                // that built the future is an unsafe fn whose contract ("Sources") requires exactly that of its caller.
                (unsafe { src.as_slice() }, src.is_registered())
            }
        };
        // Up to the inject size the ticketed fi_writemsg sets FI_INJECT, so rxm
        // copies the source into its own registered tx buffer and an unregistered
        // heap source is safe as-is (see `inner_put_ticketed`).
        if !registered
            && std::mem::size_of_val(src) >= self.alloc.ofi.inject_size()
            && let Some(staging) = self
                .alloc
                .ofi
                .staging_alloc(std::mem::size_of_val(src), std::mem::align_of::<T>())
        {
            // SAFETY: `staging` was allocated with `size_of_val(src)` bytes aligned for `T` and is held only by this
            // future; it holds stale bytes, so it is viewed as `[MaybeUninit<T>]` and filled before it is read as `[T]`
            // below.
            unsafe {
                staging
                    .as_mut_slice::<MaybeUninit<T>>()
                    .write_copy_of_slice(src)
            };
            self.staging = Some(staging);
        }
        let src: &[T] = match &self.staging {
            Some(staging) => unsafe { staging.as_slice::<T>() },
            None => src,
        };
        self.tickets = match &*self.op {
            AllocOp::Put(pe, _) | AllocOp::PutBuf(pe, _) => self.inner_put(*pe, src),
            AllocOp::PutAll(pes, _) | AllocOp::PutAllBuf(pes, _) => {
                let mut tickets = Vec::new();
                for pe in pes {
                    tickets.append(&mut self.inner_put(*pe, src));
                }
                tickets
            }
        };
        self.spawned = true;
    }
    /// T-10: the op may still be in flight after a failed wait: leak what the provider may use, and forget the
    /// tickets so that `Drop` does not wait again.
    fn abandon(&mut self) {
        self.op.leak();
        leak_staging(&mut self.staging);
        self.tickets.clear();
    }
    pub(crate) fn block(mut self) {
        self.exec_op();
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            if let Err(e) = block_all(&self.tickets, &self.alloc.ofi, PUT) {
                if e.in_flight() {
                    self.abandon();
                }
                panic!("{}", e.message(PUT));
            }
        })
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote> PinnedDrop for LibfabricPutFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if !*this.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        if let Err(e) = wait_in_flight(this.tickets, &this.alloc.ofi, DROP_PUT) {
            if e.in_flight() {
                this.op.leak();
                leak_staging(this.staging);
            }
            report_drop_error(e, DROP_PUT);
        }
    }
}

impl<T: Remote> From<LibfabricPutFuture<T>> for RdmaHandle<T> {
    fn from(f: LibfabricPutFuture<T>) -> RdmaHandle<T> {
        RdmaHandle {
            future: RdmaPutFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricPutFuture<T> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        poll_all(&self.tickets, cx, PUT)
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricGetFuture<T> {
    alloc: LibfabricAlloc,
    pe: usize,
    offset: usize,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    /// Written by the GET (or by `copy_out` from `staging`); initialised once the GET has completed.
    result: Box<MaybeUninit<T>>,
    /// Registered scratch destination (see `OptOfi::staging_alloc`); held until
    /// every ticket for this GET is confirmed done, then copied into `result`
    /// (`copy_out`) and dropped back to the pool.
    staging: Option<Staging>,
    tickets: Vec<Arc<Ticket>>,
}

impl<T: Remote> LibfabricGetFuture<T> {
    fn new(
        alloc: LibfabricAlloc,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> Self {
        let staging = alloc
            .ofi
            .staging_alloc(std::mem::size_of::<T>(), std::mem::align_of::<T>());
        LibfabricGetFuture {
            alloc,
            pe,
            offset,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result: Box::new_uninit(),
            staging,
            tickets: Vec::new(),
        }
    }

    #[tracing::instrument(skip_all, level = "debug")]
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!("getting at: {:?} {:?} ", self.pe, self.offset);
        self.tickets = unsafe {
            // Uninitialised destination: the staging block (registered scratch holding stale bytes) or `result`.
            let dst: &mut [MaybeUninit<T>] = match &self.staging {
                Some(staging) => staging.as_mut_slice::<MaybeUninit<T>>(),
                None => std::slice::from_mut(&mut *self.result),
            };
            self.alloc.inner_get_ticketed(self.pe, self.offset, dst)
        };
        self.spawned = true;
    }

    // Only valid once the GET is known complete; staging drops here and
    // returns its block to the pool.
    fn copy_out(&mut self) {
        if let Some(staging) = self.staging.take() {
            // SAFETY: called only after the GET is known complete (see `take_result`), so the GET no longer writes the
            // block; it is aligned and sized for one `T` and viewed as `MaybeUninit<T>`.
            *self.result = unsafe { staging.as_slice::<MaybeUninit<T>>()[0] };
        }
    }

    /// The fetched value.
    ///
    /// # Safety
    ///
    /// Only once every ticket of this GET is done (`block_all` returned or `poll_all` was ready). A ticket is only
    /// completed by a successful completion entry; a failed post panics in `post_get`/`post_ticketed` and a completion
    /// error panics in `progress` or marks the ticket failed (T-10), which `block_all`/`poll_all` turn into a panic, so a failed GET never gets here, also not one that failed after some of its chunks
    /// landed. `copy_out` must have run first. Then every byte of `result` has been written: by the local or same-node
    /// copy, by the network GET straight into it, or by `copy_out` from the completed staging block. `T: Copy`, so it
    /// can be read again by a later poll.
    unsafe fn take_result(&self) -> T {
        // SAFETY: `result` is fully written (this fn's contract) with the source PE's bytes, a valid `T` by the
        // `get` contract.
        unsafe { self.result.assume_init_read() }
    }

    /// T-10: see `LibfabricPutFuture::abandon`.
    fn abandon(&mut self) {
        leak_get_result(&mut self.result);
        leak_staging(&mut self.staging);
        self.tickets.clear();
    }

    pub(crate) fn block(mut self) -> T {
        self.exec_at();
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            if let Err(e) = block_all(&self.tickets, &self.alloc.ofi, GET) {
                if e.in_flight() {
                    self.abandon();
                }
                panic!("{}", e.message(GET));
            }
            self.copy_out();
            // SAFETY: see `take_result`; the wait above has returned `Ok`.
            unsafe { self.take_result() }
        })
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<T> {
        self.exec_at();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

/// T-10: leaks a get's `result` box, which the provider may still write (see [`ProviderBuf`]).
fn leak_get_result<T>(result: &mut Box<MaybeUninit<T>>) {
    std::mem::forget(std::mem::replace(result, Box::new_uninit()));
}

#[pinned_drop]
impl<T> PinnedDrop for LibfabricGetFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if !*this.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        if let Err(e) = wait_in_flight(this.tickets, &this.alloc.ofi, DROP_GET) {
            if e.in_flight() {
                leak_get_result(this.result);
                leak_staging(this.staging);
            }
            report_drop_error(e, DROP_GET);
        }
    }
}

impl<T: Remote> From<LibfabricGetFuture<T>> for RdmaGetHandle<T> {
    fn from(f: LibfabricGetFuture<T>) -> RdmaGetHandle<T> {
        RdmaGetHandle {
            future: RdmaGetFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricGetFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        match poll_all(&self.tickets, cx, GET) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(()) => {}
        }
        self.copy_out();
        // SAFETY: see `take_result`; the completion check above reported done.
        Poll::Ready(unsafe { self.take_result() })
    }
}

/// One in-flight piece of a [`StagedPieces`] get: elements `start..start + len` of the destination.
struct Piece {
    start: usize,
    len: usize,
    /// The block it lands in; `None` when no block could be had and nothing else was in flight, so the piece was issued
    /// straight into the destination (what a whole get does when it gets no block).
    staging: Option<Staging>,
    tickets: Vec<Arc<Ticket>>,
}

/// LI-14: a get into an unregistered destination too big for one pooled staging block. Before, such a get was staged
/// in one exact-size block of the runtime heap (as big as the destination). Now it goes through pooled blocks of at
/// most `LAMELLAR_RDMA_STAGING_PIECE` bytes (default `LAMELLAR_RDMA_STAGING_MAX`), at most `window`
/// (`LAMELLAR_RDMA_STAGING_WINDOW`, default 2) in flight, each copied into the destination once its get has completed
/// and then reused for the next piece. The provider still never sees the caller's buffer.
///
/// The destination is passed to every call (it is owned by the future, which may move); it must be the same
/// `len` elements each time.
pub(super) struct StagedPieces {
    len: usize,
    piece: usize,
    /// Pieces in flight at most (LI14-PIECE1).
    window: usize,
    /// The get is a CPU copy (this PE or a same-node peer): one piece straight into the destination, no block.
    local: bool,
    /// Elements issued so far (pieces are issued in order).
    issued: usize,
    /// In issue order.
    in_flight: std::collections::VecDeque<Piece>,
    /// Blocks whose piece has been copied out, for the next pieces.
    free: Vec<Staging>,
}

impl StagedPieces {
    fn new(len: usize, piece: usize, window: usize, local: bool) -> Self {
        let window = if local { 1 } else { window.max(1) };
        StagedPieces {
            len,
            piece: if local { len } else { piece },
            window,
            local,
            issued: 0,
            in_flight: std::collections::VecDeque::with_capacity(window),
            free: Vec::new(),
        }
    }

    /// Issue pieces until `window` are in flight or everything is issued.
    ///
    /// # Safety
    /// As [`LibfabricAlloc::inner_get_ticketed`] for the whole get: `pe`/`offset`/`self.len` lie in `alloc`, and `dst`
    /// (`self.len` elements) stays valid and untouched by anything else until every piece is settled.
    unsafe fn issue<T: Copy>(
        &mut self,
        alloc: &LibfabricAlloc,
        pe: usize,
        offset: usize,
        dst: &mut [MaybeUninit<T>],
    ) {
        debug_assert_eq!(dst.len(), self.len);
        while self.in_flight.len() < self.window && self.issued < self.len {
            let start = self.issued;
            let len = self.piece.min(self.len - start);
            let staging = if self.local {
                None
            } else {
                self.free.pop().or_else(|| {
                    alloc.ofi.staging_alloc(
                        self.piece * std::mem::size_of::<T>(),
                        std::mem::align_of::<T>(),
                    )
                })
            };
            if staging.is_none() && !self.in_flight.is_empty() {
                // a block comes back when the oldest piece is done
                return;
            }
            let tickets = match &staging {
                Some(block) => {
                    // SAFETY: the block holds `piece >= len` elements of `T` (allocated for `piece`, aligned for `T`)
                    // and is held only by this piece until it is copied out; viewed as `MaybeUninit`, it asserts
                    // nothing.
                    let target = unsafe { &mut block.as_mut_slice::<MaybeUninit<T>>()[..len] };
                    // SAFETY: this fn's contract; `target` is this piece's own block.
                    unsafe { LibfabricAlloc::inner_get_ticketed(alloc, pe, offset + start, target) }
                }
                // SAFETY: this fn's contract; `start..start + len` is inside `dst` and no other piece covers it.
                None => unsafe {
                    LibfabricAlloc::inner_get_ticketed(
                        alloc,
                        pe,
                        offset + start,
                        &mut dst[start..start + len],
                    )
                },
            };
            self.in_flight.push_back(Piece {
                start,
                len,
                staging,
                tickets,
            });
            self.issued += len;
        }
    }

    /// The oldest piece is known complete: copy it out and keep its block.
    fn retire<T: Copy>(&mut self, dst: &mut [MaybeUninit<T>]) {
        // A piece without a block landed in `dst` itself: nothing to copy.
        if let Some(piece) = self.in_flight.pop_front()
            && let Some(block) = piece.staging
        {
            // SAFETY: the piece's get has completed, so nothing writes the block; it holds `len` elements.
            let staged = unsafe { &block.as_slice::<MaybeUninit<T>>()[..piece.len] };
            dst[piece.start..piece.start + piece.len].copy_from_slice(staged);
            self.free.push(block);
        }
    }

    fn done(&self) -> bool {
        self.issued == self.len && self.in_flight.is_empty()
    }

    /// Run the whole get to completion on this thread. `Err` as [`block_all`]; the caller then calls
    /// [`Self::abandon`] if the error says an op is still in flight.
    ///
    /// # Safety
    /// As [`Self::issue`].
    pub(super) unsafe fn block<T: Copy>(
        &mut self,
        alloc: &LibfabricAlloc,
        pe: usize,
        offset: usize,
        dst: &mut [MaybeUninit<T>],
    ) -> Result<(), TicketWaitError> {
        loop {
            // SAFETY: this fn's contract.
            unsafe { self.issue(alloc, pe, offset, dst) };
            let Some(front) = self.in_flight.front() else {
                return Ok(());
            };
            block_all(&front.tickets, &alloc.ofi, GET)?;
            self.retire(dst);
            if self.done() {
                return Ok(());
            }
        }
    }

    /// Poll the get: `Ready` once every piece has landed in `dst`. Panics as [`poll_all`] on a failed op.
    ///
    /// # Safety
    /// As [`Self::issue`].
    pub(super) unsafe fn poll<T: Copy>(
        &mut self,
        alloc: &LibfabricAlloc,
        pe: usize,
        offset: usize,
        dst: &mut [MaybeUninit<T>],
        cx: &mut Context<'_>,
    ) -> Poll<()> {
        loop {
            // SAFETY: this fn's contract.
            unsafe { self.issue(alloc, pe, offset, dst) };
            let Some(front) = self.in_flight.front() else {
                return Poll::Ready(());
            };
            if poll_all(&front.tickets, cx, GET).is_pending() {
                return Poll::Pending;
            }
            self.retire(dst);
            if self.done() {
                return Poll::Ready(());
            }
        }
    }

    /// For a `Drop`: wait until no piece is in flight (see [`wait_in_flight`]).
    pub(super) fn wait_in_flight(&self, ofi: &OptOfi, what: &str) -> Result<(), TicketWaitError> {
        for piece in &self.in_flight {
            wait_in_flight(&piece.tickets, ofi, what)?;
        }
        Ok(())
    }

    /// T-10: leak every block that an op may still write (see [`leak_staging`]).
    pub(super) fn abandon(&mut self) {
        for mut piece in self.in_flight.drain(..) {
            leak_staging(&mut piece.staging);
            piece.tickets.clear();
        }
    }
}

/// LI-14: the piecewise plan for a get of `len` `T`s from `pe` at `offset` into an unregistered destination, or `None`
/// when it fits one pooled staging block (or staging is off): then it is staged whole, as before.
fn staged_pieces<T>(
    alloc: &LibfabricAlloc,
    pe: usize,
    offset: usize,
    len: usize,
) -> Option<StagedPieces> {
    let (piece, window) = alloc.ofi.staging_piece_plan::<T>(len)?;
    let local = alloc.get_is_local_copy(pe, offset * std::mem::size_of::<T>());
    Some(StagedPieces::new(len, piece, window, local))
}

/// View an initialised destination as `MaybeUninit`, for [`StagedPieces`], which only writes whole `T`s into it.
fn as_uninit_mut<T>(dst: &mut [T]) -> &mut [MaybeUninit<T>] {
    // SAFETY: `MaybeUninit<T>` has the layout of `T`; the result is only written with initialised `T`s (copied from a
    // completed get), never with uninitialised bytes, so `dst` stays initialised.
    unsafe { &mut *(dst as *mut [T] as *mut [MaybeUninit<T>]) }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricGetBufferFuture<T> {
    alloc: LibfabricAlloc,
    pe: usize,
    offset: usize,
    len: usize,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    /// Capacity `len`, length 0 until completion: its spare capacity is the GET destination, or is filled from
    /// `staging` by `copy_out`.
    result: Vec<T>,
    /// Registered scratch destination (see `OptOfi::staging_alloc`). None =>
    /// GET straight into `result`.
    staging: Option<Staging>,
    /// LI-14: set instead of `staging` when `len` elements are too many for one pooled block.
    /// Boxed (one pointer) so the per-op future stays small for small gets.
    pieces: Option<Box<StagedPieces>>,
    tickets: Vec<Arc<Ticket>>,
}

impl<T: Remote> LibfabricGetBufferFuture<T> {
    fn new(
        alloc: LibfabricAlloc,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Self {
        let (staging, pieces) = match staged_pieces::<T>(&alloc, pe, offset, len) {
            Some(pieces) => (None, Some(Box::new(pieces))),
            None => (
                alloc
                    .ofi
                    .staging_alloc(len * std::mem::size_of::<T>(), std::mem::align_of::<T>()),
                None,
            ),
        };
        // Length 0 until completion: either its spare capacity is the GET destination, or `copy_out` fills the spare
        // capacity from `staging`. `take_filled_vec` sets the length once the GET is known complete.
        let result = Vec::with_capacity(len);
        LibfabricGetBufferFuture {
            alloc,
            pe,
            offset,
            len,
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            result,
            staging,
            pieces,
            tickets: Vec::new(),
        }
    }

    #[tracing::instrument(skip_all, level = "debug")]
    fn exec_at(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        trace!("getting at: {:?} {:?} ", self.pe, self.offset);
        if let Some(pieces) = self.pieces.as_mut() {
            // SAFETY: the spare capacity of `result` holds `len` elements and is written only by these pieces until
            // `take_result`; `pe`/`offset`/`len` lie in `alloc` (the `get_buffer` contract).
            unsafe {
                pieces.issue(
                    &self.alloc,
                    self.pe,
                    self.offset,
                    &mut self.result.spare_capacity_mut()[..self.len],
                )
            };
            self.spawned = true;
            return;
        }
        unsafe {
            // Uninitialised destination: the staging block (registered scratch holding stale bytes) or the spare
            // capacity of `result`.
            let dst: &mut [MaybeUninit<T>] = match &self.staging {
                Some(staging) => staging.as_mut_slice::<MaybeUninit<T>>(),
                None => &mut self.result.spare_capacity_mut()[..self.len],
            };
            self.tickets = self.alloc.inner_get_ticketed(self.pe, self.offset, dst);
            self.spawned = true;
        }
    }

    // Only valid once the GET is known complete; staging drops here and
    // returns its block to the pool.
    fn copy_out(&mut self) {
        if let Some(staging) = self.staging.take() {
            // SAFETY: called only after the GET is known complete (see `take_result`), so the GET no longer writes the
            // block; it is aligned and sized for `len` elements and viewed as `MaybeUninit<T>`.
            let staged = unsafe { staging.as_slice::<MaybeUninit<T>>() };
            self.result.spare_capacity_mut()[..self.len].copy_from_slice(staged);
        }
    }

    /// The fetched elements.
    ///
    /// # Safety
    ///
    /// Only once every ticket of this GET is done (`block_all` returned or `poll_all` was ready). A ticket is only
    /// completed by a successful completion entry; a failed post panics in `post_get`/`post_ticketed` and a completion
    /// error panics in `progress` or marks the ticket failed (T-10), which `block_all`/`poll_all` turn into a panic, so a failed GET never gets here, also not one that failed after some of its chunks
    /// landed. `copy_out` must have run first. Then the first `len` elements of `result`'s spare capacity have been
    /// written: by the local or same-node copy, by the network GET straight into it, or by `copy_out` from the
    /// completed staging block.
    unsafe fn take_result(&mut self) -> Vec<T> {
        // SAFETY: the first `len` spare elements are written with the source PE's bytes, valid `T`s by the
        // `get_buffer` contract (this fn's contract); a second call gets an empty Vec.
        unsafe { take_filled_vec(&mut self.result, self.len) }
    }

    /// T-10: see `LibfabricPutFuture::abandon`.
    fn abandon(&mut self) {
        std::mem::forget(std::mem::take(&mut self.result));
        leak_staging(&mut self.staging);
        if let Some(pieces) = self.pieces.as_mut() {
            pieces.abandon();
        }
        self.tickets.clear();
    }

    /// LI-14: wait for every piece (or the one op) of the get.
    fn wait_ops(&mut self) -> Result<(), TicketWaitError> {
        match self.pieces.as_mut() {
            // SAFETY: as in `exec_at`; the same `len` spare elements every time.
            Some(pieces) => unsafe {
                pieces.block(
                    &self.alloc,
                    self.pe,
                    self.offset,
                    &mut self.result.spare_capacity_mut()[..self.len],
                )
            },
            None => block_all(&self.tickets, &self.alloc.ofi, GET),
        }
    }

    pub(crate) fn block(mut self) -> Vec<T> {
        self.exec_at();

        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            if let Err(e) = self.wait_ops() {
                if e.in_flight() {
                    self.abandon();
                }
                panic!("{}", e.message(GET));
            }
            self.copy_out();
            // SAFETY: see `take_result`; the wait above has returned `Ok`.
            unsafe { self.take_result() }
        })
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<Vec<T>> {
        self.exec_at();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T> PinnedDrop for LibfabricGetBufferFuture<T> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if !*this.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        let waited = match this.pieces.as_ref() {
            Some(pieces) => pieces.wait_in_flight(&this.alloc.ofi, DROP_GET),
            None => wait_in_flight(this.tickets, &this.alloc.ofi, DROP_GET),
        };
        if let Err(e) = waited {
            if e.in_flight() {
                std::mem::forget(std::mem::take(this.result));
                leak_staging(this.staging);
                if let Some(pieces) = this.pieces.as_mut() {
                    pieces.abandon();
                }
            }
            report_drop_error(e, DROP_GET);
        }
    }
}

impl<T: Remote> From<LibfabricGetBufferFuture<T>> for RdmaGetBufferHandle<T> {
    fn from(f: LibfabricGetBufferFuture<T>) -> RdmaGetBufferHandle<T> {
        RdmaGetBufferHandle {
            future: RdmaGetBufferFuture::Libfabric(f),
        }
    }
}

impl<T: Remote> Future for LibfabricGetBufferFuture<T> {
    type Output = Vec<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_at();
        }
        if self.pieces.is_some() {
            let this = &mut *self;
            let len = this.len;
            let Some(pieces) = this.pieces.as_mut() else {
                unreachable!()
            };
            // SAFETY: as in `exec_at`; the same `len` spare elements every time.
            let polled = unsafe {
                pieces.poll(
                    &this.alloc,
                    this.pe,
                    this.offset,
                    &mut this.result.spare_capacity_mut()[..len],
                    cx,
                )
            };
            if polled.is_pending() {
                return Poll::Pending;
            }
            // SAFETY: every piece has landed in the spare capacity (see `take_result`).
            return Poll::Ready(unsafe { self.take_result() });
        }
        match poll_all(&self.tickets, cx, GET) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(()) => {}
        }
        self.copy_out();
        // SAFETY: see `take_result`; the completion check above reported done.
        Poll::Ready(unsafe { self.take_result() })
    }
}

#[pin_project(PinnedDrop)]
pub(crate) struct LibfabricGetIntoBufferFuture<T: Remote, B: AsLamellarBuffer<T>> {
    my_pe: usize,
    alloc: LibfabricAlloc,
    pe: usize,
    offset: usize,
    dst: ProviderBuf<LamellarBuffer<T, B>>,
    scheduler: Arc<Scheduler>,
    counters: Option<Arc<[Arc<AMCounters>]>>,
    spawned: bool,
    /// Registered scratch destination, only when `dst`'s backing store is not
    /// itself registered memory (see `OptOfi::staging_alloc`).
    staging: Option<Staging>,
    /// LF-GET-SMALL1 round 2: `dst` registered for this get instead of staged (large unregistered destinations, see
    /// `OptOfi::op_mr`). Dropped after the get completed; leaked with the buffers when it may still be in flight.
    op_mr: Option<OpMr>,
    /// LI-14: set instead of `staging` when `dst` is too big for one pooled block (and not registered per operation).
    /// Boxed (one pointer) so the per-op future stays small for small gets.
    pieces: Option<Box<StagedPieces>>,
    tickets: Vec<Arc<Ticket>>,
}

impl<T: Remote, B: AsLamellarBuffer<T>> LibfabricGetIntoBufferFuture<T, B> {
    fn new(
        alloc: LibfabricAlloc,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> Self {
        let mut dst = dst;
        let bytes = std::mem::size_of_val(dst.as_slice());
        // a registered destination needs nothing; a large unregistered one for a remote get is registered for this get
        // (LF-GET-SMALL1), else staged in pooled pieces when too big for one block (LI-14), else staged whole
        let op_mr = if dst.is_registered()
            || alloc.get_is_local_copy(pe, offset * std::mem::size_of::<T>())
        {
            None
        } else {
            // SAFETY: `dst` is moved into this future below, and `op_mr` is closed before it (in `copy_out` once the get
            // has completed, or in the `Drop` after its wait), so the registered range stays valid while it is
            // registered.
            unsafe {
                alloc
                    .ofi
                    .op_mr(dst.as_mut_slice().as_mut_ptr().cast::<u8>(), bytes)
            }
        };
        let mut pieces = None;
        let staging = if dst.is_registered() || op_mr.is_some() {
            None
        } else if let Some(p) = staged_pieces::<T>(&alloc, pe, offset, dst.len()) {
            pieces = Some(Box::new(p));
            None
        } else {
            alloc.ofi.staging_alloc(bytes, std::mem::align_of::<T>())
        };
        let my_pe = alloc.ofi.my_pe;
        LibfabricGetIntoBufferFuture {
            my_pe,
            alloc,
            pe,
            offset,
            dst: ProviderBuf::new(dst),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            staging,
            op_mr,
            pieces,
            tickets: Vec::new(),
        }
    }

    fn exec_op(&mut self) {
        // OP-REPOST1: posted at most once per future (see `lamellae::comm` docs, "Each op is posted once")
        if self.spawned {
            return;
        }
        if let Some(desc) = self.op_mr.as_ref().map(|m| m.desc) {
            // SAFETY: `dst` is covered by the live registration `op_mr`, kept until the get completes.
            self.tickets = unsafe {
                LibfabricAlloc::inner_get_ticketed_desc(
                    &self.alloc,
                    self.pe,
                    self.offset,
                    self.dst.as_mut_slice(),
                    Some(desc),
                )
            };
            self.spawned = true;
            return;
        }
        if let Some(pieces) = self.pieces.as_mut() {
            // SAFETY: `dst` is the caller's destination, owned by this future and written only by these pieces until
            // completion; `pe`/`offset`/its length lie in `alloc` (the `get_into_buffer` contract).
            unsafe {
                pieces.issue(
                    &self.alloc,
                    self.pe,
                    self.offset,
                    as_uninit_mut(self.dst.as_mut_slice()),
                )
            };
            self.spawned = true;
            return;
        }
        self.tickets = unsafe {
            // The staging block is registered scratch holding stale bytes: the get writes it through a
            // `MaybeUninit<T>` view, and `copy_out` reads it as `[T]` only after completion.
            match &self.staging {
                Some(staging) => LibfabricAlloc::inner_get_ticketed(
                    &self.alloc,
                    self.pe,
                    self.offset,
                    staging.as_mut_slice::<MaybeUninit<T>>(),
                ),
                None => LibfabricAlloc::inner_get_ticketed(
                    &self.alloc,
                    self.pe,
                    self.offset,
                    self.dst.as_mut_slice(),
                ),
            }
        };
        self.spawned = true;
    }

    // Only valid once the GET is known complete; staging drops here and
    // returns its block to the pool.
    fn copy_out(&mut self) {
        // the get has completed: its per-operation registration can go (before `dst` can be dropped)
        self.op_mr.take();
        if let Some(staging) = self.staging.take() {
            self.dst
                .as_mut_slice()
                .copy_from_slice(unsafe { staging.as_slice::<T>() });
        }
    }

    /// T-10: see `LibfabricPutFuture::abandon`.
    fn abandon(&mut self) {
        self.dst.leak();
        leak_staging(&mut self.staging);
        // T-10: leak the registration with the in-flight op (it must stay registered)
        let _ = self.op_mr.take().map(std::mem::ManuallyDrop::new);
        if let Some(pieces) = self.pieces.as_mut() {
            pieces.abandon();
        }
        self.tickets.clear();
    }

    /// LI-14: wait for every piece (or the one op) of the get.
    fn wait_ops(&mut self) -> Result<(), TicketWaitError> {
        match self.pieces.as_mut() {
            // SAFETY: as in `exec_op`; the same destination every time.
            Some(pieces) => unsafe {
                pieces.block(
                    &self.alloc,
                    self.pe,
                    self.offset,
                    as_uninit_mut(self.dst.as_mut_slice()),
                )
            },
            None => block_all(&self.tickets, &self.alloc.ofi, GET),
        }
    }

    pub(crate) fn block(mut self) {
        self.exec_op();
        let scheduler = self.scheduler.clone();
        scheduler.block_in_place(move || {
            if let Err(e) = self.wait_ops() {
                if e.in_flight() {
                    self.abandon();
                }
                panic!("{}", e.message(GET));
            }
            self.copy_out();
        })
    }
    pub(crate) fn spawn(mut self) -> LamellarTask<()> {
        self.exec_op();
        let counters = self.counters.clone();
        self.scheduler.clone().spawn_task(self, counters)
    }
}

#[pinned_drop]
impl<T: Remote, B: AsLamellarBuffer<T>> PinnedDrop for LibfabricGetIntoBufferFuture<T, B> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if !*this.spawned {
            RuntimeWarning::DroppedHandle("a RdmaHandle").print();
        }
        let waited = match this.pieces.as_ref() {
            Some(pieces) => pieces.wait_in_flight(&this.alloc.ofi, DROP_GET),
            None => wait_in_flight(this.tickets, &this.alloc.ofi, DROP_GET),
        };
        if let Err(e) = waited {
            if e.in_flight() {
                this.dst.leak();
                leak_staging(this.staging);
                // T-10: leak the registration with the in-flight op (it must stay registered)
                let _ = this.op_mr.take().map(std::mem::ManuallyDrop::new);
                if let Some(pieces) = this.pieces.as_mut() {
                    pieces.abandon();
                }
            }
            report_drop_error(e, DROP_GET);
        }
        // settled (or leaked above): close a per-operation registration before `dst` drops
        this.op_mr.take();
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> From<LibfabricGetIntoBufferFuture<T, B>>
    for RdmaGetIntoBufferHandle<T, B>
{
    fn from(f: LibfabricGetIntoBufferFuture<T, B>) -> RdmaGetIntoBufferHandle<T, B> {
        RdmaGetIntoBufferHandle {
            future: RdmaGetIntoBufferFuture::Libfabric(f),
        }
    }
}

impl<T: Remote, B: AsLamellarBuffer<T>> Future for LibfabricGetIntoBufferFuture<T, B> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.spawned {
            self.exec_op();
        }
        if self.pieces.is_some() {
            let this = &mut *self;
            let Some(pieces) = this.pieces.as_mut() else {
                unreachable!()
            };
            // SAFETY: as in `exec_op`; the same destination every time.
            return unsafe {
                pieces.poll(
                    &this.alloc,
                    this.pe,
                    this.offset,
                    as_uninit_mut(this.dst.as_mut_slice()),
                    cx,
                )
            };
        }
        match poll_all(&self.tickets, cx, GET) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(()) => {}
        }
        self.copy_out();
        Poll::Ready(())
    }
}

/// PUT with no completion handle. Registered sources and sources below the
/// inject size keep the original fire-and-forget semantics (rxm copies the
/// latter into its own buffers). A larger heap source is copied into registered
/// staging memory, which is parked on the `OptOfi` until the next `wait_all`
/// (the point the caller's `quiet` contract already requires the source to be
/// stable until), so the put stays asynchronous.
///
/// # Safety
/// `alloc` must be live and `pes` valid PEs of its group; `src` must stay valid for the duration of the call.
/// `src` must also not be written (locally or by RDMA) until the put completes (the caller's `wait_all`).
unsafe fn put_buffer_unmanaged_impl<T: Remote>(
    alloc: &LibfabricAlloc,
    pes: impl Iterator<Item = usize>,
    offset: usize,
    src: &MemregionRdmaInputInner<T>,
) {
    // SAFETY: this fn's contract: `src` is not written until the put completes (its only callers, the
    // `put_*buffer_unmanaged` impls, are unsafe fns whose `CommAllocRdma` contract requires it of their callers).
    let slice = unsafe { src.as_slice() };
    if src.is_registered() || std::mem::size_of_val(slice) < alloc.ofi.inject_size() {
        for pe in pes {
            // SAFETY: `alloc` is live and `pe` is a PE of its group (fn contract); `slice` is the live source slice borrowed from `src`.
            unsafe { LibfabricAlloc::inner_put(alloc, pe, offset, slice, false) };
        }
        return;
    }
    match alloc
        .ofi
        .staging_alloc(std::mem::size_of_val(slice), std::mem::align_of::<T>())
    {
        Some(staging) => {
            // SAFETY: `staging` was allocated with `size_of_val(slice)` bytes aligned for `T` and is exclusively held
            // here; it holds stale bytes, so it is viewed as `[MaybeUninit<T>]` and filled by `write_copy_of_slice`
            // before it is read as `[T]`.
            unsafe { staging.as_mut_slice::<MaybeUninit<T>>() }.write_copy_of_slice(slice);
            // SAFETY: same staging block as above, now fully initialized by `write_copy_of_slice`; the earlier `&mut`
            // slice is no longer used.
            let staged = unsafe { staging.as_slice::<T>() };
            for pe in pes {
                // SAFETY: `alloc` is live and `pe` is a PE of its group (fn contract); `staged` is the initialized staging block, kept alive until `park_staging` below.
                unsafe { LibfabricAlloc::inner_put(alloc, pe, offset, staged, false) };
            }
            alloc.ofi.park_staging(staging, None);
        }
        None => {
            for pe in pes {
                // SAFETY: `alloc` is live and `pe` is a PE of its group (fn contract); `slice` is the live source slice borrowed from `src`.
                unsafe { LibfabricAlloc::inner_put(alloc, pe, offset, slice, false) };
            }
        }
    }
}

/// Blocking GET into `dst`, routed through registered staging memory when
/// available so the provider never registers `dst` on the fly.
unsafe fn blocking_get_staged<T: Remote>(
    alloc: &LibfabricAlloc,
    pe: usize,
    offset: usize,
    dst: &mut [T],
    small: bool,
) {
    // SAFETY: forwards this fn's contract.
    if unsafe { blocking_get_pieces(alloc, pe, offset, as_uninit_mut(dst)) } {
        return;
    }
    let staging = alloc
        .ofi
        .staging_alloc(std::mem::size_of_val(dst), std::mem::align_of::<T>());
    // The staging block is registered scratch holding stale bytes, so the get writes it through a `MaybeUninit<T>`
    // view and it is read as `[T]` only after the blocking get has filled it.
    match &staging {
        Some(staging) => {
            // SAFETY: `staging` was allocated with `size_of_val(dst)` bytes aligned for `T` and is exclusively held
            // here; viewing it as `[MaybeUninit<T>]` asserts nothing about its contents.
            let target = unsafe { staging.as_mut_slice::<MaybeUninit<T>>() };
            // SAFETY: `alloc` is live and `pe` a PE of its group (fn contract); `target` is the exclusively held
            // staging block and the call blocks until completion.
            unsafe { get_blocking(alloc, pe, offset, target, small) };
        }
        // SAFETY: `alloc` is live and `pe` a PE of its group (fn contract); `dst` is a live, exclusively borrowed slice
        // and the call blocks until completion.
        None => unsafe { get_blocking(alloc, pe, offset, dst, small) },
    }
    if let Some(staging) = staging {
        // SAFETY: the blocking get above has completed (a failed get panics before returning) and filled the staging
        // block with the source PE's `T`s; the `MaybeUninit` view is no longer used.
        dst.copy_from_slice(unsafe { staging.as_slice::<T>() });
    }
}

/// LI-14: a blocking get too big for one pooled staging block, run piecewise (see [`StagedPieces`]). `false`: it fits
/// one block (or staging is off) and nothing was done.
///
/// # Safety
/// As [`LibfabricAlloc::inner_get`] with `blocking` set; `dst` is unregistered caller memory.
unsafe fn blocking_get_pieces<T: Remote>(
    alloc: &LibfabricAlloc,
    pe: usize,
    offset: usize,
    dst: &mut [MaybeUninit<T>],
) -> bool {
    let Some(mut pieces) = staged_pieces::<T>(alloc, pe, offset, dst.len()) else {
        return false;
    };
    // SAFETY: this fn's contract.
    if let Err(e) = unsafe { pieces.block(alloc, pe, offset, dst) } {
        if e.in_flight() {
            pieces.abandon();
        }
        panic!("{}", e.message(GET));
    }
    true
}

/// The blocking small or large inner get, for a destination of initialised `T`s or of uninitialised storage.
///
/// # Safety
/// As [`LibfabricAlloc::inner_get`], with `blocking` set.
unsafe fn get_blocking<U: Copy>(
    alloc: &LibfabricAlloc,
    pe: usize,
    offset: usize,
    target: &mut [U],
    small: bool,
) {
    if small {
        // SAFETY: this fn's contract is `inner_get_small`'s, with `blocking` set.
        unsafe { LibfabricAlloc::inner_get_small(alloc, pe, offset, target, true) };
    } else {
        // SAFETY: this fn's contract is `inner_get`'s, with `blocking` set.
        unsafe { LibfabricAlloc::inner_get(alloc, pe, offset, target, true) };
    }
}

/// GET into a `LamellarBuffer` with no completion handle. A registered
/// backing store (memregions, `CommSlice`) keeps the original fire-and-forget
/// semantics. A heap backing store is received into registered staging memory
/// that is parked on the `OptOfi`; the next `wait_all` copies the result into
/// the buffer (which the parked copy-out keeps alive) once the transfer is known
/// complete. If no staging block can be had the get is completed synchronously.
unsafe fn get_into_buffer_unmanaged_impl<T: Remote, B: AsLamellarBuffer<T>>(
    alloc: &LibfabricAlloc,
    pe: usize,
    offset: usize,
    mut dst: LamellarBuffer<T, B>,
) {
    if dst.is_registered() {
        // SAFETY: `alloc` is live and `pe` a PE of its group (fn contract); `dst` is registered and kept alive by the caller-owned buffer until the get completes.
        unsafe { LibfabricAlloc::inner_get(alloc, pe, offset, dst.as_mut_slice(), false) };
        return;
    }
    // LI-14: too big for one pooled block: done now, piecewise, instead of parking an exact-size block until
    // `wait_all` (completing early is allowed: the caller only learns of completion at `wait_all`).
    // SAFETY: forwards this fn's contract; `dst` is unregistered and owned here.
    if unsafe { blocking_get_pieces(alloc, pe, offset, as_uninit_mut(dst.as_mut_slice())) } {
        return;
    }
    match alloc.ofi.staging_alloc(
        std::mem::size_of_val(dst.as_slice()),
        std::mem::align_of::<T>(),
    ) {
        Some(staging) => {
            // SAFETY: `alloc` is live and `pe` a PE of its group (fn contract); `staging` is exclusively held, sized and aligned for `dst`, and parked below until the transfer completes.
            unsafe {
                LibfabricAlloc::inner_get(
                    alloc,
                    pe,
                    offset,
                    staging.as_mut_slice::<MaybeUninit<T>>(),
                    false,
                )
            };
            alloc.ofi.park_staging(
                staging,
                Some(Box::new(move |staging: &Staging| {
                    dst.as_mut_slice()
                        .copy_from_slice(unsafe { staging.as_slice::<T>() });
                })),
            );
        }
        // SAFETY: `alloc` is live and `pe` a PE of its group (fn contract); `dst` is a live exclusively borrowed slice.
        None => unsafe { blocking_get_staged(alloc, pe, offset, dst.as_mut_slice(), false) },
    }
}

impl CommAllocRdma for LibfabricAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        LibfabricPutFuture {
            my_pe: self.ofi.my_pe,
            alloc: self.clone(),
            offset,
            op: ProviderBuf::new(AllocOp::Put(pe, Box::new(src))),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            staging: None,
            tickets: Vec::new(),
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
        // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe method
        // upholds; `self` keeps the allocation live.
        unsafe { LibfabricAlloc::inner_put(self, pe, offset, std::slice::from_ref(&src), true) };
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        trace!(
            "put unamanaged dst: {pe}  offset: {offset} size_of<T> {}",
            std::mem::size_of::<T>()
        );
        // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe method
        // upholds; `self` keeps the allocation live.
        unsafe {
            // `src` is a stack local: only the inject path (< inject_size) copies it at
            // post time, so anything larger must complete before we return.
            let blocking = std::mem::size_of::<T>() >= self.ofi.inject_size();
            LibfabricAlloc::inner_put(self, pe, offset, std::slice::from_ref(&src), blocking);
        };
    }
    unsafe fn put_flag_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        // SAFETY: this method's `CommAllocRdma` contract, forwarded unchanged; `src` lives across the call.
        unsafe { LibfabricAlloc::inner_put_flag(self, pe, offset, &src) };
    }
    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        LibfabricPutFuture {
            my_pe: self.ofi.my_pe,
            alloc: self.clone(),
            offset,
            op: ProviderBuf::new(AllocOp::PutBuf(pe, src.into())),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            staging: None,
            tickets: Vec::new(),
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
        // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe method
        // upholds; `self` keeps the allocation live.
        unsafe {
            put_buffer_unmanaged_impl(self, std::iter::once(pe), offset, &src);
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
        LibfabricPutFuture {
            my_pe: self.ofi.my_pe,
            alloc: self.clone(),
            offset,
            op: ProviderBuf::new(AllocOp::PutAll(pes, Box::new(src))),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            staging: None,
            tickets: Vec::new(),
        }
        .into()
    }
    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize) {
        let ofi_inject_size = self.ofi.inject_size();
        for pe in self.all_pes() {
            // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe
            // method upholds; `self` keeps the allocation live.
            unsafe {
                LibfabricAlloc::inner_put(
                    self,
                    pe,
                    offset,
                    std::slice::from_ref(&src),
                    std::mem::size_of::<T>() >= ofi_inject_size, // stack src: see put_unmanaged
                );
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
        LibfabricPutFuture {
            my_pe: self.ofi.my_pe,
            alloc: self.clone(),
            offset,
            op: ProviderBuf::new(AllocOp::PutAllBuf(pes, src.into())),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            staging: None,
            tickets: Vec::new(),
        }
        .into()
    }
    unsafe fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) {
        let src = src.into();
        // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe method
        // upholds; `self` keeps the allocation live.
        unsafe {
            put_buffer_unmanaged_impl(self, self.all_pes().into_iter(), offset, &src);
        };
    }

    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        LibfabricGetFuture::new(self.clone(), scheduler, counters, pe, offset).into()
    }
    unsafe fn blocking_get<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        let mut val = MaybeUninit::<T>::uninit();
        let val_slice = std::slice::from_mut(&mut val);
        // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe method
        // upholds; `self` keeps the allocation live.
        unsafe { blocking_get_staged(self, pe, offset, val_slice, true) };
        // SAFETY: the blocking get above has returned, so every byte of `val` was written, by the local or same-node
        // copy or by the network get (straight into `val` or copied out of its staging block after completion). A
        // failed get does not return here: every error of the issue or of the wait panics in this backend, and a failed
        // transfer never counts as complete. So no unwritten byte is read; the bytes are the source PE's `T`, a valid
        // `T` by the caller's contract.
        unsafe { val.assume_init() }
        // let mut result = T::default();
        // let mut_result_slice = std::slice::from_mut(&mut result);
        // LibfabricSafeBasicAlloc::atomic_fetch_op_inner(
        //     self,
        //     pe,
        //     offset,
        //     &crate::lamellae::AtomicOp::Read,
        //     mut_result_slice,
        //     true,
        // )
        // .unwrap();
        // result
    }
    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        LibfabricGetBufferFuture::new(self.clone(), scheduler, counters, pe, offset, len).into()
    }
    unsafe fn blocking_get_buffer<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T> {
        let mut dst = Vec::<T>::with_capacity(len);
        // SAFETY: `pe`/`offset` are in range for this allocation (fn contract); the destination is the spare capacity
        // of `dst`, live and exclusively borrowed until the blocking get returns.
        unsafe {
            blocking_get_staged(
                self,
                pe,
                offset,
                &mut dst.spare_capacity_mut()[..len],
                false,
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
        LibfabricGetIntoBufferFuture::new(self.clone(), scheduler, counters, pe, offset, dst).into()
    }
    unsafe fn blocking_get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        mut dst: LamellarBuffer<T, B>,
    ) {
        if dst.is_registered() {
            // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe
            // method upholds; `self` keeps the allocation live.
            unsafe { LibfabricAlloc::inner_get(self, pe, offset, dst.as_mut_slice(), true) };
        } else {
            // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe
            // method upholds; `self` keeps the allocation live.
            unsafe { blocking_get_staged(self, pe, offset, dst.as_mut_slice(), false) };
        }
    }

    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) {
        // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe method
        // upholds; `self` keeps the allocation live.
        unsafe { get_into_buffer_unmanaged_impl(self, pe, offset, dst) };
    }
}

impl CommAllocRdma for OneSidedLibfabricAlloc {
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
            "put called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );

        LibfabricPutFuture {
            my_pe: self.alloc.ofi.my_pe,
            alloc: self.alloc.clone(),
            offset,
            op: ProviderBuf::new(AllocOp::Put(pe, Box::new(src))),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            staging: None,
            tickets: Vec::new(),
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
            "put_blocking called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe method
        // upholds; `self` keeps the allocation live.
        unsafe {
            LibfabricAlloc::inner_put(&self.alloc, pe, offset, std::slice::from_ref(&src), true)
        };
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        assert_eq!(
            pe, self.remote_pe,
            "put_unmanaged called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let ofi_inject_size = self.alloc.ofi.inject_size();
        // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe method
        // upholds; `self` keeps the allocation live.
        unsafe {
            LibfabricAlloc::inner_put(
                &self.alloc,
                pe,
                offset,
                std::slice::from_ref(&src),
                std::mem::size_of::<T>() >= ofi_inject_size, // stack src: see put_unmanaged
            );
        };
    }
    unsafe fn put_flag_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        assert_eq!(
            pe, self.remote_pe,
            "put_flag_unmanaged called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        // SAFETY: this method's `CommAllocRdma` contract, forwarded unchanged; `src` lives across the call.
        unsafe { LibfabricAlloc::inner_put_flag(&self.alloc, pe, offset, &src) };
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
            "put_buffer called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );

        LibfabricPutFuture {
            my_pe: self.alloc.ofi.my_pe,
            alloc: self.alloc.clone(),
            offset,
            op: ProviderBuf::new(AllocOp::PutBuf(pe, src.into())),
            spawned: false,
            scheduler: scheduler.clone(),
            counters,
            staging: None,
            tickets: Vec::new(),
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
            "put_buffer_unmanaged called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let src = src.into();
        // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe method
        // upholds; `self` keeps the allocation live.
        unsafe {
            put_buffer_unmanaged_impl(&self.alloc, std::iter::once(pe), offset, &src);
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
        unsafe { self.put_unmanaged(src, self.remote_pe, offset) };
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
        unsafe { self.put_buffer_unmanaged(src, self.remote_pe, offset) };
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
            "get called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricGetFuture::new(self.alloc.clone(), scheduler, counters, pe, offset).into()
    }
    unsafe fn blocking_get<T: Remote>(
        &self,
        _scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        assert_eq!(
            pe, self.remote_pe,
            "blocking_get called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut val = MaybeUninit::<T>::uninit();
        let val_slice = std::slice::from_mut(&mut val);
        // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe method
        // upholds; `self` keeps the allocation live.
        unsafe { blocking_get_staged(&self.alloc, pe, offset, val_slice, true) };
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
            "get_buffer called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricGetBufferFuture::new(self.alloc.clone(), scheduler, counters, pe, offset, len)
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
            "blocking_get_buffer called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        let mut dst = Vec::<T>::with_capacity(len);
        // SAFETY: `pe`/`offset` are in range for this allocation (fn contract); the destination is the spare capacity
        // of `dst`, live and exclusively borrowed until the blocking get returns.
        unsafe {
            blocking_get_staged(
                &self.alloc,
                pe,
                offset,
                &mut dst.spare_capacity_mut()[..len],
                false,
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
            "get_into_buffer called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        LibfabricGetIntoBufferFuture::new(self.alloc.clone(), scheduler, counters, pe, offset, dst)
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
            "blocking_get_into_buffer called on OneSidedLibfabricSafeBasicAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        if dst.is_registered() {
            // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe
            // method upholds; `self` keeps the allocation live.
            unsafe { LibfabricAlloc::inner_get(&self.alloc, pe, offset, dst.as_mut_slice(), true) };
        } else {
            // SAFETY: forwards the `CommAllocRdma` contract (range, access, sources) that the caller of this unsafe
            // method upholds; `self` keeps the allocation live.
            unsafe { blocking_get_staged(&self.alloc, pe, offset, dst.as_mut_slice(), false) };
        }
    }
    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) {
        assert_eq!(
            pe, self.remote_pe,
            "get_into_buffer_unmanaged called on OneSidedLibfabricAlloc with incorrect pe: {} expected pe: {}",
            pe, self.remote_pe
        );
        unsafe { get_into_buffer_unmanaged_impl(&self.alloc, pe, offset, dst) };
    }
}
