use std::{
    future::Future,
    mem::MaybeUninit,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering},
    },
    task::{Poll, Waker},
};

use event_listener::{Event, EventListener};

use crate::lamellae::comm::TRACKED_INFLIGHT;
use futures_util::task::AtomicWaker;

// use ucx1_sys::*;

use lamellar_ucx_sys::{
    UCS_PTR_IS_PTR, ucp_atomic_op_nbx, ucp_atomic_op_t, ucp_dt_make_contig, ucp_ep_close_nbx,
    ucp_ep_create, ucp_ep_flush_nbx, ucp_ep_h, ucp_ep_params, ucp_ep_params_field, ucp_err_handler,
    ucp_err_handling_mode_t, ucp_get_nbx, ucp_mem_h, ucp_op_attr_t, ucp_put_nbx,
    ucp_request_check_status, ucp_request_free, ucp_request_param_t, ucs_memory_type,
    ucs_sock_addr, ucs_status_ptr_t, ucs_status_t,
};

use parking_lot::Mutex;

use super::{error::Error, memory_region::RKey, worker::Worker};

use tracing::*;

/// Per-op completion signal for the D1 ticket/callback completion model. One `Ticket` is
/// created for every put/get/atomic nbx call that does not complete inline; a strong ref is
/// leaked into the op's `user_data` (see [`completion_cb`]) so UCX's own callback -- invoked
/// from inside `ucp_worker_progress`, never off-thread -- marks it done and frees the
/// underlying UCX request object. Nothing polls `ucp_request_check_status` for these ops
/// anymore; `is_done`/`register_waker` replace that spin.
struct Ticket {
    done: AtomicBool,
    status: Mutex<ucs_status_t>,
    /// D5: lock-free waker slot (was `Mutex<Option<Waker>>`) -- one less lock on the
    /// register/complete path, which is exactly the completion-signalling hot path this
    /// stage is trying to de-contend.
    waker: AtomicWaker,
    /// Owned scratch memory a call site needed UCX to write into (e.g. a discarded
    /// swap-result reply buffer) that must stay valid for exactly as long as this ticket is
    /// live -- i.e. until `completion_cb` fires, whether or not the local `UcxRequest`
    /// was dropped early (see `issue_ticketed`'s doc comment: the leaked `Arc<Ticket>` clone
    /// keeps this alive regardless). Never read back; just needs a stable address.
    _scratch: Option<Box<[u64; 2]>>,
}

impl Ticket {
    fn new(scratch: Option<Box<[u64; 2]>>) -> Arc<Self> {
        Arc::new(Ticket {
            done: AtomicBool::new(false),
            status: Mutex::new(ucs_status_t::UCS_INPROGRESS),
            waker: AtomicWaker::new(),
            _scratch: scratch,
        })
    }

    #[inline]
    fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    #[inline]
    fn status(&self) -> ucs_status_t {
        *self.status.lock()
    }

    /// Registers `waker`, then re-checks `done` to catch completion that landed between the
    /// caller's own check and this registration (missed-wakeup guard).
    fn register_waker(&self, waker: &Waker) -> bool {
        self.waker.register(waker);
        self.is_done()
    }

    /// Invoked exactly once: either by [`completion_cb`] (the op's `ucp_*_nbx` call returned a
    /// real in-progress request pointer) or synchronously by the issuing function itself (the
    /// call returned an immediate error pointer, so the callback will never fire).
    fn complete(&self, status: ucs_status_t) {
        *self.status.lock() = status;
        self.done.store(true, Ordering::Release);
        self.waker.wake();
    }
}

/// Completion callback wired via `UCP_OP_ATTR_FIELD_CALLBACK | UCP_OP_ATTR_FIELD_USER_DATA` on
/// every put/get/atomic nbx call below. `user_data` is the `Arc<Ticket>` pointer leaked by
/// [`issue`] via `Arc::into_raw` for that specific call; per the UCX contract for a request
/// that returns a real (non-NULL, non-error) pointer, this callback fires at most once, so
/// `Arc::from_raw` here reclaims exactly the one ref `issue` leaked -- no double-free, and no
/// leak as long as every call site that does *not* get a callback invocation (an immediate
/// NULL/error return from `ucp_*_nbx`) reclaims and drops its own leaked ticket instead of
/// relying on this callback (see [`issue`]).
///
/// `ucp_request_free` is called here, inside the callback: this mirrors UCX's own examples
/// (e.g. `ucp_client_server.c`'s send callbacks), which free the request object from within
/// its own completion callback -- a request is safe to free once its completion callback has
/// been invoked.
unsafe extern "C" fn completion_cb(
    request: *mut std::ffi::c_void,
    status: ucs_status_t,
    user_data: *mut std::ffi::c_void,
) {
    let ticket = unsafe { Arc::from_raw(user_data as *const Ticket) };
    ticket.complete(status);
    TRACKED_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
    unsafe { ucp_request_free(request) };
}

/// Completion callback for fire-and-forget ops ([`Endpoint::get_untracked`]): nobody observes the
/// result, so there is no ticket and no `user_data`; the callback only releases the request, which
/// UCX requires once an in-flight `ucp_*_nbx` request completes.
unsafe extern "C" fn free_request_cb(
    request: *mut std::ffi::c_void,
    _status: ucs_status_t,
    _user_data: *mut std::ffi::c_void,
) {
    unsafe { ucp_request_free(request) };
}

/// Local-completion state of a [`UcxRequest`], independent of the per-`Endpoint` epoch flush
/// used for remote-completion (see [`EpochFlush`]).
enum LocalState {
    /// No raw UCX request object at all: either the `ucp_*_nbx` call completed inline (`Ok`)
    /// or returned an immediate error pointer before any callback could fire (`Err`).
    Resolved(Result<(), Error>),
    /// A ticket-tracked in-flight request; resolved by [`completion_cb`].
    Pending(Arc<Ticket>),
    /// An untracked in-flight raw UCX request (see [`issue_raw`]): no `Ticket`/callback at all,
    /// just the raw `ucs_status_ptr_t` polled directly with `ucp_request_check_status`, exactly
    /// like plain `ucx_basic_lamellae`. Only produced for the synchronous unmanaged-put fast path,
    /// which always drives this to `Resolved` via `wait()` before the `UcxRequest` can be
    /// dropped -- unlike `Pending`, nothing else will ever free this request, so it must never
    /// be dropped while still in this state.
    RawPending(ucs_status_ptr_t),
}

