//! The communication layer shared by every backend: allocations, and the handles of one-sided (RDMA), atomic and
//! collective operations.
//!
//! # Each op is posted once (OP-REPOST1)
//!
//! **Invariant: an operation is posted exactly once per handle.** A handle (`AtomicOpHandle`, `RdmaGetHandle`,
//! `Collective*OpHandle`, ...) wraps one backend future, and that future posts its operation (the put, get, atomic or
//! collective) the first time any of `poll`, `block` or `spawn` reaches it, and never again. Whatever reaches it later
//! waits for the operation already in flight.
//!
//! Before this rule, a handle polled once (the op posted, `Pending`) and then blocked on, or spawned, posted the op a
//! second time: atomics were applied twice, a put's first staging buffer was freed while the provider still read it,
//! a get read twice into the same buffer, and a collective posted twice on one PE mismatched (or hung) every later
//! collective of the team.
//!
//! How it holds:
//! - Every backend future posts only from its posting function (`exec_op`, `exec_at`, `start`, or for the ucx staged
//!   gets `issue`). That function returns at once when the future's `spawned` (`started`, `issued`) flag is set, and
//!   sets it when it posts. `poll`, `block` and `spawn` all call it, so the second call of any combination is a
//!   no-op. The flag is only ever set by the posting function, or right after it by its caller.
//! - The wait after the post is the same either way: the future keeps what the post produced (tickets, requests, the
//!   collective's in-flight state) until it has observed completion, so `block` after a `Pending` poll waits on that
//!   (on libfabric, a collective that `poll` posted is waited for through its `CollInFlight` ticket, or by the
//!   blocking `quiesce` in the default `fence` mode; see `CollInFlight::block_ticket`).
//! - A handle whose `poll` returned `Ready` has handed out its output and becomes `Done`: its backend future is
//!   dropped (it has completed, so nothing is still in flight), and a later `block`, `spawn` or `poll` panics with
//!   [`already_completed`]'s message instead of reaching a backend future whose output, or whose op, is gone. Before,
//!   such a call ran the op again on some backends, or returned an empty `Vec`.
//! - `block` and `spawn` take the handle by value, so neither can be followed by anything.
//!
//! The array operation handles (`array::operations::handle`) follow the same rule on top of these.

pub(crate) mod alloc;
pub(crate) mod atomic;
#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric",
    feature = "enable-ucx-basic",
    feature = "enable-ucx"
))]
pub(crate) mod atomic_domain;
pub(crate) mod collective;
pub(crate) mod error;
#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric",
    feature = "enable-rofi-c"
))]
pub(crate) mod ofi_mr_cache;
pub(crate) mod rdma;
pub(crate) mod slice;
#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric",
    feature = "enable-ucx-basic",
    feature = "enable-ucx"
))]
pub(crate) mod staging;
#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric"
))]
pub(crate) mod staging_rt;
#[cfg(any(feature = "enable-ucx-basic", feature = "enable-ucx"))]
pub(crate) mod ucx_setup;
#[cfg(any(feature = "enable-ucx-basic", feature = "enable-ucx"))]
pub(crate) mod ucx_staging;

pub(crate) use alloc::*;
pub(crate) use atomic::*;
pub(crate) use error::*;
pub(crate) use rdma::*;
pub(crate) use slice::*;

use super::Backend;
pub use rdma::Remote;

#[cfg(feature = "enable-libfabric-basic")]
use crate::lamellae::libfabric_basic_lamellae::comm::LibfabricBasicComm;

#[cfg(feature = "enable-libfabric")]
use crate::lamellae::libfabric_lamellae::comm::LibfabricComm;

#[cfg(feature = "enable-libfabric-safe-basic")]
use crate::lamellae::libfabric_safe_basic_lamellae::comm::LibfabricSafeBasicComm;

#[cfg(feature = "enable-rofi-c")]
use crate::lamellae::rofi_c_lamellae::comm::RofiCComm;
use crate::lamellae::shmem_lamellae::comm::ShmemComm;
#[cfg(feature = "enable-ucx-basic")]
use crate::lamellae::ucx_basic_lamellae::comm::UcxBasicComm;
#[cfg(feature = "enable-ucx")]
use crate::lamellae::ucx_lamellae::comm::UcxComm;
use crate::lamellae::{
    AllocationType, SerializedData, collective::ReduceOp, local_lamellae::comm::LocalComm,
    shmem_dist_emu_lamellae::comm::ShmemDistEmuComm,
};

