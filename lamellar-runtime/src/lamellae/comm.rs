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
pub(crate) mod fault;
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

/// A backend's peer liveness check (ROFI-B2-LAM1), installed by [`install_peer_check`]; see [`PeerWatch`].
pub(crate) struct PeerCheck {
    /// The watchdog's period (see [`PEER_WATCH_EPOCH`]): `interval` / 50, clamped to 1-100 ms.
    period: std::time::Duration,
    /// How long a wait goes on before it runs `check`, and how often it runs it again while it keeps waiting, in watchdog
    /// periods (the backend's interval, rounded up).
    interval_epochs: u64,
    /// The setting that turned the check on, for the panic message (e.g. `ROFI_WAIT_TIMEOUT_MS=5000`).
    setting: String,
    /// This PE (world id), for the panic message.
    my_pe: usize,
    /// `Err((pe, detail))` when PE `pe` is not reachable. May block for up to the backend's own deadline.
    check: Box<dyn Fn() -> Result<(), (usize, String)> + Send + Sync>,
}

static PEER_CHECK: std::sync::OnceLock<PeerCheck> = std::sync::OnceLock::new();

/// The wait clock of [`PeerWatch`]: the watchdog thread (started with the check) adds one every [`PeerCheck::period`]. A wait
/// notes its value when it starts and compares it on each pass, a plain load, so no wait reads the clock.
static PEER_WATCH_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The wakers of the [`PeerWatched`] futures that are waiting; the watchdog wakes each one every period.
static PEER_WATCHED: std::sync::Mutex<WakerSlab> = std::sync::Mutex::new(WakerSlab {
    slots: Vec::new(),
    free: Vec::new(),
});

struct WakerSlab {
    slots: Vec<Option<std::task::Waker>>,
    free: Vec<usize>,
}

fn peer_watched() -> std::sync::MutexGuard<'static, WakerSlab> {
    // a panic while the lock is held leaves the slab consistent (each method changes one slot)
    PEER_WATCHED.lock().unwrap_or_else(|e| e.into_inner())
}

#[inline(always)]
fn peer_watch_epoch() -> u64 {
    PEER_WATCH_EPOCH.load(std::sync::atomic::Ordering::Relaxed)
}

/// Install the peer liveness check that Lamellar's own waits run (see [`PeerWatch`]), and start its watchdog thread. Only a
/// backend with an opt-in peer-failure deadline installs one (rofi_c and libfabric, when `ROFI_WAIT_TIMEOUT_MS` is set); with none
/// installed every [`PeerWatch`] is inert and there is no watchdog thread.
#[cfg_attr(
    not(any(feature = "enable-rofi-c", feature = "enable-libfabric")),
    allow(dead_code)
)]
pub(crate) fn install_peer_check(
    interval: std::time::Duration,
    setting: String,
    my_pe: usize,
    check: Box<dyn Fn() -> Result<(), (usize, String)> + Send + Sync>,
) {
    if PEER_CHECK.get().is_some() {
        return;
    }
    let period = (interval / 50).clamp(
        std::time::Duration::from_millis(1),
        std::time::Duration::from_millis(100),
    );
    // At most about 50 for any deadline up to 5 s, and bounded by deadline / 1 ms beyond that; saturate rather than wrap.
    let interval_epochs = u64::try_from(interval.as_nanos().div_ceil(period.as_nanos()))
        .unwrap_or(u64::MAX)
        .max(1);
    if let Err(e) = std::thread::Builder::new()
        .name("lamellar_peer_watch".into())
        .spawn(move || peer_watchdog(period))
    {
        eprintln!(
            "[LAMELLAR WARNING] {setting} is set, but the peer watchdog thread did not start ({e}): Lamellar's own waits \
             will not detect a failed peer"
        );
        return;
    }
    let _ = PEER_CHECK.set(PeerCheck {
        period,
        interval_epochs,
        setting,
        my_pe,
        check,
    });
}

/// The watchdog: sleeps a period, advances the wait clock and wakes every waiting [`PeerWatched`], so a `block_on` whose
/// reply never comes still gets polled and runs its [`PeerWatch`]. It never touches the fabric; the probes run in the waits.
fn peer_watchdog(period: std::time::Duration) {
    loop {
        std::thread::sleep(period);
        PEER_WATCH_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for w in peer_watched().slots.iter().flatten() {
            w.wake_by_ref();
        }
    }
}