/// Builds the `user_data`-leaking half of every ticket-based nbx call: leaks one strong ref of
/// a fresh [`Ticket`] and hands its raw pointer to `issue`, then resolves the trichotomy UCX's
/// `ucp_*_nbx` routines share (NULL / error pointer / real pending pointer) into a
/// [`LocalState`], reclaiming the leaked ticket itself whenever `completion_cb` will never be
/// invoked for this call.
fn issue_ticketed(
    scratch: Option<Box<[u64; 2]>>,
    issue: impl FnOnce(*mut std::ffi::c_void) -> ucs_status_ptr_t,
) -> LocalState {
    let ticket = Ticket::new(scratch);
    let leaked = Arc::into_raw(ticket.clone()) as *mut std::ffi::c_void;
    // Counted before issuing so a completion that fires on another thread right away cannot decrement first.
    TRACKED_INFLIGHT.fetch_add(1, Ordering::Relaxed);
    let request = issue(leaked);
    if request.is_null() {
        // Inline completion: per the UCX nbx contract, the callback is never invoked in this
        // case, so `completion_cb` will not reclaim `leaked` -- do it ourselves.
        unsafe { drop(Arc::from_raw(leaked as *const Ticket)) };
        TRACKED_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
        LocalState::Resolved(Ok(()))
    } else if UCS_PTR_IS_PTR(request) {
        LocalState::Pending(ticket)
    } else {
        // Immediate error: likewise no callback invocation coming.
        unsafe { drop(Arc::from_raw(leaked as *const Ticket)) };
        TRACKED_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
        LocalState::Resolved(Error::from_ptr(request))
    }
}

/// Unmanaged atomics whose `ucp_atomic_op_nbx` returned a request still in progress, so UCX had not necessarily read
/// the operand yet when the call returned (review F3 / UCX-ATOMDROP1). The operand lives in the op's ticket, so this
/// is safe now; the count shows how often the window is open. Logged at teardown (`debug`, target `ucx_amo`).
static UNMANAGED_AMO_PENDING: AtomicU64 = AtomicU64::new(0);

/// The number of unmanaged atomics that were still in flight when their issuing call returned (see
/// [`UNMANAGED_AMO_PENDING`]).
pub(crate) fn unmanaged_amo_pending() -> u64 {
    UNMANAGED_AMO_PENDING.load(Ordering::Relaxed)
}

/// A ticket scratch buffer holding a copy of an atomic's operand in word 0 (word 1 is free for a reply).
///
/// Review F3 / UCX-ATOMDROP1: UCX 1.20 does not promise to have read the operand when `ucp_atomic_op_nbx` returns a
/// request (`rma/amo_send.c`: the value is packed only on the fast path; a request queued as pending, on a lane still
/// wiring up, out of resources or waiting for a DCI, reads it later). The callers' operand is a box that an unmanaged
/// op frees on return, so UCX gets this copy instead, which the ticket keeps until the completion callback.
///
/// # Safety
/// `value` must be valid for reads of `size_of::<T>()` bytes, and `size_of::<T>()` must be at most 8.
unsafe fn operand_scratch<T>(value: *const T) -> Box<[u64; 2]> {
    let mut scratch: Box<[u64; 2]> = Box::new([0u64; 2]);
    debug_assert!(std::mem::size_of::<T>() <= 8);
    // SAFETY: the caller guarantees `value` is readable for `size_of::<T>()` (<= 8) bytes; word 0 of the fresh box is
    // 8 bytes and does not overlap it. Copied as bytes, so `value` needs no particular alignment.
    unsafe {
        std::ptr::copy_nonoverlapping(
            value.cast::<u8>(),
            scratch.as_mut_ptr().cast::<u8>(),
            std::mem::size_of::<T>(),
        )
    };
    scratch
}

/// Counts an unmanaged atomic whose request was still in flight when the issuing call returned (see
/// [`UNMANAGED_AMO_PENDING`]).
#[inline]
fn note_unmanaged_amo(local: &LocalState, managed: bool) {
    if !managed && matches!(local, LocalState::Pending(_)) {
        UNMANAGED_AMO_PENDING.fetch_add(1, Ordering::Relaxed);
    }
}

/// Smallest unmanaged put from registered memory that is issued without waiting for local completion.
/// Below this size UCX completes the put inline (no request to wait for); at and above it the request-based
/// completion of one put at a time caps throughput (about 1.4 GB/s at 32 KB with one thread), so the caller is
/// not made to wait and `wait_all`'s worker flush drains the puts instead.
pub(crate) const UNMANAGED_NOWAIT_MIN_BYTES: usize = 16 * 1024;

/// Bound on no-wait puts in flight, so one issuer cannot queue unbounded requests inside UCX.
const NOWAIT_MAX_INFLIGHT: isize = 1024;

/// No-wait puts currently in flight (bounded by [`NOWAIT_MAX_INFLIGHT`]).
static NOWAIT_INFLIGHT: AtomicIsize = AtomicIsize::new(0);

/// Completion callback for [`Endpoint::put_nowait`]: releases the request and the in-flight counts.
unsafe extern "C" fn put_nowait_cb(
    request: *mut std::ffi::c_void,
    _status: ucs_status_t,
    _user_data: *mut std::ffi::c_void,
) {
    unsafe { ucp_request_free(request) };
    NOWAIT_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
    TRACKED_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
}

/// Issues an nbx call with no completion callback wired at all -- no `UCP_OP_ATTR_FIELD_CALLBACK`,
/// no `UCP_OP_ATTR_FIELD_USER_DATA`, no `Ticket` allocation. Used only by the synchronous
/// unmanaged-put fast path, which always blocks on local completion (via [`UcxRequest::wait`])
/// immediately after issuing and so never needs a waker -- exactly the case plain `ucx_basic_lamellae`
/// handles by polling the raw request pointer directly. This skips the per-op `Arc<Ticket>`
/// allocation and callback indirection that [`issue_ticketed`] pays for on every op to support
/// async/managed completion, which the unmanaged case never uses.
fn issue_raw(issue: impl FnOnce() -> ucs_status_ptr_t) -> LocalState {
    let request = issue();
    if request.is_null() {
        LocalState::Resolved(Ok(()))
    } else if UCS_PTR_IS_PTR(request) {
        LocalState::RawPending(request)
    } else {
        LocalState::Resolved(Error::from_ptr(request))
    }
}