use enum_dispatch::enum_dispatch;
use std::sync::Arc;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CmdQStatus {
    Active = 1,
    Finished = 2,
    ShuttingDown = 3,
    Panic = 4,
}

pub(crate) enum CollectiveOpKind {
    Barrier,
    Broadcast,
    AllToAll,
    #[allow(dead_code)]
    // ReduceOp payload only read by libfabric/ucx-family collective_avail impls
    AllReduce(ReduceOp),
    AllGather,
    #[allow(dead_code)]
    // ReduceOp payload only read by libfabric/ucx-family collective_avail impls
    ReduceScatter(ReduceOp),
    #[allow(dead_code)]
    // ReduceOp payload only read by libfabric/ucx-family collective_avail impls
    Reduce(ReduceOp),
    Scatter,
    Gather,
}

#[enum_dispatch(CommMem, CommShutdown, CommInfo, CommProgress)]
#[derive(Debug)]
pub(crate) enum Comm {
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic(LibfabricBasicComm),
    #[cfg(feature = "enable-libfabric")]
    Libfabric(LibfabricComm),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic(LibfabricSafeBasicComm),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic(UcxBasicComm),
    #[cfg(feature = "enable-ucx")]
    Ucx(UcxComm),
    #[cfg(feature = "enable-rofi-c")]
    RofiC(RofiCComm),
    ShmemDistEmu(ShmemDistEmuComm),
    Shmem(ShmemComm),
    Local(LocalComm),
}

impl Comm {
    //#[tracing::instrument(skip(self), level = "debug")]
    pub(crate) fn new_serialized_data(
        self: &Arc<Comm>,
        size: usize,
    ) -> Result<SerializedData, anyhow::Error> {
        // trace!("new serialized data");
        SerializedData::new(self.clone(), size)
    }
}

#[enum_dispatch]
pub(crate) trait CommShutdown {
    /// Local cleanup when the process is about to end after a panic (reached through `LamellaeShutdown::force_deinit`).
    /// It runs while the PE is going down, so it must not panic, must not block, and must not wait for, or talk to,
    /// other PEs (they may be gone): only things this process owns that would outlive it.
    fn force_shutdown(&self);
}

#[enum_dispatch]
pub(crate) trait CommMem {
    fn alloc(
        &self,
        size: usize,
        alloc: AllocationType,
        align: usize,
    ) -> error::AllocResult<CommAlloc>;

    fn rt_alloc(&self, size: usize, align: usize) -> error::AllocResult<CommAlloc>;
    /// Like `rt_alloc`, but contents are unspecified; for buffers the caller fully overwrites.
    fn rt_alloc_uninit(&self, size: usize, align: usize) -> error::AllocResult<CommAlloc> {
        self.rt_alloc(size, align)
    }

    /// Collectively register `len` bytes at `ptr` (memory the caller owns, e.g. its data segment)
    /// so that peers can target it with RDMA. Every PE must call this in the same order; each PE
    /// may pass a different `ptr`. The returned allocation never frees the memory. Offsets into
    /// the allocation are relative to each PE's own `ptr`.
    fn register_external(&self, _ptr: *mut u8, _len: usize) -> error::AllocResult<CommAlloc> {
        Err(error::AllocError::Unsupported("register_external"))
    }
    fn rt_check_alloc(&self, size: usize, align: usize) -> bool;
    fn mem_occupied(&self) -> usize;
    fn alloc_pool(&self, min_size: usize);
    fn num_pool_allocs(&self) -> usize;
    fn print_pools(&self);
    // this translates a remote address to a local address
    fn local_addr(&self, remote_pe: usize, remote_addr: usize) -> CommAllocAddr;
    // this creates a CommAlloc from a remote PE and remote address that represents a one-sided allocation
    // we can only perform rdma operations to remote_pe using this allocation
    fn one_sided_alloc_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
        num_bytes: usize,
    ) -> CommAlloc;

    // this translates a remote address to its local allocation + offset within that allocation
    // we need this to support onesided allocations that arrive at remote node
    fn local_alloc_and_offset_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
    ) -> (CommAlloc, usize);

    // think of this as Box::from_raw, it takes a raw local address and returns the CommAlloc that contains it
    // this does not not increment the ref count of the CommAlloc, this should be matched to a alloc.leak() call typically
    // we need this to enable appropriate freeing of serialized active message data after it has been processed at a remote PE
    // or for use in reconstructing a Darc<LamellarTeamRT> from a raw pointer
    fn local_rt_alloc_from_local_addr(&self, addr: usize) -> error::AllocResult<CommAlloc>;

    // this translates a local address to a remote address
    fn remote_addr(&self, remote_pe: usize, local_addr: usize) -> CommAllocAddr;

    // this checks for an allocation at the given address and returns it if it exists incrementing the ref count
    fn get_alloc_cloned(&self, addr: CommAllocAddr) -> error::AllocResult<CommAlloc>;
}