/// ROFI-B2-LAM1: lets a Lamellar wait for other PEs (barrier rounds, `wait_all`, a blocking wait for an active message's
/// reply) end with a clear error when a peer has died, instead of spinning for good.
///
/// Such a wait reads local memory that a peer writes over the network (a barrier flag, a reply). It posts no fabric operation
/// to the dead peer, so the backend's own wait deadline (ROFI's `ROFI_WAIT_TIMEOUT_MS`), which bounds only the fabric's waits,
/// never fires for it; under a launcher that keeps the survivors running, they hang. A `PeerWatch` closes that gap: once its
/// wait has lasted the backend's interval, it runs the backend's liveness check (rofi_c: a small blocking get from every
/// other PE, itself bounded by the ROFI deadline), and again after each further interval. A peer that fails the check ends
/// the wait with a panic that names the wait, this PE, the peer and the setting. A live peer answers however late it is to
/// the wait itself, so load imbalance or skew is never taken for a failure; the cost is one round of small gets per interval,
/// and only while a wait lasts that long.
///
/// Time is the watchdog's [`PEER_WATCH_EPOCH`] (period = interval / 50, at most 100 ms), so a pass of the wait loop costs a
/// load and a compare, never a clock read, and a check runs within one period of the interval. With no check installed
/// (every backend but rofi_c and libfabric, and those two without the deadline) [`PeerWatch::new`] stores `None` and [`PeerWatch::tick`] is a
/// branch on it: default behaviour and cost unchanged.
pub(crate) struct PeerWatch {
    check: Option<&'static PeerCheck>,
    /// The epoch when the wait started, or when its last check passed.
    since: u64,
}

impl PeerWatch {
    /// One per wait (or per barrier): the interval counts from here.
    #[inline]
    pub(crate) fn new() -> Self {
        let check = PEER_CHECK.get();
        Self {
            check,
            since: if check.is_some() {
                peer_watch_epoch()
            } else {
                0
            },
        }
    }

    /// Call once per pass of the wait loop. `what` names the wait in the panic message.
    #[inline(always)]
    pub(crate) fn tick(&mut self, what: &str) {
        if let Some(check) = self.check
            && peer_watch_epoch().wrapping_sub(self.since) >= check.interval_epochs
        {
            self.run_check_or_panic(check, what);
        }
    }

    /// [`Self::tick`] that returns the error message instead of panicking, for a wait that must not panic as it is
    /// (T-10: a `Drop` that has to keep the buffers of an operation that may still be in flight, or that runs while
    /// the thread is already panicking).
    #[inline(always)]
    #[cfg_attr(not(feature = "enable-libfabric"), allow(dead_code))]
    pub(crate) fn try_tick(&mut self, what: &str) -> Result<(), String> {
        if let Some(check) = self.check
            && peer_watch_epoch().wrapping_sub(self.since) >= check.interval_epochs
        {
            return self.run_check(check, what);
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn run_check_or_panic(&mut self, check: &PeerCheck, what: &str) {
        if let Err(msg) = self.run_check(check, what) {
            panic!("{msg}");
        }
    }

    #[cold]
    #[inline(never)]
    fn run_check(&mut self, check: &PeerCheck, what: &str) -> Result<(), String> {
        if let Err((pe, detail)) = (check.check)() {
            let waited = peer_watch_epoch().wrapping_sub(self.since);
            return Err(format!(
                "[LAMELLAR ERROR] {what} on PE {}: PE {pe} did not answer a liveness check ({detail}) after this PE \
                 had waited {:.1} s; {} is set, so the wait gives up (a peer has probably failed). Treat the job as failed.",
                check.my_pe,
                check.period.as_secs_f64() * waited as f64,
                check.setting
            ));
        }
        self.since = peer_watch_epoch();
        Ok(())
    }
}

/// ROFI's opt-in wait deadline, `ROFI_WAIT_TIMEOUT_MS`, parsed as `rofi_init` parses it (`rofi_transport_parse_wait_timeout`):
/// unset, empty, 0 or not a plain decimal number of milliseconds means no deadline. ROFI warns about a bad value itself.
/// The setting that turns on the peer liveness check ([`PeerWatch`]) on both ROFI ports: rofi_c, where ROFI also bounds
/// its own waits with it, and the libfabric backend (T-10), which has no other deadline setting.
#[cfg_attr(
    not(any(feature = "enable-rofi-c", feature = "enable-libfabric")),
    allow(dead_code)
)]
pub(crate) fn rofi_wait_timeout_ms() -> Option<u64> {
    parse_wait_timeout_ms(std::env::var("ROFI_WAIT_TIMEOUT_MS").ok().as_deref())
}

#[cfg_attr(
    not(any(test, feature = "enable-rofi-c", feature = "enable-libfabric")),
    allow(dead_code)
)]
fn parse_wait_timeout_ms(v: Option<&str>) -> Option<u64> {
    let v = v?;
    // strtoull skips leading white space; ROFI rejects a sign (it checks the first byte), trailing bytes and overflow
    let digits = v.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    if v.starts_with(['-', '+']) || digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let ms = digits.parse::<u64>().ok()?;
    (ms != 0).then_some(ms)
}

#[cfg(test)]
mod wait_timeout_tests {
    use super::parse_wait_timeout_ms as p;

    #[test]
    fn parses_like_rofi() {
        assert_eq!(p(None), None);
        assert_eq!(p(Some("")), None);
        assert_eq!(p(Some("0")), None);
        assert_eq!(p(Some("5000")), Some(5000));
        assert_eq!(p(Some(" 5000")), Some(5000));
        assert_eq!(p(Some("5000ms")), None);
        assert_eq!(p(Some("5000 ")), None);
        assert_eq!(p(Some("-5")), None);
        assert_eq!(p(Some("+5")), None);
        assert_eq!(p(Some("abc")), None);
        assert_eq!(p(Some("99999999999999999999999")), None); // ERANGE in strtoull: ROFI ignores it
    }
}