/// A managed put/atomic-store's remote-completion wait: which [`Endpoint`] to flush, and the
/// epoch target (see [`EpochFlush`]) that flush must reach before the op is remotely visible.
pub(crate) struct EpochWait {
    endpoint: Arc<Endpoint>,
    target: u64,
    /// Parked-on-`settled` registration of an async wait. Must outlive the poll that created it:
    /// dropping an `EventListener` unregisters it, so a listener held only as a local would never
    /// be woken by the flush's completion callback and the task would hang forever.
    listener: Option<EventListener>,
}

pub(crate) struct UcxRequest {
    local: LocalState,
    /// Only set while the request is in flight (needed to drive progress); a request that is already
    /// `Resolved` doesn't clone the worker, so inline-completed ops don't touch the shared refcount.
    worker: Option<Arc<Worker>>,
    epoch_wait: Option<EpochWait>,
}

unsafe impl Sync for UcxRequest {}
unsafe impl Send for UcxRequest {}

impl UcxRequest {
    /// Constructor for the [`issue_ticketed`] result (D1 callback-based completion).
    #[inline]
    fn new_pending_local(
        local: LocalState,
        worker: &Arc<Worker>,
        epoch_wait: Option<EpochWait>,
    ) -> Self {
        let worker = match local {
            LocalState::Resolved(_) => None,
            _ => Some(worker.clone()),
        };
        Self {
            local,
            worker,
            epoch_wait,
        }
    }

    /// Drives `self.local` to `Resolved`, returning `Pending{acquired}` if a ticket/raw
    /// request is still in flight. `acquired` says whether *this* call took the worker's
    /// progress lock (D5): callers hedge with a self-rewake/spin only when it's `false`,
    /// since a caller that got the lock already ran a capped `ucp_worker_progress` pass and
    /// can trust the ticket's registered waker (fired by `completion_cb` from whichever
    /// thread eventually processes the completion) instead of hammering progress via re-poll.
    ///
    /// `blocking` selects which of the worker's two progress primitives this call uses:
    /// `false` (async `poll_wait`) uses `try_progress`'s try-lock, since a `poll()` call must
    /// never block; `true` (synchronous `wait`) uses `progress_blocking`'s real blocking
    /// `lock()`, which is required for correctness here -- a pure try-lock-and-spin loop has
    /// no anti-starvation guarantee, and under heavy contention (many threads all spinning
    /// `try_progress` with no queuing) that produced a real livelock (every thread pegged at
    /// 100% CPU, zero forward progress) in an actual np=4 correctness run.
    fn poll_local(&mut self, waker: &Waker, blocking: bool) -> LocalPoll {
        let progress = |worker: &Worker| -> bool {
            if blocking {
                worker.progress_blocking(32);
                true
            } else {
                worker.try_progress(32)
            }
        };
        match &self.local {
            LocalState::Resolved(res) => LocalPoll::Ready(*res),
            LocalState::Pending(ticket) => {
                // Fast path.
                if ticket.is_done() {
                    let status = ticket.status();
                    let res = Error::from_status(status);
                    self.local = LocalState::Resolved(res);
                    return LocalPoll::Ready(res);
                }
                let acquired = progress(
                    self.worker
                        .as_ref()
                        .expect("in-flight request without a worker"),
                );
                if ticket.is_done() {
                    let status = ticket.status();
                    let res = Error::from_status(status);
                    self.local = LocalState::Resolved(res);
                    return LocalPoll::Ready(res);
                }
                // Missed-wakeup guard: register, then re-check in case completion_cb ran
                // (on another thread progressing the same worker) between the check above
                // and this registration.
                if ticket.register_waker(waker) {
                    let status = ticket.status();
                    let res = Error::from_status(status);
                    self.local = LocalState::Resolved(res);
                    return LocalPoll::Ready(res);
                }
                LocalPoll::Pending { acquired }
            }
            LocalState::RawPending(request) => {
                // No waker to register here -- there is no callback to wake it, so (like
                // plain `ucx_basic_lamellae`'s equivalent path) this relies on the caller re-polling,
                // which is exactly what `wait()`'s loop below does.
                let acquired = progress(
                    self.worker
                        .as_ref()
                        .expect("in-flight request without a worker"),
                );
                let request = *request;
                let status = unsafe { ucp_request_check_status(request.cast()) };
                if status == ucs_status_t::UCS_INPROGRESS {
                    LocalPoll::Pending { acquired }
                } else {
                    unsafe { ucp_request_free(request.cast()) };
                    let res = Error::from_status(status);
                    self.local = LocalState::Resolved(res);
                    LocalPoll::Ready(res)
                }
            }
        }
    }

    /// Non-blocking, single-shot-per-call version of `wait`. Caller must keep
    /// polling (e.g. via a waker) until this returns `Poll::Ready`.
    #[inline]
    pub(crate) fn poll_wait(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Error>> {
        match self.poll_local(cx.waker(), false) {
            LocalPoll::Pending { acquired } => {
                // D5/U3: only hedge with an immediate self-rewake when we couldn't take the
                // progress lock (someone else is already progressing this worker). If we did
                // take it and still aren't done, trust the ticket's registered waker instead
                // of hammering the executor with a re-poll that can't make progress anyway.
                if !acquired {
                    cx.waker().wake_by_ref();
                }
                Poll::Pending
            }
            LocalPoll::Ready(Err(e)) => Poll::Ready(Err(e)),
            LocalPoll::Ready(Ok(())) => match &mut self.epoch_wait {
                Some(ew) => {
                    let endpoint = ew.endpoint.clone();
                    endpoint.poll_wait_epoch(ew, cx)
                }
                None => Poll::Ready(Ok(())),
            },
        }
    }

    /// Blocks until the operation has completed locally: a get's data has landed in its destination, a put's
    /// source may be reused. Does not wait for a put's remote completion. For a future dropped while its operation
    /// is in flight, whose destination or source is freed right after (H-9). Free when already complete.
    pub(crate) fn wait_local(&mut self) -> Result<(), Error> {
        let noop_waker = Waker::noop();
        loop {
            if let LocalPoll::Ready(res) = self.poll_local(noop_waker, true) {
                return res;
            }
        }
    }

    pub(crate) fn wait(mut self) -> Result<(), Error> {
        // No waker in a blocking wait -- spin `poll_local` with a no-op waker, using the
        // worker's fair blocking progress lock (see `poll_local`'s doc comment for why this
        // must not be the async path's try-lock-and-spin).
        let noop_waker = Waker::noop();
        loop {
            match self.poll_local(noop_waker, true) {
                LocalPoll::Ready(res) => break res?,
                LocalPoll::Pending { .. } => {}
            }
        }
        if let Some(ew) = &mut self.epoch_wait {
            let endpoint = ew.endpoint.clone();
            endpoint.wait_epoch(ew)?;
        }
        Ok(())
    }
}

/// Result of [`UcxRequest::poll_local`] -- see its doc comment for the `acquired` semantics.
enum LocalPoll {
    Ready(Result<(), Error>),
    Pending { acquired: bool },
}

impl Drop for UcxRequest {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop UcxRequest");
        // LocalState::Pending is never dropped while still pending from any of this module's
        // call sites: `wait`/`poll_wait` always drive it to `Resolved` first. If a future
        // caller *did* drop a `Pending` ticket early, the leaked ticket ref is still safely
        // reclaimed by `completion_cb` whenever UCX gets around to firing it -- the ticket
        // itself has no borrowed state, so an unread completion is a missed wakeup, not UB.
        //
        // LocalState::RawPending is different: there is no callback to ever free it, so unlike
        // `Pending`, dropping it here would leak the underlying UCX request object. Every
        // call site drives it to `Resolved` via `wait()` before returning, so this should be
        // unreachable; assert it rather than silently leaking if that invariant is ever broken.
        debug_assert!(
            !matches!(self.local, LocalState::RawPending(_)),
            "UcxRequest dropped with a RawPending local completion still in flight -- leaked a UCX request"
        );
        trace!(target: "drop", "end drop UcxRequest");
    }
}