/// Ticketed operations (completed by a callback or a CQ entry) currently in flight on the active backend. A
/// backend that overrides `CommProgress::background_flush` with [`background_progress_due`] increments this when
/// it issues such an operation and decrements it when it completes.
#[cfg(any(feature = "enable-libfabric", feature = "enable-ucx"))]
pub(crate) static TRACKED_INFLIGHT: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(0);

/// Whether the receive loop's background progress call should run now: always while a tracked operation is in
/// flight (futures waiting on it rely on this loop), otherwise at most once per millisecond, which keeps wireup
/// and target-side work going without contending with issuing threads for the progress lock.
#[cfg(any(feature = "enable-libfabric", feature = "enable-ucx"))]
pub(crate) fn background_progress_due() -> bool {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    const FLOOR_NS: u64 = 1_000_000;
    if TRACKED_INFLIGHT.load(Ordering::Relaxed) > 0 {
        return true;
    }
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    static LAST: AtomicU64 = AtomicU64::new(0);
    // look at the clock on one call in eight only (this runs once per receive-loop iteration, every few microseconds)
    static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if CALLS.fetch_add(1, Ordering::Relaxed) & 7 != 0 {
        return false;
    }
    let now = START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_nanos() as u64
        + 1;
    if now.saturating_sub(LAST.load(Ordering::Relaxed)) < FLOOR_NS {
        return false;
    }
    LAST.store(now, Ordering::Relaxed);
    true
}

/// Called once per iteration of every blocking wait for a collective (UCC requests, libfabric collective counters).  With the
/// single-thread executor a PE has one thread, so a PE spinning in a collective would never run the task that serves incoming
/// messages, and a PE that is still waiting for an answer from it would never arrive at the collective (a deadlock in any
/// program that enters a collective while a peer still needs this PE to answer a message).  The callback runs one scheduler
/// task per spin so that the PE keeps serving; it is installed by [`install_blocking_progress`] and is a no-op otherwise.
///
/// The task it runs is whatever the executor picks next, on top of the waiting collective.  The blocking waits that such a
/// task can reach (a Darc drop's barrier, one-sided completions) therefore must not wait for collectives: they use
/// `wait_rma`, not `wait`.
static BLOCKING_PROGRESS: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> =
    std::sync::OnceLock::new();

/// Install the blocking-wait callback for the single-thread executor (the other executors have other threads that serve
/// messages while one thread waits).
#[allow(dead_code)]
pub(crate) fn install_blocking_progress(scheduler: &std::sync::Arc<crate::scheduler::Scheduler>) {
    if scheduler.is_single_thread() {
        let sched = std::sync::Arc::downgrade(scheduler);
        let _ = BLOCKING_PROGRESS.set(Box::new(move || {
            if let Some(s) = sched.upgrade() {
                s.exec_task();
            }
        }));
    }
}

#[inline]
#[allow(dead_code)]
pub(crate) fn blocking_progress() {
    if let Some(f) = BLOCKING_PROGRESS.get() {
        f();
    }
}