/// Whether a peer liveness check is installed (see [`PeerWatch`]); read once per `Scheduler::block_on` to pick its path.
#[inline]
pub(crate) fn peer_check_installed() -> bool {
    PEER_CHECK.get().is_some()
}

/// A [`PeerWatched`] future's place in [`PEER_WATCHED`], from its first `Pending` until it finishes or is dropped.
#[derive(Default)]
struct WakerReg {
    slot: Option<usize>,
    /// The registered waker's data and vtable pointers, so a poll with the same waker (the usual case) takes no lock.
    id: (usize, usize),
}

impl WakerReg {
    fn register(&mut self, w: &std::task::Waker) {
        let id = (w.data() as usize, std::ptr::from_ref(w.vtable()) as usize);
        if self.slot.is_some() && self.id == id {
            return;
        }
        self.id = id;
        let new = Some(w.clone());
        let old = {
            let mut s = peer_watched();
            match self.slot {
                Some(i) => std::mem::replace(&mut s.slots[i], new),
                None => {
                    let i = match s.free.pop() {
                        Some(i) => {
                            s.slots[i] = new;
                            i
                        }
                        None => {
                            s.slots.push(new);
                            s.slots.len() - 1
                        }
                    };
                    self.slot = Some(i);
                    None
                }
            }
        };
        drop(old); // outside the lock
    }

    fn deregister(&mut self) {
        if let Some(i) = self.slot.take() {
            let old = {
                let mut s = peer_watched();
                s.free.push(i);
                s.slots[i].take()
            };
            drop(old); // outside the lock
        }
    }
}

impl Drop for WakerReg {
    fn drop(&mut self) {
        self.deregister();
    }
}

/// ROFI-B2-LAM1: the future that `Scheduler::block_on` waits on when a peer liveness check is installed (and only then). A
/// handle's `.block()` waits there for an active message's reply, and the executors poll a future only when it is woken, so a
/// reply that never comes would never let a [`PeerWatch`] run. On `Pending` this wrapper ticks one and leaves its waker with
/// the watchdog (one lock per wait, none on later polls with the same waker), which wakes it every period, so the wait is
/// polled at least that often while it lasts. It does not wake itself: between those wakes the blocked-on future is polled
/// only when its own waker fires, exactly as without the wrapper. Without a check installed `block_on` does not use it.
#[pin_project::pin_project]
pub(crate) struct PeerWatched<F> {
    #[pin]
    inner: F,
    watch: PeerWatch,
    reg: WakerReg,
}

impl<F> PeerWatched<F> {
    pub(crate) fn new(inner: F) -> Self {
        Self {
            inner,
            watch: PeerWatch::new(),
            reg: WakerReg::default(),
        }
    }
}

impl<F: std::future::Future> std::future::Future for PeerWatched<F> {
    type Output = F::Output;
    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.project();
        match this.inner.poll(cx) {
            std::task::Poll::Ready(v) => {
                this.reg.deregister();
                std::task::Poll::Ready(v)
            }
            std::task::Poll::Pending => {
                this.watch.tick("block_on (e.g. a handle's .block())");
                this.reg.register(cx.waker());
                std::task::Poll::Pending
            }
        }
    }
}

#[cfg(test)]
mod peer_watch_tests {
    use super::*;

    #[test]
    fn waker_reg_reuses_slots() {
        let w = std::task::Waker::noop();
        let mut a = WakerReg::default();
        let mut b = WakerReg::default();
        a.register(w);
        a.register(w); // same waker: no second slot
        b.register(w);
        let (ia, ib) = (a.slot.unwrap(), b.slot.unwrap());
        assert_ne!(ia, ib);
        drop(a);
        assert!(peer_watched().slots[ia].is_none());
        let mut c = WakerReg::default();
        c.register(w);
        assert!(c.slot.is_some());
        assert!(peer_watched().slots[ib].is_some());
        drop(b);
        drop(c);
    }

    #[test]
    fn peer_watch_is_inert_without_a_check() {
        let mut w = PeerWatch::new();
        assert!(w.check.is_none());
        PEER_WATCH_EPOCH.fetch_add(1_000_000, std::sync::atomic::Ordering::Relaxed);
        w.tick("test"); // no check installed: never runs one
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
    /// LF-COLL2: whether a collective this backend has natively (`collective_avail`) should still run as the runtime's
    /// put/get ("Manual") algorithms, for `len` elements of `T` per PE on a team of `team_pes` PEs. Asked only by the
    /// memory region and array collectives that can run those algorithms (`RegionCollective`). Default: never.
    fn collective_prefer_manual<T: 'static>(
        &self,
        _op: &CollectiveOpKind,
        _len: usize,
        _team_pes: usize,
    ) -> bool
    where
        Self: Sized,
    {
        false
    }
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