/// D2: per-`Endpoint` remote-completion tracking, replacing the whole-worker flush previously
/// used to wait for managed puts/atomic-stores to become visible on this PE.
///
/// `posted` is incremented by exactly one, strictly *after* `issue_ticketed` returns for the op
/// being reserved (never before) -- so a flush that reads `posted == s` is guaranteed every op
/// with epoch <= s was already posted to the NIC by the time the flush was issued. At most one
/// `ucp_ep_flush_nbx` is ever in flight per endpoint: concurrent waiters share it, and once it
/// completes, `flushed` is raised to the snapshot it covered.
///
/// Nobody polls the flush request. Its completion callback ([`epoch_flush_cb`]) runs from
/// whichever thread progresses the worker and does everything the completion means: it raises
/// `flushed`, clears `inflight` and wakes everything parked on `settled`. So a waiter -- an async
/// task or a thread blocked in [`Endpoint::wait_epoch`] -- only ever checks `flushed`, makes sure
/// a flush that covers it is in flight, and waits; none of them depends on another waiter being
/// scheduled, and a waiter that is dropped leaves nothing behind.
#[derive(Default)]
struct EpochFlush {
    posted: AtomicU64,
    flushed: AtomicU64,
    /// The epoch the flush currently in flight covers, `None` while no flush is in flight.
    inflight: Mutex<Option<u64>>,
    /// Set once a flush failed: this endpoint's remote completions can no longer be confirmed.
    failed: Mutex<Option<Error>>,
    settled: Event,
}

impl EpochFlush {
    /// Publishes the end of the flush that covered `covered`: `flushed` first, then `inflight` is
    /// cleared (a waiter that sees `inflight == None` must also see the flush's coverage, else it
    /// would start a redundant flush), then everything parked on `settled` is woken to recheck.
    fn finish_flush(&self, covered: u64, result: Result<(), Error>) {
        match result {
            Ok(()) => {
                self.flushed.fetch_max(covered, Ordering::AcqRel);
            }
            Err(e) => *self.failed.lock() = Some(e),
        }
        self.inflight.lock().take();
        self.settled.notify(usize::MAX);
    }
}

/// `user_data` of an epoch flush: keeps the flush's [`EpochFlush`] alive until the callback ran,
/// whatever happens to the endpoint in between.
struct EpochFlushCtx {
    epoch: Arc<EpochFlush>,
    covered: u64,
}

/// Completion callback of the endpoint's epoch flush (see [`EpochFlush`]); runs inside
/// `ucp_worker_progress`, like [`completion_cb`], and likewise frees the request.
unsafe extern "C" fn epoch_flush_cb(
    request: *mut std::ffi::c_void,
    status: ucs_status_t,
    user_data: *mut std::ffi::c_void,
) {
    let ctx = unsafe { Box::from_raw(user_data.cast::<EpochFlushCtx>()) };
    TRACKED_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
    unsafe { ucp_request_free(request) };
    ctx.epoch
        .finish_flush(ctx.covered, Error::from_status(status));
}

#[derive(Debug)]
pub(crate) struct Endpoint {
    pub(crate) worker: Arc<Worker>,
    pub(crate) handle: ucp_ep_h,
    epoch: Arc<EpochFlush>,
    /// Set by [`Endpoint::start_close`] (teardown closes every endpoint at once); `Drop` then has nothing to do.
    closed: AtomicBool,
}

unsafe impl Send for Endpoint {}
unsafe impl Sync for Endpoint {}

impl std::fmt::Debug for EpochFlush {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EpochFlush")
            .field("posted", &self.posted.load(Ordering::Relaxed))
            .field("flushed", &self.flushed.load(Ordering::Relaxed))
            .finish()
    }
}

impl Endpoint {
    pub(crate) fn new(worker: Arc<Worker>, remote_address: &[u8]) -> Result<Arc<Endpoint>, Error> {
        let params = ucp_ep_params {
            field_mask: (ucp_ep_params_field::UCP_EP_PARAM_FIELD_REMOTE_ADDRESS).0 as u64,
            address: remote_address.as_ptr().cast_mut().cast(),
            flags: 0,
            name: std::ptr::null(),
            conn_request: std::ptr::null_mut(),
            user_data: std::ptr::null_mut(),
            err_handler: ucp_err_handler {
                cb: None,
                arg: std::ptr::null_mut(),
            },
            err_mode: ucp_err_handling_mode_t::UCP_ERR_HANDLING_MODE_NONE,
            sockaddr: ucs_sock_addr {
                addr: std::ptr::null_mut(),
                addrlen: 0,
            },
            local_sockaddr: ucs_sock_addr {
                addr: std::ptr::null_mut(),
                addrlen: 0,
            },
        };
        let mut handle = MaybeUninit::uninit();
        // let lock_handle = worker.lock.lock();
        let status =
            unsafe { ucp_ep_create(worker.handle, &raw const params, handle.as_mut_ptr()) };
        Error::from_status(status)?;
        // let request_size = worker.request_size();
        // drop(lock_handle);

        let ep = Arc::new(Endpoint {
            worker,
            // request_size,
            handle: unsafe { handle.assume_init() },
            epoch: Arc::default(),
            closed: AtomicBool::new(false),
        });
        Ok(ep)
    }