/// One step of a spin-wait that waits for other PEs: with the single-thread executor run one scheduler task (see
/// [`blocking_progress`]) so the PE keeps serving incoming messages, with any other executor yield the core (the other
/// threads serve the messages).
#[inline]
#[allow(dead_code)]
pub(crate) fn serve_or_yield() {
    match BLOCKING_PROGRESS.get() {
        Some(f) => f(),
        None => std::thread::yield_now(),
    }
}

#[enum_dispatch]
pub(crate) trait CommProgress {
    fn flush_all(&self);
    fn thread_flush(&self) {
        self.flush_all();
    }
    /// The progress call made by the command queue's receive loop. A backend that knows it has nothing in
    /// flight may skip it.
    fn background_flush(&self) {
        self.thread_flush();
    }
    /// Wait for this PE's outstanding one-sided operations (puts, gets, atomics).  On UCX this has always excluded
    /// collectives; on the libfabric backends it now does too (it used to also drain collectives), so it is safe to call from a
    /// task that runs while a collective wait is being served.
    fn wait_all(&self);
    fn thread_wait(&self) {
        self.wait_all();
    }
    /// Wait for everything outstanding: one-sided operations AND collectives.  For shutdown, dropping a team and anything that
    /// frees memory a collective may still be using.  Not for code that can run inside a collective wait.
    fn quiesce(&self) {
        self.wait_all();
    }
    fn barrier(&self);
}

/// Which coherence domain a backend's remote atomics live in.
///
/// Remote atomics executed by the target CPU (software atomics, shared-memory backends) are coherent with
/// CPU atomics. Atomics executed by the NIC (e.g. mlx5 `ATOMIC_HCA`) are only atomic with respect to other
/// NIC atomics, so CPU atomics and NIC atomics must never be mixed on one word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AtomicDomain {
    /// Atomics are coherent with CPU atomics.
    Cpu,
    /// Atomics are performed by the device and are not coherent with CPU atomics.
    #[cfg_attr(
        not(any(
            feature = "enable-libfabric-safe-basic",
            feature = "enable-libfabric-basic",
            feature = "enable-libfabric",
            feature = "enable-ucx-basic",
            feature = "enable-ucx"
        )),
        allow(dead_code)
    )]
    DeviceOnly,
    /// Not known (the node's devices could not be queried, or the provider is not one we know); treated like
    /// `DeviceOnly` by code that needs strict coherence.
    #[cfg_attr(
        not(any(
            feature = "enable-libfabric-safe-basic",
            feature = "enable-libfabric-basic",
            feature = "enable-libfabric",
            feature = "enable-ucx-basic",
            feature = "enable-ucx",
            feature = "enable-rofi-c"
        )),
        allow(dead_code)
    )]
    Unknown,
}

impl AtomicDomain {
    pub(crate) fn is_cpu_coherent(&self) -> bool {
        matches!(self, AtomicDomain::Cpu)
    }
}

#[cfg(any(feature = "enable-ucx-basic", feature = "enable-ucx"))]
pub(crate) use atomic_domain::ucx_atomic_domain;
#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric"
))]
pub(crate) use atomic_domain::{libfabric_atomic_domain, record_libfabric_provider};

#[enum_dispatch]
pub(crate) trait CommInfo {
    fn my_pe(&self) -> usize;
    fn num_pes(&self) -> usize;
    fn backend(&self) -> Backend;
    fn atomic_avail<T: 'static>(&self) -> bool
    where
        Self: Sized;
    fn atomic_op_avail<T: 'static>(&self, _op: AtomicOpType) -> bool
    where
        Self: Sized,
    {
        self.atomic_avail::<T>()
    }
    /// The coherence domain of this backend's remote atomics. Defaults to `Cpu`.
    fn atomic_domain(&self) -> AtomicDomain {
        AtomicDomain::Cpu
    }
    fn collective_avail<T: 'static>(&self, op: CollectiveOpKind) -> bool;
}

/// OP-REPOST1: the panic of a handle used after its `poll` returned `Ready` (see the module docs, "Each op is posted
/// once"). The output was handed out by that poll; the op is never run a second time to produce another.
#[cold]
#[track_caller]
pub(crate) fn already_completed(handle: &str) -> ! {
    panic!(
        "{handle}: handle already completed and its output was taken (it was polled or awaited to completion before \
         this call); an operation runs once per handle, so use the value that poll returned"
    )
}