    /// Issues one `ucp_ep_flush_nbx` on this endpoint covering every op posted so far, and records it in
    /// `inflight` (the caller holds that lock). Its completion callback publishes the result (see
    /// [`EpochFlush`]). Returns `true` when the flush finished before returning (nothing was outstanding, or
    /// it failed immediately): the callback will not run then, so the result is published here and the caller
    /// must wake the waiters once it has released the lock.
    fn start_flush(&self, inflight: &mut Option<u64>) -> bool {
        let covered = self.epoch.posted.load(Ordering::Acquire);
        let ctx = Box::into_raw(Box::new(EpochFlushCtx {
            epoch: self.epoch.clone(),
            covered,
        }));
        // Counted before issuing so a completion that fires on another thread right away cannot decrement first.
        TRACKED_INFLIGHT.fetch_add(1, Ordering::Relaxed);
        let request = unsafe {
            ucp_ep_flush_nbx(self.handle, &{
                let mut p: ucp_request_param_t = std::mem::zeroed();
                p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_CALLBACK as u32
                    | ucp_op_attr_t::UCP_OP_ATTR_FIELD_USER_DATA as u32;
                p.cb.send = Some(epoch_flush_cb);
                p.user_data = ctx.cast();
                p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                p
            })
        };
        if request.is_null() || !UCS_PTR_IS_PTR(request) {
            // Finished inline, or failed immediately: per the UCX nbx contract the callback is never invoked,
            // so reclaim the context here and publish the result ourselves (without the `inflight` lock, which
            // the caller holds: nothing was recorded in it).
            drop(unsafe { Box::from_raw(ctx) });
            TRACKED_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
            match Error::from_ptr(request) {
                Ok(()) => {
                    self.epoch.flushed.fetch_max(covered, Ordering::AcqRel);
                }
                Err(e) => *self.epoch.failed.lock() = Some(e),
            }
            true
        } else {
            *inflight = Some(covered);
            false
        }
    }

    /// One look at a wait's epoch: `Ok(true)` once it is covered. Otherwise makes sure a flush that will cover it
    /// is in flight (starting one when none is) and returns `Ok(false)`: the caller then waits for the flush's
    /// completion callback. An in-flight flush issued before the wait's op was posted does not cover it; the
    /// next look, after that flush completed, starts the one that does.
    fn epoch_step(&self, ew: &EpochWait) -> Result<bool, Error> {
        let epoch = &self.epoch;
        let covered = |target: u64| epoch.flushed.load(Ordering::Acquire) >= target;
        if covered(ew.target) {
            return Ok(true);
        }
        if let Some(e) = *epoch.failed.lock() {
            return Err(e);
        }
        let mut inflight = epoch.inflight.lock();
        // a finishing flush publishes `flushed` before it clears `inflight`, so look again under the lock
        if covered(ew.target) {
            return Ok(true);
        }
        if inflight.is_none() {
            let finished = self.start_flush(&mut inflight);
            drop(inflight);
            if finished {
                epoch.settled.notify(usize::MAX);
                if let Some(e) = *epoch.failed.lock() {
                    return Err(e);
                }
                return Ok(covered(ew.target));
            }
        }
        Ok(false)
    }

    /// Non-blocking: is epoch `ew.target` on this endpoint remotely visible yet? Shares the in-flight
    /// `ucp_ep_flush_nbx` with every other waiter (see [`EpochFlush`]) and parks on `settled`, which the flush's
    /// completion callback notifies. Each poll also takes one try-lock progress pass over the worker, like
    /// [`UcxRequest::poll_wait`]: nothing else is guaranteed to progress it.
    fn poll_wait_epoch(
        &self,
        ew: &mut EpochWait,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), Error>> {
        loop {
            // Listen BEFORE looking: a flush that completes after this point notifies the listener, so whatever the
            // look finds (nothing in flight, or a flush that does not cover this wait and so has to be followed by a
            // new one) cannot go stale unnoticed. Looking first and listening second loses the notification of a
            // flush that completes in between, and the wait then sleeps with nothing in flight to wake it.
            let mut listener = match ew.listener.take() {
                Some(l) => l,
                None => self.epoch.settled.listen(),
            };
            match self.epoch_step(ew) {
                Ok(true) => return Poll::Ready(Ok(())),
                Ok(false) => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
            let acquired = self.worker.try_progress(32);
            if self.epoch.flushed.load(Ordering::Acquire) >= ew.target
                || self.epoch.failed.lock().is_some()
            {
                continue;
            }
            match Pin::new(&mut listener).poll(cx) {
                Poll::Ready(()) => continue, // notified: look again
                Poll::Pending => {
                    ew.listener = Some(listener);
                    // as in `poll_wait`: when another thread holds the progress lock, hedge with a self-rewake
                    if !acquired {
                        cx.waker().wake_by_ref();
                    }
                    return Poll::Pending;
                }
            }
        }
    }

    /// Blocking twin of [`Endpoint::poll_wait_epoch`]: looks, then takes a blocking progress pass (the flush's
    /// completion callback runs inside it), until the epoch is covered. A real blocking pass rather than the
    /// try-lock of the async path: a pure try-lock-and-spin loop has no anti-starvation guarantee under heavy
    /// contention (see `Worker::progress_blocking`'s doc comment for the livelock this caused in a real np=4 run).
    fn wait_epoch(&self, ew: &mut EpochWait) -> Result<(), Error> {
        loop {
            if self.epoch_step(ew)? {
                return Ok(());
            }
            self.worker.progress_blocking(32);
        }
    }

    /// Issues one callback-less `ucp_put_nbx` (see [`issue_raw`]).
    fn put_raw(&self, buf: *const u8, size: usize, remote_addr: usize, rkey: &RKey) -> LocalState {
        issue_raw(|| unsafe {
            ucp_put_nbx(
                self.handle,
                buf.cast(),
                size as _,
                remote_addr as _,
                rkey.handle,
                std::ptr::from_ref(&{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FLAG_FAST_CMPL as u32;
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                }),
            )
        })
    }

    /// Stores a contiguous block of data into remote memory.
    /// blocking here means until the input buffer would be reusable
    /// not until the put has completed remotely
    ///
    /// D3: when `managed` is true, the source buffer belongs to a managed array/memregion
    /// allocation that the caller does not need back synchronously (the returned
    /// `UcxRequest`'s ticket -- not a synchronous wait here -- is what the caller polls/waits
    /// on for *local* completion, exactly like the pre-existing `managed_put`-gated worker flush
    /// already does for *remote* completion). Unmanaged puts (`managed = false`, e.g. a by-value
    /// put from a stack-local buffer) still block synchronously right here, since the source
    /// buffer may go out of scope the instant this function returns.
    pub(crate) fn put(
        self: &Arc<Self>,
        buf: *const u8,
        size: usize,
        remote_addr: usize,
        rkey: &RKey,
        managed: bool,
    ) -> Option<UcxRequest> {
        if !managed {
            // Unmanaged (this path is for sources that may not outlive the call -- registered sources
            // of at least `UNMANAGED_NOWAIT_MIN_BYTES` take `put_nowait` instead): block on local
            // completion right here, synchronously, and never need a waker. Skip the
            // ticket/callback machinery entirely (no UCP_OP_ATTR_FIELD_CALLBACK/USER_DATA, no
            // per-op Arc<Ticket> allocation) and just poll the raw UCX request directly, exactly
            // like plain `ucx_basic_lamellae` does -- this is the hot path for unmanaged bandwidth
            // benchmarks (e.g. put_bw), where the ticket allocation/locking was pure overhead.
            let local = self.put_raw(buf, size, remote_addr, rkey);
            UcxRequest::new_pending_local(local, &self.worker, None)
                .wait()
                .expect("Failed to wait for UcxRequest"); //ensures local buffer can be reused
            return None;
        }

        // Managed: skip the synchronous wait; hand the ticket back so the caller
        // (UcxPutFuture/block() in rdma.rs) resolves LOCAL completion lazily via
        // poll_wait/wait, which then falls through to a per-EP epoch flush wait for REMOTE
        // completion (D2). The epoch is reserved *after* `issue_ticketed` below has
        // returned, so the op is guaranteed already posted to the NIC by the time any flush
        // reads `posted`.
        //
        // A small put (a flag or acknowledgement) is fenced first: with PCIe relaxed ordering UCX writes remote
        // memory through a relaxed-order key, and a flush that returned does not guarantee that earlier bulk
        // writes to the same peer are visible before this one. `ucp_worker_fence` makes the next put per send
        // queue use the strict-order key. Bulk puts are not fenced (that costs them 3-4x).
        if size <= crate::config().ucx_fence_put_max {
            unsafe { lamellar_ucx_sys::ucp_worker_fence(self.worker.handle) };
        }
        let local = issue_ticketed(None, |user_data| unsafe {
            ucp_put_nbx(
                self.handle,
                buf.cast(),
                size as _,
                remote_addr as _,
                rkey.handle,
                std::ptr::from_ref(&{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    // D5 fix: no FAST_CMPL here. That flag tells UCX this op doesn't need
                    // per-request completion tracking, which is the opposite of what the
                    // callback/Ticket below relies on -- on real network transport (not the
                    // same-node path, which completes inline and never hits this combination)
                    // completion_cb was observed to essentially never fire when FAST_CMPL was
                    // set alongside it, hanging poll_wait/wait forever. See `get` below for the
                    // same fix; `issue_flush` and the atomic ops never set FAST_CMPL and were
                    // never affected.
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_CALLBACK as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_USER_DATA as u32;
                    p.cb.send = Some(completion_cb);
                    p.user_data = user_data;
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                }),
            )
        });
        let target = self.epoch.posted.fetch_add(1, Ordering::AcqRel) + 1;
        Some(UcxRequest::new_pending_local(
            local,
            &self.worker,
            Some(EpochWait {
                endpoint: self.clone(),
                target,
                listener: None,
            }),
        ))
    }

    /// Fire-and-forget put: issues without waiting for local completion. The source must stay valid
    /// until the next `wait_all` (whose worker flush covers remote completion). Does not set FAST_CMPL,
    /// which does not combine with a completion callback (see the D5 note in `put`).
    pub(crate) fn put_nowait(&self, buf: *const u8, size: usize, remote_addr: usize, rkey: &RKey) {
        // Backpressure: don't let one issuer queue unbounded requests inside UCX.
        while NOWAIT_INFLIGHT.load(Ordering::Relaxed) >= NOWAIT_MAX_INFLIGHT {
            self.worker.progress_blocking(32);
        }
        NOWAIT_INFLIGHT.fetch_add(1, Ordering::Relaxed);
        TRACKED_INFLIGHT.fetch_add(1, Ordering::Relaxed);
        let request = unsafe {
            ucp_put_nbx(
                self.handle,
                buf.cast(),
                size as _,
                remote_addr as _,
                rkey.handle,
                std::ptr::from_ref(&{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_CALLBACK as u32;
                    p.cb.send = Some(put_nowait_cb);
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                }),
            )
        };
        if !UCS_PTR_IS_PTR(request) {
            // Completed inline (NULL) or failed immediately: the callback will not run.
            NOWAIT_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
            TRACKED_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
            if !request.is_null() {
                Error::from_ptr(request).expect("put_nowait failed");
            }
        }
    }

    pub(crate) fn get(
        &self,
        buf: *const u8,
        size: usize,
        remote_addr: usize,
        rkey: &RKey,
    ) -> UcxRequest {
        self.get_with_memh(buf, size, remote_addr, rkey, std::ptr::null_mut())
    }

    /// A get into `buf`, which lies inside the memory registered as `memh` (null: not registered, UCX will register or
    /// copy it itself). With a handle UCX can use the buffer zero-copy straight away.
    pub(crate) fn get_with_memh(
        &self,
        buf: *const u8,
        size: usize,
        remote_addr: usize,
        rkey: &RKey,
        memh: ucp_mem_h,
    ) -> UcxRequest {
        let memh_mask = if memh.is_null() {
            0
        } else {
            ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMH as u32
        };
        let local = issue_ticketed(None, |user_data| unsafe {
            ucp_get_nbx(
                self.handle,
                buf as _,
                size as _,
                remote_addr as _,
                rkey.handle,
                std::ptr::from_ref(&{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    // D5 fix: no FAST_CMPL -- see the matching comment in `put`'s managed path.
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_CALLBACK as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_USER_DATA as u32
                        | memh_mask;
                    p.cb.send = Some(completion_cb);
                    p.user_data = user_data;
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p.memh = memh;
                    p
                }),
            )
        });
        UcxRequest::new_pending_local(local, &self.worker, None)
    }
    /// Fire-and-forget get for the unmanaged path: no `Ticket` (no `Arc`, no allocation, nothing the
    /// completion callback writes that the issuer later touches) and no per-op `UcxRequest`.
    /// Completion is observed only through the worker flush in `wait_all`. An immediate error is
    /// returned; an asynchronous failure is not reported (same as dropping a ticketed request).
    pub(crate) fn get_untracked(
        &self,
        buf: *const u8,
        size: usize,
        remote_addr: usize,
        rkey: &RKey,
    ) -> Result<(), Error> {
        let request = unsafe {
            ucp_get_nbx(
                self.handle,
                buf as _,
                size as _,
                remote_addr as _,
                rkey.handle,
                std::ptr::from_ref(&{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_CALLBACK as u32;
                    p.cb.send = Some(free_request_cb);
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                }),
            )
        };
        if request.is_null() || UCS_PTR_IS_PTR(request) {
            Ok(())
        } else {
            Error::from_ptr(request)
        }
    }

    pub(crate) fn atomic_op<T>(
        self: &Arc<Self>,
        op: ucp_atomic_op_t,
        value: *const T,
        remote_addr: usize,
        rkey: &RKey,
        managed: bool,
    ) -> Option<UcxRequest> {
        assert!(std::mem::size_of::<T>() == 8 || std::mem::size_of::<T>() == 4);
        // Review F3: UCX gets a copy of the operand that the ticket owns, not the caller's (freed on return when
        // unmanaged); see `operand_scratch`.
        // SAFETY: `value` points to a live `T` for this call (the callers pass a reference into their op), and `T` is
        // 4 or 8 bytes (asserted above).
        let scratch = unsafe { operand_scratch(value) };
        let operand = scratch.as_ptr();
        let local = issue_ticketed(Some(scratch), |user_data| unsafe {
            ucp_atomic_op_nbx(
                self.handle,
                op,
                operand.cast(),
                1 as _,
                remote_addr as _,
                rkey.handle,
                &{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_DATATYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_CALLBACK as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_USER_DATA as u32;
                    p.cb.send = Some(completion_cb);
                    p.datatype = ucp_dt_make_contig(std::mem::size_of::<T>() as _);
                    p.user_data = user_data;
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                },
            )
        });
        let epoch_wait = if managed {
            let target = self.epoch.posted.fetch_add(1, Ordering::AcqRel) + 1;
            Some(EpochWait {
                endpoint: self.clone(),
                target,
                listener: None,
            })
        } else {
            None
        };
        note_unmanaged_amo(&local, managed);
        let req = UcxRequest::new_pending_local(local, &self.worker, epoch_wait);
        if managed { Some(req) } else { None }
    }

    pub(crate) fn atomic_get<T>(
        &self,
        zero: *const T,
        reply_buf: *mut T,
        remote_addr: usize,
        rkey: &RKey,
    ) -> UcxRequest {
        assert!(std::mem::size_of::<T>() == 8 || std::mem::size_of::<T>() == 4);
        // println!("Val: {value:?}");
        // let zero: MaybeUninit<T> = MaybeUninit::uninit();
        let local = issue_ticketed(None, |user_data| unsafe {
            ucp_atomic_op_nbx(
                self.handle,
                ucp_atomic_op_t::UCP_ATOMIC_OP_ADD,
                zero.cast(),
                1 as _,
                remote_addr as _,
                rkey.handle,
                &{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_DATATYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_REPLY_BUFFER as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_CALLBACK as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_USER_DATA as u32;
                    p.cb.send = Some(completion_cb);
                    p.datatype = ucp_dt_make_contig(std::mem::size_of::<T>() as _);
                    p.user_data = user_data;
                    p.reply_buffer = reply_buf.cast();
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                },
            )
        });
        UcxRequest::new_pending_local(local, &self.worker, None)
    }
    pub(crate) fn atomic_swap<T>(
        self: &Arc<Self>,
        // buf: *const u8,
        value: *const T,
        remote_addr: usize,
        rkey: &RKey,
        managed: bool,
    ) -> Option<UcxRequest> {
        assert!(std::mem::size_of::<T>() == 8 || std::mem::size_of::<T>() == 4);
        // println!("Val: {value:?}");
        // D5 fix: the swapped-out old value is discarded by every caller (this is only used
        // for AtomicArray's plain "write" op), but UCX still writes it into `reply_buffer` on
        // completion. This used to point at a single process-wide `static`
        // (`ATOMIC_PUT_TMP`), shared by every concurrent atomic_swap across every PE/endpoint
        // in the process -- with `wait_all` posting many of these at once, that's dozens of
        // in-flight `ucp_atomic_op_nbx` calls all writing their completion result into the
        // same 8 bytes simultaneously. Give each call its own scratch buffer instead, kept
        // alive by the `Ticket` (not the `UcxRequest`, which can be dropped before
        // completion on the unmanaged path) for exactly as long as the op is in flight.
        //
        // Review F3: the operand is copied into word 0 of the same scratch for the same reason (the caller's operand
        // is freed on return when unmanaged, and UCX may read it later); the reply goes to word 1.
        // SAFETY: `value` points to a live `T` for this call, and `T` is 4 or 8 bytes (asserted above).
        let mut scratch = unsafe { operand_scratch(value) };
        let words = scratch.as_mut_ptr();
        let operand = words.cast_const();
        // SAFETY: word 1 of the two-word scratch (in bounds); u64 alignment suits a 4- or 8-byte `T`.
        let reply_buf = unsafe { words.add(1) }.cast::<T>();
        let local = issue_ticketed(Some(scratch), |user_data| unsafe {
            ucp_atomic_op_nbx(
                self.handle,
                ucp_atomic_op_t::UCP_ATOMIC_OP_SWAP,
                operand.cast(),
                1 as _,
                remote_addr as _,
                rkey.handle,
                &{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_DATATYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_REPLY_BUFFER as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_CALLBACK as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_USER_DATA as u32;
                    p.cb.send = Some(completion_cb);
                    p.datatype = ucp_dt_make_contig(std::mem::size_of::<T>() as _);
                    p.user_data = user_data;
                    p.reply_buffer = reply_buf.cast();
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                },
            )
        });
        let epoch_wait = if managed {
            let target = self.epoch.posted.fetch_add(1, Ordering::AcqRel) + 1;
            Some(EpochWait {
                endpoint: self.clone(),
                target,
                listener: None,
            })
        } else {
            None
        };
        note_unmanaged_amo(&local, managed);
        let req = UcxRequest::new_pending_local(local, &self.worker, epoch_wait);
        if managed { Some(req) } else { None }
    }

    pub(crate) fn atomic_compare_swap<T>(
        &self,
        compare: *const T,
        reply_buf: *mut T,
        remote_addr: usize,
        rkey: &RKey,
    ) -> UcxRequest {
        assert!(std::mem::size_of::<T>() == 8 || std::mem::size_of::<T>() == 4);
        let local = issue_ticketed(None, |user_data| unsafe {
            ucp_atomic_op_nbx(
                self.handle,
                ucp_atomic_op_t::UCP_ATOMIC_OP_CSWAP,
                compare.cast(),
                1 as _,
                remote_addr as _,
                rkey.handle,
                &{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_DATATYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_REPLY_BUFFER as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_CALLBACK as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_USER_DATA as u32;
                    p.cb.send = Some(completion_cb);
                    p.datatype = ucp_dt_make_contig(std::mem::size_of::<T>() as _);
                    p.user_data = user_data;
                    p.reply_buffer = reply_buf.cast();
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                },
            )
        });
        UcxRequest::new_pending_local(local, &self.worker, None)
    }

    pub(crate) fn atomic_fetch_op<T>(
        &self,
        op: ucp_atomic_op_t,
        value: *const T,
        reply_buf: *mut T,
        remote_addr: usize,
        rkey: &RKey,
    ) -> UcxRequest {
        assert!(std::mem::size_of::<T>() == 8 || std::mem::size_of::<T>() == 4);
        let local = issue_ticketed(None, |user_data| unsafe {
            ucp_atomic_op_nbx(
                self.handle,
                op,
                value.cast(),
                1 as _,
                remote_addr as _,
                rkey.handle,
                &{
                    let mut p: ucp_request_param_t = std::mem::zeroed();
                    p.op_attr_mask = ucp_op_attr_t::UCP_OP_ATTR_FIELD_DATATYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_REPLY_BUFFER as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_MEMORY_TYPE as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_CALLBACK as u32
                        | ucp_op_attr_t::UCP_OP_ATTR_FIELD_USER_DATA as u32;
                    p.cb.send = Some(completion_cb);
                    p.datatype = ucp_dt_make_contig(std::mem::size_of::<T>() as _);
                    p.user_data = user_data;
                    p.reply_buffer = reply_buf.cast();
                    p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                    p
                },
            )
        });
        UcxRequest::new_pending_local(local, &self.worker, None)
    }
}

impl Endpoint {
    /// Starts closing this endpoint (`ucp_ep_close_nbx`, FLUSH mode as in `Drop`) without waiting for it, and marks it
    /// closed so that `Drop` does nothing. Returns the close request when the close did not complete inline; the caller
    /// progresses the worker until it completes and then frees it. An immediate error is returned as `Err`.
    ///
    /// Review F8: teardown used to close the K×N endpoints one at a time in `Drop`, each waiting for its own flush.
    ///
    /// # Safety
    /// No operation may be issued on this endpoint afterwards (its UCX handle is being destroyed), and it must be
    /// called at most once.
    pub(crate) unsafe fn start_close(&self) -> Result<Option<ucs_status_ptr_t>, Error> {
        let was_closed = self.closed.swap(true, Ordering::AcqRel);
        debug_assert!(!was_closed, "Endpoint::start_close called twice");
        if was_closed {
            return Ok(None);
        }
        // SAFETY: `ucp_request_param_t` is a plain C struct, and all-zero (no optional field set) is its default.
        let mut param: ucp_request_param_t = unsafe { std::mem::zeroed() };
        param.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
        // SAFETY: `self.handle` is a live endpoint (not closed before, checked above) and the caller guarantees no
        // further use; a param with only the memory type set is the default (FLUSH) close, as in `Drop`.
        let request = unsafe { ucp_ep_close_nbx(self.handle, &raw const param) };
        if request.is_null() {
            Ok(None)
        } else if UCS_PTR_IS_PTR(request) {
            Ok(Some(request))
        } else {
            Error::from_ptr(request).map(|()| None)
        }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop Endpoint");
        if *self.closed.get_mut() {
            // closed at teardown by `start_close`, together with every other endpoint
            trace!(target: "drop", "end drop Endpoint (already closed)");
            return;
        }
        // println!("dropping endpoint");
        debug!("Dropping Endpoint");
        unsafe {
            let request = ucp_ep_close_nbx(self.handle, &{
                let mut p: ucp_request_param_t = std::mem::zeroed();
                p.memory_type = ucs_memory_type::UCS_MEMORY_TYPE_HOST;
                p
            });
            if request.is_null() {
                // println!("Close return null");
            } else if UCS_PTR_IS_PTR(request) {
                loop {
                    // Blocking wait (Drop is inherently synchronous): use the fair blocking
                    // lock, not try_progress -- a pure try-lock-and-spin loop has no
                    // anti-starvation guarantee under heavy contention (see
                    // `Worker::progress_blocking`'s doc comment).
                    self.worker.progress_blocking(32);
                    if UCS_PTR_IS_PTR(request) {
                        // println!("Close request in progress");
                        if ucp_request_check_status(request.cast()) != ucs_status_t::UCS_INPROGRESS
                        {
                            // println!("Close request completed");
                            break;
                        }
                    }
                }
                ucp_request_free(request.cast());
                // println!("Close request freed");
            } else {
                // println!("Close error");
                let _ = Error::from_ptr(request);
            }
        };
        trace!(target: "drop", "end drop Endpoint");
    }
}

// unsafe extern "C" fn cb(request: *mut std::ffi::c_void, _status: ucs_status_t) {
//     // This is a placeholder for the callback function.
//     // In practice, you would implement the logic to handle the completion of the request.
//     // For example, you might wake up a thread or signal an event.
//     unsafe { ucp_request_free(request as _) };
// }
