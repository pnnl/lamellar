use crate::lamellae::comm::atomic::AtomicOpType;
use std::{
    collections::HashMap,
    mem::MaybeUninit,
    ops::{Range, RangeFrom, RangeFull, RangeTo},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Poll, Waker},
};

use parking_lot::{Mutex, RwLock};
use pmi::Pmi;
use tracing::{debug, trace};

use crate::{
    lamellae::{
        AllocError, AllocResult, AllocationType, AtomicOp, CollectiveOpKind, CommAlloc,
        CommAllocAddr, CommAllocInner, FabricError, FabricResult, calc_alloc_padding_size_align,
        collective::{
            AllReduceOp, ReduceOp, RootOrSliceMut, RootSrcOrSliceMut, RootSrcSliceOrNone,
        },
        decode_padding, decode_ref_count, decode_ref_count_and_padding, decrement_ref_count,
        encode_ref_count_and_padding, get_ref_count, increment_ref_count,
    },
    lamellar_alloc::{BTreeAlloc, LamellarAlloc},
};

#[cfg(feature = "enable-on-node-shmem")]
use crate::lamellae::shmem_utils::{
    ShmemSegment, attach_shmem_segment, attach_xpmem_peers, create_xpmem_segment, use_xpmem,
};

/// LF-GET-SMALL1 round 2: the threading level this backend asks the provider for, and how it serialises its own
/// libfabric calls.
///
/// - `LAMELLAR_LF_THREADING=domain` (the default) asks for `FI_THREAD_DOMAIN`. libfabric 2.8 then gives rxm's endpoint
///   and the util CQ no-op locks (`util_ep.c`/`util_cq.c`: `OFI_LOCK_NOOP` unless the domain is `FI_THREAD_SAFE`),
///   and verbs uses its unlocked post paths (the `_ts` ops only for `FI_THREAD_SAFE`). The domain's own lock (MR
///   registration in rxm and verbs) stays a mutex. So the provider takes no lock on a post or a CQ read, and this
///   backend must make sure that no two threads are ever inside the provider's endpoint, CQ, counter, AV or
///   collective code at once.
/// - `LAMELLAR_LF_THREADING=safe` asks for `FI_THREAD_SAFE` (the old behaviour): the provider locks, and [`fab`] is
///   a no-op.
///
/// **Invariant (domain mode):** every libfabric call made after start-up goes through [`fab`]: posts (the `post_*`
/// helpers and `probe_peers`), CQ and counter reads, EQ reads, memory registration and closes, AV-set and collective
/// set-up, and the capability queries. [`fab`] holds the lock for that one call only, and nothing inside it takes
/// another lock or calls back into this backend, so it is always the innermost lock and cannot deadlock. Start-up
/// (`OptOfi::new`, before any other thread can use the endpoint) and the final teardown (after every operation has
/// completed) call libfabric directly. `fi_mr_desc`/`fi_mr_key`/`fi_mr_raw_attr`/`fi_mr_map_raw` only read the MR
/// object or decode a key and are not serialised.
///
/// `LAMELLAR_LF_FABLOCK` picks the lock: `spin` (default; an `AtomicBool` spin lock that yields after a while),
/// `parking_lot` or `std`.
pub(crate) enum FabLock {
    None,
    Spin(AtomicBool),
    ParkingLot(Mutex<()>),
    Std(std::sync::Mutex<()>),
}

/// Spins on a held [`FabLock::Spin`] before each `yield_now`.
const FAB_SPINS_BEFORE_YIELD: u32 = 256;

/// Releases a [`FabLock::Spin`] also when the call inside panics.
struct SpinRelease<'a>(&'a AtomicBool);

impl Drop for SpinRelease<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl FabLock {
    fn from_env() -> FabLock {
        if !fab_thread_domain() {
            return FabLock::None;
        }
        match std::env::var("LAMELLAR_LF_FABLOCK").as_deref() {
            Ok("parking_lot") => FabLock::ParkingLot(Mutex::new(())),
            Ok("std") => FabLock::Std(std::sync::Mutex::new(())),
            _ => FabLock::Spin(AtomicBool::new(false)),
        }
    }

    #[inline]
    fn with<R>(&self, f: impl FnOnce() -> R) -> R {
        match self {
            FabLock::None => f(),
            FabLock::Spin(b) => {
                let mut spins = 0u32;
                while b
                    .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                    .is_err()
                {
                    while b.load(Ordering::Relaxed) {
                        spins += 1;
                        if spins.is_multiple_of(FAB_SPINS_BEFORE_YIELD) {
                            std::thread::yield_now();
                        } else {
                            std::hint::spin_loop();
                        }
                    }
                }
                let _release = SpinRelease(b);
                f()
            }
            FabLock::ParkingLot(m) => {
                let _g = m.lock();
                f()
            }
            FabLock::Std(m) => {
                let _g = m.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                f()
            }
        }
    }
}

/// Whether this process asks for `FI_THREAD_DOMAIN` (see [`FabLock`]). Read once per process.
pub(crate) fn fab_thread_domain() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("LAMELLAR_LF_THREADING").as_deref(),
            Ok("safe")
        )
    })
}

/// Runs one libfabric call under the backend's provider lock (see [`FabLock`] for the invariant).
#[inline]
pub(crate) fn fab<R>(f: impl FnOnce() -> R) -> R {
    static LOCK: OnceLock<FabLock> = OnceLock::new();
    LOCK.get_or_init(FabLock::from_env).with(f)
}

/// REG-ERR1: an allocation's memory (`M`), its base address, its MR and its strict-order alias (or null).
type Registered<M> = (
    M,
    *mut u8,
    *mut libfabric_sys::fid_mr,
    *mut libfabric_sys::fid_mr,
);
/// What the MR exchange needs of one PE's registration: the memory range, the MR and the strict-order alias.
type MrView = (
    *const [u8],
    *mut libfabric_sys::fid_mr,
    *mut libfabric_sys::fid_mr,
);
/// REG-ERR1: a registration that every PE agreed on: the memory, its MR and strict-order alias, and the exchange's
/// result.
type Agreed<M, K> = (M, *mut libfabric_sys::fid_mr, *mut libfabric_sys::fid_mr, K);
/// The MR exchange's result: every PE's remote address info and token.
type MrInfos = (HashMap<usize, RemoteMemAddressInfo>, HashMap<usize, u64>);

/// # Safety
/// `fid` must be null or point to a live libfabric object that is not used after this call.
unsafe fn close_fid(name: &str, fid: *mut libfabric_sys::fid) {
    if fid.is_null() {
        return;
    }
    // SAFETY: `fid` is non-null (checked above) and, per this fn's contract, a live libfabric fid that is not used again after closing.
    let ret = fab(|| unsafe { libfabric_sys::inlined_fi_close(fid) });
    if ret != 0 {
        eprintln!("Error closing libfabric-sys {name}: {ret}");
    }
}

struct RawMcGroup {
    mc: *mut libfabric_sys::fid_mc,
    av_set: *mut libfabric_sys::fid_av_set,
    coll_addr: u64,
}

unsafe impl Send for RawMcGroup {}
unsafe impl Sync for RawMcGroup {}

impl Drop for RawMcGroup {
    fn drop(&mut self) {
        unsafe {
            close_fid("multicast group", &raw mut (*self.mc).fid);
            close_fid("address-vector set", &raw mut (*self.av_set).fid);
        }
    }
}

enum BarrierImpl {
    Uninit,
    Collective(Arc<RawMcGroup>),
    Manual(LibfabricAlloc, AtomicUsize),
    Pmi(Arc<dyn Pmi>),
}

/// C4: a provider capability query, a column of [`OptOfi::cap_cache`] (the element type is the row).
#[derive(Clone, Copy)]
enum CapQuery {
    /// `atomic_avail`: the sum, read and compare-swap atomics together
    Atomic,
    /// `atomic_op_avail` of one operation
    AtomicOp(AtomicOpKind),
    /// `collective_avail`: the collective (index of its `CollectiveOpKind` variant, below [`CAP_COLL_OPS`]) and, for
    /// the reductions, `1 +` the index of its `ReduceOp` (0 for the others; below [`CAP_REDUCE_OPS`])
    Collective { op: usize, reduce: usize },
}

/// C4: `CollectiveOpKind` variants and `ReduceOp` variants + 1 (for "none") the cache has columns for.
const CAP_COLL_OPS: usize = 9;
const CAP_REDUCE_OPS: usize = 8;
/// C4: columns of the capability cache: `Atomic`, one per `AtomicOpKind`, one per (collective, reduce op).
const CAP_QUERIES: usize = 1 + AtomicOpKind::COUNT + CAP_COLL_OPS * CAP_REDUCE_OPS;
/// C4: rows of the capability cache: the element types [`cap_type_index`] numbers, which are those
/// `rust_type_to_fi_type` maps (any other type has no libfabric datatype, so every query is false without asking).
const CAP_TYPES: usize = 14;

impl CapQuery {
    fn column(self) -> usize {
        match self {
            CapQuery::Atomic => 0,
            CapQuery::AtomicOp(kind) => 1 + kind as usize,
            CapQuery::Collective { op, reduce } => {
                debug_assert!(op < CAP_COLL_OPS && reduce < CAP_REDUCE_OPS);
                1 + AtomicOpKind::COUNT + op * CAP_REDUCE_OPS + reduce
            }
        }
    }
}

/// C4: the row of `T` in the capability cache, `None` for a type `rust_type_to_fi_type` does not map. A chain of
/// `TypeId` comparisons, which the compiler folds to a constant for each `T`.
fn cap_type_index<T: 'static>() -> Option<usize> {
    use std::any::TypeId;
    let tid = TypeId::of::<T>();
    let rows: [TypeId; CAP_TYPES] = [
        TypeId::of::<u8>(),
        TypeId::of::<u16>(),
        TypeId::of::<u32>(),
        TypeId::of::<u64>(),
        TypeId::of::<usize>(),
        TypeId::of::<u128>(),
        TypeId::of::<i8>(),
        TypeId::of::<i16>(),
        TypeId::of::<i32>(),
        TypeId::of::<i64>(),
        TypeId::of::<isize>(),
        TypeId::of::<i128>(),
        TypeId::of::<f32>(),
        TypeId::of::<f64>(),
    ];
    rows.iter().position(|t| *t == tid)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AtomicOpKind {
    Min,
    Max,
    Sum,
    Prod,
    BitOr,
    BitXor,
    BitAnd,
    Read,
    Write,
    Cas,
}

impl AtomicOpKind {
    /// number of variants (C4: columns of the capability cache)
    const COUNT: usize = 10;
}

/// Per-op completion signal for the ticket-based (Stage 2) completion model. One `Ticket` is
/// created per libfabric RMA/atomic op that requests `FI_COMPLETION`; its address is leaked
/// (via [`TicketCtx`]) into that op's context so the CQ drain path can reclaim it and mark it
/// done without a global counter. Distinct from the older `coll_cnt_issued`/`coll_cnt_completed`
/// scheme, which collectives still use unchanged.
pub(crate) struct Ticket {
    done: AtomicBool,
    /// T-10: the op completed in error (its CQ error entry was read, by whichever thread). The provider is done with
    /// its buffers then too, but `done` stays false: the op's result was never written.
    failed: AtomicBool,
    waker: Mutex<Option<Waker>>,
    /// LF-COLLDROP1: the buffers of a collective whose future was dropped before its completion was observed (see
    /// `CollInFlight` in collective.rs). Set only while `done` is false, and `done` is set under this lock, so the
    /// buffers are either dropped by the future itself (the collective had already completed) or taken by the
    /// `progress()` call that completes the ticket, never both and never before the completion.
    parked: Mutex<Option<Box<dyn Send>>>,
}

impl Ticket {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Ticket {
            done: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            waker: Mutex::new(None),
            parked: Mutex::new(None),
        })
    }

    /// A ticket for an op that never needs to touch the network (e.g. the local-copy or
    /// same-node-shmem fast paths) — already satisfied, so `block`/`poll` return immediately.
    #[cfg(feature = "enable-on-node-shmem")]
    fn new_done() -> Arc<Self> {
        Arc::new(Ticket {
            done: AtomicBool::new(true),
            failed: AtomicBool::new(false),
            waker: Mutex::new(None),
            parked: Mutex::new(None),
        })
    }

    pub(crate) fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// T-10: the op completed in error (see the `failed` field).
    pub(crate) fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// T-10: the provider is done with the op, successfully or in error, so its buffers may be freed.
    pub(crate) fn is_settled(&self) -> bool {
        self.is_done() || self.is_failed()
    }

    /// Registers `waker` to be woken on completion, then re-checks to catch a completion
    /// that landed between the caller's own check and this registration (missed-wakeup guard).
    /// True once the op is settled (done or failed; the caller tells them apart).
    pub(crate) fn register_waker(&self, waker: &Waker) -> bool {
        *self.waker.lock() = Some(waker.clone());
        self.is_settled()
    }

    /// Called from `progress()` once this ticket's op has completed.
    fn complete(&self) {
        self.done.store(true, Ordering::Release);
        if let Some(waker) = self.waker.lock().take() {
            waker.wake();
        }
    }

    /// T-10: the op's CQ error entry was read. Like [`Self::complete_coll`], returns the buffers a dropped collective
    /// future parked, which the provider no longer touches.
    fn fail(&self) -> Option<Box<dyn Send>> {
        let parked = {
            let mut parked = self.parked.lock();
            self.failed.store(true, Ordering::Release);
            parked.take()
        };
        if let Some(waker) = self.waker.lock().take() {
            waker.wake();
        }
        parked
    }

    /// LF-COLLDROP1: [`Self::complete`] for a collective's ticket. Returns the buffers its dropped future parked
    /// ([`Self::park_until_done`]), which the provider no longer touches now. `progress()` holds the CQ lock, so it
    /// hands them to `CommGroup::defer_drop` instead of dropping them there (their drop can wait for puts and gets,
    /// which takes that lock).
    fn complete_coll(&self) -> Option<Box<dyn Send>> {
        let parked = {
            let mut parked = self.parked.lock();
            self.done.store(true, Ordering::Release);
            parked.take()
        };
        if let Some(waker) = self.waker.lock().take() {
            waker.wake();
        }
        parked
    }

    /// LF-COLLDROP1: keeps `keep` (the buffers a collective's provider may still read or write) alive until this
    /// collective ticket is completed. If it already is, `keep` is dropped here, on the caller's thread; otherwise the
    /// `progress()` call that completes the ticket takes it ([`Self::complete_coll`]). Never waits, so it is safe in a
    /// `Drop`, during unwinding, and on a thread that must drive progress. Must not be called with the CQ lock held.
    pub(crate) fn park_until_done(&self, keep: Box<dyn Send>) {
        let mut parked = self.parked.lock();
        // `failed` is set under this lock too ([`Self::fail`])
        if self.is_settled() {
            drop(parked);
            drop(keep);
        } else {
            debug_assert!(
                parked.is_none(),
                "a collective ticket parks its buffers once"
            );
            *parked = Some(keep);
        }
    }
}

/// T-10: one EAGAIN retry of a post (`post_put`, `post_put_inject`, `post_get`, `post_ticketed`, `post_collective_ctx`
/// and its blocking wait), with `what` naming it in the message. rxm returns
/// EAGAIN for good when the target has died (it keeps trying to reconnect), so with `ROFI_WAIT_TIMEOUT_MS` set the
/// retry loop runs the peer watch too (`watch` is created on the first retry, so a post that never retries pays
/// nothing). A failed check panics, or, when the thread is already panicking (a `Drop` posting while it unwinds, e.g.
/// a Darc's reference-count update), prints the message and aborts: the loop cannot return without its op posted, and
/// a second panic would abort anyway, without the message.
const POST_RETRY_WHAT: &str = "posting a libfabric operation (the provider keeps returning EAGAIN)";

/// LF-BW1 study diagnostics: process-wide counts printed at teardown when `LAMELLAR_LF_DIAG` is set (one relaxed
/// increment each; never read on a hot path).
/// LF-COLL2: the largest all-gather (bytes in all, over the team) that the libfabric backend always runs as a bitwise-OR
/// all-reduce (`LibfabricAlloc::allgather_by_or`) instead of the provider's ring, on teams of at least
/// [`COLL_MANUAL_TEAM`] PEs; smaller teams use [`COLL_ALLGATHER_OR_MAX_SMALL`]. On teams of at least
/// [`COLL_MANUAL_TEAM`] PEs, all-gathers of up to [`COLL_ALLGATHER_OR_PER_PE`] bytes per PE also run as the OR
/// all-reduce, whatever their total (see [`allgather_algo`]).
const COLL_ALLGATHER_OR_MAX: usize = 4096;
/// LF-COLL2: [`COLL_ALLGATHER_OR_MAX`] on teams under [`COLL_MANUAL_TEAM`] PEs, where the ring has few steps (2 x 4
/// PEs: 4 KiB in all 24.1 us by the ring, 24.7 us by the OR all-reduce; 512 B in all 20.0 against 12.5 us).
const COLL_ALLGATHER_OR_MAX_SMALL: usize = 2048;
/// LF-COLL3: on teams of at least [`COLL_MANUAL_TEAM`] PEs, the largest all-gather (bytes per PE) that runs as the OR
/// all-reduce at any team size. The OR all-reduce costs about `log2 P` rounds of the whole `P x bytes` buffer and
/// the ring `P - 1` steps, so both grow with `P` and the crossover is a per-PE size: with 16 PEs per node, 64 B per PE
/// was 0.46-0.52x of the ring at 128, 192 and 256 PEs (16 KiB in all at 256 PEs: 865 against 1812 us) and 0.64x at
/// 512 PEs, and 128 B was 0.96x at 128 PEs, 1.09x at 256 and 1.26x at 512.
const COLL_ALLGATHER_OR_PER_PE: usize = 64;
/// LF-COLL2: the team size from which the larger all-gather limits apply.
const COLL_MANUAL_TEAM: usize = 16;
/// LF-COLL2: on teams under [`COLL_MANUAL_TEAM`] PEs, the smallest all-gather (bytes per PE) that runs as the runtime's
/// put/get algorithm (the provider's eager limit: above it, rxm segments every message).
const COLL_MANUAL_MIN_SMALL: usize = 16384;
/// LF-COLL3: the largest team on which every all-gather above the OR limits runs as the runtime's put/get algorithm.
/// That algorithm has every PE get from every other PE, `P` gets per PE and `P^2` in all, so the network's message
/// rate and incast make it slower per PE as the team grows, while each step of the provider's ring stays at about
/// 6-8 us. With 16 PEs per node it was faster than the ring at every size at 32 and 64 PEs (except 32 KiB at 64 PEs,
/// 0.97-1.01x), at 128 PEs only up to [`COLL_MANUAL_ALLGATHER_MID_MAX`] per PE (2-32 KiB: 0.92-1.05x), and at 192
/// and 256 PEs it was slower than the ring at most sizes (32 KiB: 1.31x and 1.51x).
const COLL_MANUAL_ALLGATHER_MAX_PES: usize = 64;
/// LF-COLL3: teams of up to this many PEs, and above [`COLL_MANUAL_ALLGATHER_MAX_PES`], run all-gathers of up to
/// [`COLL_MANUAL_ALLGATHER_MID_MAX`] bytes per PE above the OR limits as the put/get algorithm (128 PEs: 128 B-1 KiB
/// per PE 0.81-0.94x of the ring); larger all-gathers and larger teams use the provider's ring.
const COLL_MANUAL_ALLGATHER_MID_PES: usize = 128;
/// LF-COLL3: see [`COLL_MANUAL_ALLGATHER_MID_PES`].
const COLL_MANUAL_ALLGATHER_MID_MAX: usize = 1024;
/// LF-COLL2: the smallest all-reduce (bytes per PE) that runs as the runtime's put/get algorithm, at every team size
/// (4 KiB was faster at 2 x 16 PEs, 71 against 102 us, but slower at 2 x 12, 63.7 against 52.9 us, and at p99 on
/// 8 x 16; 32 KiB is 2.4-4x faster at every measured size).
const COLL_MANUAL_ALLREDUCE_MIN: usize = 16384;

/// LF-COLL2: the largest all-gather (bytes in all) that always runs as a bitwise-OR all-reduce on a team of
/// `team_pes` PEs.
fn allgather_or_max(team_pes: usize) -> usize {
    if team_pes >= COLL_MANUAL_TEAM {
        COLL_ALLGATHER_OR_MAX
    } else {
        COLL_ALLGATHER_OR_MAX_SMALL
    }
}

/// LF-COLL3: how the libfabric backend runs an all-gather by default ([`allgather_algo`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AllGatherAlgo {
    /// One bitwise-OR all-reduce over the zero-padded result (`LibfabricAlloc::allgather_by_or`), `log2 P` rounds.
    Or,
    /// The runtime's put/get algorithm (memory regions and arrays; other callers use the provider).
    Manual,
    /// The provider's `fi_allgather` (a ring of `P - 1` steps).
    Provider,
}

/// LF-COLL3: the default algorithm for an all-gather of `bytes` bytes per PE on a team of `team_pes` PEs; the same on
/// every PE of the collective (it depends only on the size and the team). The thresholds were measured with 16 PEs
/// per node at 2-32 nodes (see the constants):
/// - OR all-reduce: up to [`allgather_or_max`] bytes in all, and, on teams of at least [`COLL_MANUAL_TEAM`] PEs, up
///   to [`COLL_ALLGATHER_OR_PER_PE`] bytes per PE;
/// - teams under [`COLL_MANUAL_TEAM`] PEs: put/get from [`COLL_MANUAL_MIN_SMALL`] bytes per PE, the provider below;
/// - put/get on teams of up to [`COLL_MANUAL_ALLGATHER_MAX_PES`] PEs, and of up to [`COLL_MANUAL_ALLGATHER_MID_PES`]
///   PEs for up to [`COLL_MANUAL_ALLGATHER_MID_MAX`] bytes per PE;
/// - otherwise the provider's ring (LF-COLL2 ran these as put/get too, which was up to 1.5x slower than the ring at
///   256 and 512 PEs).
pub(crate) fn allgather_algo(bytes: usize, team_pes: usize) -> AllGatherAlgo {
    let total = bytes.saturating_mul(team_pes);
    if team_pes > 1
        && (total <= allgather_or_max(team_pes)
            || (team_pes >= COLL_MANUAL_TEAM && bytes <= COLL_ALLGATHER_OR_PER_PE))
    {
        AllGatherAlgo::Or
    } else if team_pes < COLL_MANUAL_TEAM {
        // below `COLL_MANUAL_TEAM` PEs the ring has few steps, and it is as fast as the put/get algorithm up to the
        // provider's eager limit (2 x 4 PEs: 4 KiB per PE 33 against 36 us)
        if bytes >= COLL_MANUAL_MIN_SMALL {
            AllGatherAlgo::Manual
        } else {
            AllGatherAlgo::Provider
        }
    } else if team_pes <= COLL_MANUAL_ALLGATHER_MAX_PES
        || (team_pes <= COLL_MANUAL_ALLGATHER_MID_PES && bytes <= COLL_MANUAL_ALLGATHER_MID_MAX)
    {
        AllGatherAlgo::Manual
    } else {
        AllGatherAlgo::Provider
    }
}

#[cfg(test)]
mod allgather_algo_tests {
    use super::{AllGatherAlgo, AllGatherAlgo::*, allgather_algo};

    #[test]
    fn junction_grid() {
        // (bytes per PE, team PEs, algorithm): the 16-PEs-per-node points the thresholds were measured at
        let cases: &[(usize, usize, AllGatherAlgo)] = &[
            (8, 32, Or),
            (128, 32, Or), // 4 KiB in all
            (256, 32, Manual),
            (32768, 32, Manual),
            (64, 64, Or),
            (128, 64, Manual),
            (32768, 64, Manual),
            (32, 128, Or),
            (64, 128, Or), // 8 KiB in all: by the per-PE limit
            (128, 128, Manual),
            (1024, 128, Manual),
            (2048, 128, Provider),
            (32768, 128, Provider),
            (64, 192, Or),
            (128, 192, Provider),
            (512, 192, Provider),
            (8, 256, Or),
            (64, 256, Or), // 16 KiB in all
            (128, 256, Provider),
            (512, 256, Provider),
            (4096, 256, Provider),
            (32768, 256, Provider),
            (64, 512, Or), // 32 KiB in all
            (72, 512, Provider),
            (512, 512, Provider),
            (32768, 512, Provider),
        ];
        for &(bytes, pes, algo) in cases {
            assert_eq!(
                allgather_algo(bytes, pes),
                algo,
                "{bytes} B per PE on {pes} PEs"
            );
        }
    }

    #[test]
    fn small_teams_unchanged() {
        // under 16 PEs: OR up to 2 KiB in all, put/get from 16 KiB per PE, the provider in between (as in LF-COLL2);
        // one PE never takes the OR all-reduce
        assert_eq!(allgather_algo(8, 1), Provider);
        assert_eq!(allgather_algo(16384, 1), Manual);
        assert_eq!(allgather_algo(512, 4), Or);
        assert_eq!(allgather_algo(520, 4), Provider);
        assert_eq!(allgather_algo(16383, 15), Provider);
        assert_eq!(allgather_algo(16384, 15), Manual);
        assert_eq!(allgather_algo(0, 8), Or);
    }

    #[test]
    fn same_as_lf_coll2_up_to_64_pes() {
        // LF-COLL2's rule, which LF-COLL3 keeps on teams of up to 64 PEs
        let old = |bytes: usize, pes: usize| {
            let or_max = if pes >= 16 { 4096 } else { 2048 };
            let total = bytes.saturating_mul(pes);
            if pes > 1 && total <= or_max {
                Or
            } else if total > or_max && (pes >= 16 || bytes >= 16384) {
                Manual
            } else {
                Provider
            }
        };
        for pes in 1..=64 {
            for bytes in (0..=40000).step_by(8).chain([usize::MAX / 2, usize::MAX]) {
                assert_eq!(
                    allgather_algo(bytes, pes),
                    old(bytes, pes),
                    "{bytes} B per PE on {pes} PEs"
                );
            }
        }
    }

    #[test]
    fn huge_sizes_saturate() {
        assert_eq!(allgather_algo(usize::MAX, 256), Provider);
        assert_eq!(allgather_algo(usize::MAX, 32), Manual);
        assert_eq!(allgather_algo(usize::MAX, 1 << 20), Provider);
    }
}

/// LF-COLL2: which collectives the memory region and array collectives run as the runtime's put/get ("Manual")
/// algorithms although the libfabric collective provider has them (`CommInfo::collective_prefer_manual`).
///
/// The provider (`prov/coll`, the software collectives over rxm) runs every all-gather as a ring of `P - 1` dependent
/// steps and every broadcast as a scatter followed by that ring, at every size, so their latency grows linearly with the
/// team (about 3-6 us per step at 2 nodes x 16 PEs: gather_all of 8 B 140-200 us, broadcast 150-210 us, against 8 and
/// 2 us on UCX). Its all-reduce is recursive doubling with the whole buffer in every round, which is fast for small
/// buffers and slow for large ones (32 KiB: 625-740 us). The Manual algorithms issue all loads at once (all-gather,
/// broadcast) or use one-sided gets per round (all-reduce). So, by default:
/// - broadcast: always Manual;
/// - all-gather: by [`allgather_algo`]: small ones as the provider's all-reduce (`allgather_by_or`, `log2 P` steps),
///   Manual on teams of up to 64 PEs (up to 128 PEs for up to 1 KiB per PE; on teams under [`COLL_MANUAL_TEAM`] PEs
///   from [`COLL_MANUAL_MIN_SMALL`] bytes per PE), the provider's ring otherwise;
/// - all-reduce: Manual from [`COLL_MANUAL_ALLREDUCE_MIN`] bytes per PE. Its Manual algorithm is the provider's recursive doubling (same pairing and the same partner order), so the reduced values
///   are the same bits;
/// - everything else: the provider.
///
/// `LAMELLAR_LIBFABRIC_COLL_MANUAL` overrides this: `none` keeps every collective on the provider's own algorithms (the
/// behaviour before LF-COLL2, including the ring all-gather), and a list of names runs exactly those as Manual at every
/// size and the others on the provider's own algorithms (see [`crate::env_var::libfabric_coll_manual`]).
pub(crate) fn collective_prefer_manual<T: 'static>(
    op: &CollectiveOpKind,
    len: usize,
    team_pes: usize,
) -> bool {
    use crate::env_var::CollManual;
    let op_index = match op {
        CollectiveOpKind::Barrier => 0,
        CollectiveOpKind::Broadcast => 1,
        CollectiveOpKind::AllToAll => 2,
        CollectiveOpKind::AllReduce(_) => 3,
        CollectiveOpKind::AllGather => 4,
        CollectiveOpKind::ReduceScatter(_) => 5,
        CollectiveOpKind::Reduce(_) => 6,
        CollectiveOpKind::Scatter => 7,
        CollectiveOpKind::Gather => 8,
    };
    match crate::env_var::libfabric_coll_manual() {
        CollManual::Mask(mask) => mask & (1 << op_index) != 0,
        CollManual::Default => match op {
            CollectiveOpKind::Broadcast => true,
            CollectiveOpKind::AllGather => {
                let bytes = len.saturating_mul(std::mem::size_of::<T>());
                allgather_algo(bytes, team_pes) == AllGatherAlgo::Manual
            }
            CollectiveOpKind::AllReduce(_) => {
                len.saturating_mul(std::mem::size_of::<T>()) >= COLL_MANUAL_ALLREDUCE_MIN
            }
            _ => false,
        },
    }
}

pub(crate) mod lf_diag {
    use std::sync::atomic::{AtomicU64, Ordering};
    /// EAGAIN retries of a post, plus the spins of blocking collective waits that share `post_retry_tick`.
    pub(crate) static EAGAIN: AtomicU64 = AtomicU64::new(0);
    pub(crate) static GATE_CLOSES: AtomicU64 = AtomicU64::new(0);
    pub(crate) static GATE_WAITS: AtomicU64 = AtomicU64::new(0);
    pub(crate) static GATE_WAIT_NS: AtomicU64 = AtomicU64::new(0);
    pub(crate) static CQ_ENTRIES: AtomicU64 = AtomicU64::new(0);
    /// LF-GET-SMALL1: `fi_cq_read` calls that returned at least one entry.
    pub(crate) static CQ_READS: AtomicU64 = AtomicU64::new(0);
    /// LF-GET-SMALL1 round 2: per-operation registrations (`OptOfi::op_mr`).
    pub(crate) static OP_MRS: AtomicU64 = AtomicU64::new(0);
    pub(crate) fn report(pe: usize) {
        if std::env::var_os("LAMELLAR_LF_DIAG").is_none() {
            return;
        }
        let r = |c: &AtomicU64| c.load(Ordering::Relaxed);
        eprintln!(
            "LF_DIAG pe={pe} post_retries={} gate_closes={} gate_waits={} gate_wait_us={} cq_entries={} cq_reads={} op_mrs={}",
            r(&EAGAIN),
            r(&GATE_CLOSES),
            r(&GATE_WAITS),
            r(&GATE_WAIT_NS) / 1000,
            r(&CQ_ENTRIES),
            r(&CQ_READS),
            r(&OP_MRS)
        );
    }
}

/// LF-GET-SMALL1: the most CQ entries one `progress()` call reads (one `fi_cq_read`).
const CQ_BATCH_MAX: usize = 64;

/// LF-GET-SMALL1: entries per `progress()` call, `LAMELLAR_LF_CQ_BATCH` (1 to [`CQ_BATCH_MAX`], default 32; 1 is the
/// old behaviour). Read once per process.
fn cq_batch() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("LAMELLAR_LF_CQ_BATCH")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(32)
            .clamp(1, CQ_BATCH_MAX)
    })
}

/// LF-GET-SMALL1: background progress passes in a row that must see no new operation before
/// [`OptOfi::background_progress`] reads the CQ again.
const BG_QUIET_PASSES: u32 = 4;

/// LF-GET-SMALL1: the most background progress passes in a row that [`OptOfi::background_progress`] skips while
/// this PE keeps issuing, `LAMELLAR_LF_BG_DEFER` (default 0: read the CQ on every pass, waiting for the CQ lock, as
/// before). 0 is best at 16 and 32 nodes (k=1 8 B gets 1.96 us against 2.41 with 64 at 512 PEs; `am_latency` P2P
/// 29.3 us against 31.3 at 256 PEs, LF-GET-SMALL1 round 2). Read once per process.
fn bg_defer_max() -> u32 {
    static N: OnceLock<u32> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("LAMELLAR_LF_BG_DEFER")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0)
    })
}

/// `FI_MR_RELAXED_ORDERING` (rdma/fi_domain.h, libfabric 1.11+); the verbs provider maps it to
/// `IBV_ACCESS_RELAXED_ORDERING` when rdma-core has it, and other providers ignore it.
const FI_MR_RELAXED_ORDERING: u64 = 1 << 42;

/// LFBW-RO2: requested-key bit of a strict-order alias registration (see `OptOfi::reg_mr`).
const STRICT_ALIAS_KEY_BIT: u64 = 1 << 62;

/// LFBW-RO2: the strict-order key slot of an exchanged MR-info record when the region has no alias (the flag writes
/// then use the region's own key).
const NO_STRICT_KEY: u64 = u64::MAX;

/// Flags for this backend's memory registrations: `FI_MR_RELAXED_ORDERING` or none, chosen once per process by
/// `LAMELLAR_LF_MR_RELAXED_ORDERING` (see `env_var.rs`): `1` on, `0` off, `auto` (the default) on exactly where UCX's
/// `UCX_IB_PCI_RELAXED_ORDERING=auto` turns it on, see [`cpu_prefers_relaxed_order`]. LF-BW1: on AMD EPYC hosts without
/// PCIe relaxed ordering, concurrent RDMA reads from many processes of a node land at about a fifth of line rate.
fn mr_reg_flags() -> u64 {
    static FLAGS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *FLAGS.get_or_init(|| {
        let var = std::env::var("LAMELLAR_LF_MR_RELAXED_ORDERING");
        let auto = || {
            let on = cpu_prefers_relaxed_order();
            (on, if on { "auto, AMD Naples-Turin CPU" } else { "auto, not an AMD Naples-Turin CPU" })
        };
        let (on, why) = match var.as_deref().map(str::trim) {
            Ok("1") | Ok("true") | Ok("yes") | Ok("on") => (true, "LAMELLAR_LF_MR_RELAXED_ORDERING=1"),
            Ok("0") | Ok("false") | Ok("no") | Ok("off") => (false, "LAMELLAR_LF_MR_RELAXED_ORDERING=0"),
            Ok("auto") | Ok("") | Err(_) => auto(),
            Ok(other) => {
                eprintln!(
                    "[LAMELLAR WARNING] LAMELLAR_LF_MR_RELAXED_ORDERING={other:?} is not 0, 1 or auto; using auto"
                );
                auto()
            }
        };
        debug!(
            "libfabric memory registrations: PCIe relaxed ordering {} ({why})",
            if on { "on" } else { "off" }
        );
        if on { FI_MR_RELAXED_ORDERING } else { 0 }
    })
}

/// Whether this CPU is one on which UCX enables PCIe relaxed ordering by default. It mirrors UCX 1.20 (the vendored
/// copy in `lamellar-ucx-sys/ucx`) exactly: `ucs_cpu_prefer_relaxed_order` (src/ucs/arch/cpu.h) is true for vendor
/// `AuthenticAMD` and model Naples, Rome, Milan, Genoa or Turin, as `ucs_arch_get_cpu_model` (src/ucs/arch/x86_64/cpu.c)
/// decodes them from CPUID leaf 1. Not x86_64: false.
#[cfg(target_arch = "x86_64")]
fn cpu_prefers_relaxed_order() -> bool {
    #[allow(unused_unsafe)]
    // SAFETY: CPUID is available on every x86_64 CPU; leaves 0 and 1 are always defined.
    let (l0, l1) = unsafe { (std::arch::x86_64::__cpuid(0), std::arch::x86_64::__cpuid(1)) };
    // Vendor string: EBX, EDX, ECX of leaf 0.
    let amd = l0.ebx.to_le_bytes() == *b"Auth"
        && l0.edx.to_le_bytes() == *b"enti"
        && l0.ecx.to_le_bytes() == *b"cAMD";
    amd && amd_model_prefers_relaxed_order(l1.eax)
}

#[cfg(not(target_arch = "x86_64"))]
fn cpu_prefers_relaxed_order() -> bool {
    false
}

/// UCX's rule on CPUID leaf 1 EAX of an AMD CPU (`ucs_arch_get_cpu_model`): the family is the base family, plus the
/// extended family when the base family is 0xf; the model takes the extended model as its high nibble only for
/// families 0x6, 0x7, 0xf, 0x17 and 0x19. Then family 0x17 model 0x29 is Naples and 0x31 Rome; family 0x19 model 0x00 or
/// 0x01 Milan and 0x11 or 0x90 Genoa; family 0x1a model <= 0x2f, 0x40-0x4f or 0x60-0x7f Turin. (For family 0x1a the model
/// stays the 4-bit base model, so every family-0x1a CPU counts as Turin; that is UCX's behaviour and is kept.)
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
fn amd_model_prefers_relaxed_order(eax: u32) -> bool {
    let base_model = (eax >> 4) & 0xf;
    let base_family = (eax >> 8) & 0xf;
    let ext_model = (eax >> 16) & 0xf;
    let ext_family = (eax >> 20) & 0xff;
    let family = if base_family == 0xf {
        base_family + ext_family
    } else {
        base_family
    };
    let model = if matches!(family, 0x6 | 0x7 | 0xf | 0x17 | 0x19) {
        (ext_model << 4) | base_model
    } else {
        base_model
    };
    match family {
        0x17 => matches!(model, 0x29 | 0x31),
        0x19 => matches!(model, 0x00 | 0x01 | 0x11 | 0x90),
        0x1a => model <= 0x2f || (0x40..=0x4f).contains(&model) || (0x60..=0x7f).contains(&model),
        _ => false,
    }
}

#[cfg(test)]
mod relaxed_order_tests {
    use super::amd_model_prefers_relaxed_order as rule;

    /// CPUID leaf 1 EAX from family, model and stepping, encoded as the CPU reports them.
    fn eax(family: u32, model: u32, stepping: u32) -> u32 {
        let (base_family, ext_family) = if family >= 0xf {
            (0xf, family - 0xf)
        } else {
            (family, 0)
        };
        (ext_family << 20)
            | ((model >> 4) << 16)
            | (base_family << 8)
            | ((model & 0xf) << 4)
            | stepping
    }

    #[test]
    fn ucx_amd_models() {
        assert!(rule(eax(0x19, 0x01, 1))); // EPYC 7003 (Milan), e.g. 7543
        assert!(rule(eax(0x19, 0x00, 0))); // Milan
        assert!(rule(eax(0x19, 0x11, 1))); // EPYC 9004 (Genoa)
        assert!(rule(eax(0x19, 0x90, 0))); // UCX's second Genoa id
        assert!(rule(eax(0x17, 0x31, 0))); // EPYC 7002 (Rome)
        assert!(rule(eax(0x17, 0x29, 0))); // UCX's Naples id
        assert!(rule(eax(0x1a, 0x02, 0))); // EPYC 9005 (Turin)
        assert!(rule(eax(0x1a, 0x11, 0))); // any family 0x1a, as UCX (4-bit model)
    }

    #[test]
    fn other_amd_models_off() {
        assert!(!rule(eax(0x17, 0x01, 2))); // EPYC 7001: not in UCX's table
        assert!(!rule(eax(0x19, 0x21, 0))); // Zen 3 desktop
        assert!(!rule(eax(0x19, 0xa0, 0))); // Bergamo/Siena id: not in UCX's table
        assert!(!rule(eax(0x17, 0x71, 0))); // Zen 2 desktop
        assert!(!rule(eax(0x15, 0x01, 0))); // older families
        assert!(!rule(eax(0x6, 0x55, 4))); // an Intel-style family 6 encoding
    }
}

#[cold]
fn post_retry_tick(watch: &mut Option<crate::lamellae::comm::PeerWatch>, what: &str) {
    lf_diag::EAGAIN.fetch_add(1, Ordering::Relaxed);
    if let Err(msg) = watch
        .get_or_insert_with(crate::lamellae::comm::PeerWatch::new)
        .try_tick(what)
    {
        if std::thread::panicking() {
            eprintln!("{msg}");
            std::process::abort();
        }
        panic!("{msg}");
    }
}

/// T-10: why [`wait_tickets`] returned before every ticket was done.
pub(crate) enum TicketWaitError {
    /// Every ticket is settled and at least one of the ops completed in error. The thread that read the CQ error
    /// entry reported it; the provider is done with every buffer.
    Failed,
    /// This thread read a CQ error entry (perhaps another op's), or the peer liveness check failed (only with
    /// `ROFI_WAIT_TIMEOUT_MS` set, see `lamellae::comm::PeerWatch`). `in_flight`: some of the ops are not settled, so
    /// the provider may still read or write their buffers, which must then be leaked, never freed.
    Error { msg: String, in_flight: bool },
}

impl TicketWaitError {
    pub(crate) fn in_flight(&self) -> bool {
        matches!(
            self,
            Self::Error {
                in_flight: true,
                ..
            }
        )
    }

    /// The error message; `what` names the wait (e.g. "a libfabric get").
    pub(crate) fn message(&self, what: &str) -> String {
        match self {
            Self::Failed => format!(
                "[LAMELLAR ERROR] libfabric: {what} completed in error (the error was reported where its completion was \
                 read)"
            ),
            Self::Error { msg, .. } => msg.clone(),
        }
    }
}

/// T-10: polls of [`wait_tickets`] under one hold of the CQ lock, between two runs of its peer watch.
const TICKET_WAIT_POLLS: u32 = 64;

/// `Some` once every ticket is settled: `Ok` if every op succeeded.
fn tickets_settled(tickets: &[Arc<Ticket>]) -> Option<Result<(), TicketWaitError>> {
    let mut failed = false;
    for t in tickets {
        if t.is_done() {
            continue;
        }
        if !t.is_failed() {
            return None;
        }
        failed = true;
    }
    Some(if failed {
        Err(TicketWaitError::Failed)
    } else {
        Ok(())
    })
}

/// Self-driven wait for `tickets`: takes `comm_group.lock` blocking (same pattern as the baseline
/// `libfabric_basic_lamellae`'s `wait_for_cntr`) and calls `progress()` itself until every ticket completes. No
/// cross-thread wake needed: this thread is the one making progress.
///
/// T-10: it ends early instead of spinning for good when the ops cannot complete:
/// - an op completed in error: its ticket is marked failed by whichever thread read the error entry
///   ([`TicketWaitError::Failed`] once all are settled);
/// - this thread reads a CQ error entry ([`TicketWaitError::Error`]; the old `progress()` panicked right there);
/// - the peer-failure policy of ROFI-B2-LAM1 (`lamellae::comm::PeerWatch`, the same as for barriers and active
///   message waits): with `ROFI_WAIT_TIMEOUT_MS` set, once the wait has lasted that long a liveness check reads a word
///   from every other PE, and a peer that fails it ends the wait ([`TicketWaitError::Error`]). Without the setting the
///   watch is inert (a load and a branch every [`TICKET_WAIT_POLLS`] polls).
///
/// It never panics itself, so the futures' `Drop` can use it while unwinding, and can leak the buffers of an op that is
/// still in flight before it reports anything.
pub(crate) fn wait_tickets(
    tickets: &[Arc<Ticket>],
    ofi: &OptOfi,
    what: &str,
) -> Result<(), TicketWaitError> {
    let cg = &ofi.comm_group;
    let in_flight = || tickets.iter().any(|t| !t.is_settled());
    let mut watch = crate::lamellae::comm::PeerWatch::new();
    loop {
        {
            let _guard = cg.lock.lock();
            for _ in 0..TICKET_WAIT_POLLS {
                if let Some(r) = tickets_settled(tickets) {
                    return r;
                }
                if let Err(msg) = cg.try_progress() {
                    return Err(TicketWaitError::Error {
                        msg: format!("Error reading CQ: {msg}"),
                        in_flight: in_flight(),
                    });
                }
                std::thread::yield_now();
            }
        }
        // the lock is released here: the liveness check posts and progresses its own gets
        if let Err(msg) = watch.try_tick(what) {
            return Err(TicketWaitError::Error {
                msg,
                in_flight: in_flight(),
            });
        }
    }
}

/// Wraps a leaked `Arc<Ticket>` pointer together with the `fi_context` storage the provider
/// requires (domain hints set `mode = FI_CONTEXT`) for any op issued through a msg-variant call
/// with `FI_COMPLETION` set. `fi_ctx` is the first field so the pointer passed to libfabric as
/// the op's `context` and the pointer returned in the CQ entry's `op_context` are both exactly
/// this struct's address — the provider only ever reads/writes the first `sizeof(fi_context)`
/// (32) bytes, per the FI_CONTEXT mode contract, leaving `ticket` untouched.
#[repr(C)]
struct TicketCtx {
    // fi_context2 (64B), not fi_context (32B): the chosen info's mode is zeroed, so nothing
    // pins the provider stack to FI_CONTEXT; any layer using the FI_CONTEXT2-sized scratch
    // would otherwise overrun this small heap box into `ticket` / the next chunk.
    fi_ctx: libfabric_sys::fi_context2,
    ticket: *const Ticket,
    // C1: the op is a collective (`post_collective_ctx`), so its completion also counts in `coll_cnt_completed`, which
    // `wait_for_collectives`/`poll_wait_for_collectives`/`collective_in_flight` compare with `coll_cnt_issued`
    coll: bool,
}

impl TicketCtx {
    /// Leaks `ticket` into a new context pointer suitable for passing as an op's `context`
    /// argument. Must be paired with exactly one [`Self::reclaim`] call (done by the CQ drain
    /// path) or the `Ticket` (and the small `TicketCtx` box) leaks forever.
    fn leak(ticket: Arc<Ticket>) -> *mut std::ffi::c_void {
        Self::leak_kind(ticket, false)
    }

    /// [`Self::leak`] for a collective's context (C1, see the `coll` field).
    fn leak_coll(ticket: Arc<Ticket>) -> *mut std::ffi::c_void {
        Self::leak_kind(ticket, true)
    }

    fn leak_kind(ticket: Arc<Ticket>, coll: bool) -> *mut std::ffi::c_void {
        let boxed = Box::new(TicketCtx {
            fi_ctx: libfabric_sys::fi_context2 {
                internal: [std::ptr::null_mut(); 8],
            },
            ticket: Arc::into_raw(ticket),
            coll,
        });
        crate::lamellae::comm::TRACKED_INFLIGHT.fetch_add(1, Ordering::Relaxed);
        Box::into_raw(boxed).cast::<std::ffi::c_void>()
    }

    /// Reverses [`Self::leak`]/[`Self::leak_coll`]: reclaims the `Box<TicketCtx>` and the `Arc<Ticket>` it carried, and
    /// whether it was a collective's. `ctx` must be a pointer produced by `leak`/`leak_coll` and not already reclaimed.
    unsafe fn reclaim(ctx: *mut std::ffi::c_void) -> (Arc<Ticket>, bool) {
        // SAFETY: `ctx` was produced by `leak` via `Box::into_raw` of a `TicketCtx` and has not been reclaimed yet (contract of `reclaim`).
        let boxed = unsafe { Box::from_raw(ctx.cast::<TicketCtx>()) };
        crate::lamellae::comm::TRACKED_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
        // SAFETY: `boxed.ticket` came from `Arc::into_raw` in `leak` and this is the single reclamation of that strong count.
        (unsafe { Arc::from_raw(boxed.ticket) }, boxed.coll)
    }
}

/// T-10: what [`OptOfi::probe_peers`] reads: the start of every other PE's runtime allocation (`(pe, rma address,
/// key)`), into the slot `dst + 8 * pe` of this PE's (registered, `desc`).
struct PeerProbe {
    dst: usize,
    desc: usize,
    targets: Vec<(usize, u64, u64)>,
}

pub(crate) struct CommGroup {
    mapped_addresses: Vec<u64>,
    ep: *mut libfabric_sys::fid_ep,
    cq: *mut libfabric_sys::fid_cq,
    put_cntr: *mut libfabric_sys::fid_cntr,
    get_cntr: *mut libfabric_sys::fid_cntr,
    av: *mut libfabric_sys::fid_av,
    eq: *mut libfabric_sys::fid_eq,
    info_entry: *mut libfabric_sys::fi_info,
    put_cnt: AtomicU64,
    get_cnt: AtomicU64,
    coll_cnt_issued: AtomicU64,
    coll_cnt_completed: AtomicU64,
    barrier_impl: RwLock<BarrierImpl>,
    lock: Mutex<()>,
    // Serializes blocking `post_collective` issue + completion wait per PE. Completion is
    // matched by count (`coll_cnt_completed >= cnt`), which is only exact with one
    // collective in flight: otherwise another thread's barrier/allgather completing could
    // release this waiter early, and e.g. `collective_exchange_mr_info` would free its
    // allgather buffers while the coll provider still writes into them.
    coll_lock: Mutex<()>,
    // Serializes `fi_join_collective` issue + `wait_for_join_event` per PE. Separate from
    // `lock` so a join waiter never holds the CQ lock across its whole wait (the old
    // starvation hang). Without it, concurrent joins on one PE drain the shared EQ and
    // one waiter can consume (and previously dropped) another's FI_JOIN_COMPLETE.
    join_lock: Mutex<()>,
    // FI_JOIN_COMPLETE contexts read by a waiter they didn't belong to. Belt-and-braces
    // with `join_lock`; checked before each EQ read.
    pending_join_events: Mutex<Vec<usize>>,
    // LF-COLLDROP1: buffers of dropped collective futures whose collective has completed, taken from the ticket by
    // `progress()` (which holds `lock`, so must not drop them itself) and dropped by `drain_deferred`, which runs with
    // no CommGroup lock held. `deferred_len` is their number, so the drain is one atomic load when there are none. They
    // can hold an `Arc<OptOfi>` (a `LibfabricAlloc`), so they must be drained before teardown: `OptOfi::quiesce`, which
    // the team drop and `LibfabricComm::drop` both call, drains after waiting for every collective.
    deferred: Mutex<Vec<Box<dyn Send>>>,
    deferred_len: AtomicUsize,
    /// T-23 (c): closed by a counter wait that other threads' issue starves (see [`IssueGate`]).
    issue_gate: IssueGate,
    /// LF-GET-SMALL1: `put_cnt + get_cnt` as the last background progress pass saw it, the passes in a row that saw
    /// it unchanged (at most [`BG_QUIET_PASSES`]), and the passes skipped in a row (see
    /// [`OptOfi::background_progress`]).
    bg_seen_issued: AtomicU64,
    bg_quiet: AtomicU32,
    bg_skips: AtomicU32,
}

unsafe impl Send for CommGroup {}
unsafe impl Sync for CommGroup {}

/// LFWAIT1-COST1: successful polls of `wait_for_cntr` between two reads of the counter's error count.
const CNTR_ERR_CHECK_POLLS: u32 = 64;

/// T-23 (c): passes of a [`cntr_wait_loop`] that has not finished, while other threads have issued operations on its
/// counter since it started, before it closes the [`IssueGate`].
const GATE_AFTER_PASSES: u32 = 1024;
/// T-23 (c): passes a [`cntr_wait_loop`] keeps the [`IssueGate`] closed at most; it then opens it and counts
/// [`GATE_AFTER_PASSES`] again, so a long wait (a large transfer) only slows the other threads' issue, never stops it.
const GATE_HOLD_PASSES: u32 = 4096;
/// T-23 (c): the longest an issuing thread waits at a closed [`IssueGate`], whatever the waiter does.
const GATE_MAX_WAIT: std::time::Duration = std::time::Duration::from_millis(10);

std::thread_local! {
    /// Gates this thread holds closed. It never waits at a gate itself: the peer liveness check that its wait runs
    /// posts gets of its own.
    static GATE_HELD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// T-23 (c): lets a starving counter wait make the other threads pause their issue.
///
/// A counter wait ([`cntr_wait_loop`]) can only finish at a moment when every operation counted on its counter has
/// completed (see there for why nothing less is sound), so while other threads keep issuing, such a moment may not
/// come: the waiter starves. Once a wait has gone [`GATE_AFTER_PASSES`] passes without finishing while the issued
/// count kept growing, it closes this gate. The issue paths (`post_put`, `post_put_inject`, `post_get`,
/// `post_ticketed`) wait at a closed gate before they count a new operation, progressing the CQ, until it opens or for
/// [`GATE_MAX_WAIT`] at most; the operations already in flight then complete and the wait finishes. The waiter opens
/// it again when it finishes, or after [`GATE_HOLD_PASSES`] passes. The gate only delays issue, so no operation and no
/// result changes, and since no issuer waits at it for more than [`GATE_MAX_WAIT`] it cannot deadlock (an issuer whose
/// operation another PE needs before it can progress the waiter's operations still goes ahead). An open gate costs
/// the issue path one relaxed load.
pub(crate) struct IssueGate {
    closed: AtomicUsize,
}

impl IssueGate {
    const fn new() -> Self {
        Self {
            closed: AtomicUsize::new(0),
        }
    }

    #[inline(always)]
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed) != 0
    }

    /// Called by each issue path before it counts a new operation.
    #[inline(always)]
    fn pass(&self, cg: &CommGroup) {
        if self.is_closed() {
            self.wait_open(cg);
        }
    }

    #[cold]
    #[inline(never)]
    fn wait_open(&self, cg: &CommGroup) {
        if GATE_HELD.with(std::cell::Cell::get) != 0 {
            return;
        }
        let t0 = std::time::Instant::now();
        lf_diag::GATE_WAITS.fetch_add(1, Ordering::Relaxed);
        while self.is_closed() && t0.elapsed() < GATE_MAX_WAIT {
            if let Some(_lock) = cg.lock.try_lock() {
                cg.progress();
            }
            std::thread::yield_now();
        }
        // A u64 of nanoseconds is 584 years: saturate rather than truncate.
        let waited = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        lf_diag::GATE_WAIT_NS.fetch_add(waited, Ordering::Relaxed);
    }

    fn close(&self) -> GateHold<'_> {
        lf_diag::GATE_CLOSES.fetch_add(1, Ordering::Relaxed);
        self.closed.fetch_add(1, Ordering::SeqCst);
        GATE_HELD.with(|c| c.set(c.get() + 1));
        GateHold(self)
    }
}

/// An [`IssueGate`] closed by this thread; dropping it (also when unwinding) opens it.
struct GateHold<'a>(&'a IssueGate);

impl Drop for GateHold<'_> {
    fn drop(&mut self) {
        self.0.closed.fetch_sub(1, Ordering::SeqCst);
        GATE_HELD.with(|c| c.set(c.get() - 1));
    }
}

/// The loop of `CommGroup::wait_for_cntr`, separated from libfabric so it can be unit tested. `read` is the cheap
/// locked counter read; `try_poll(check_err)` progresses and returns the success count, `None` on lock contention, or
/// `Err(failed)` when `check_err` was set and the error count is non-zero. `on_pass` runs once per pass (the peer
/// watch). Returns `Err(failed)` instead of finishing once an error is seen.
///
/// When it finishes (T-23 c): at the first sample where the success count, read first, is at least the issued count
/// `pending`, read after it. Every operation counted before that second read has then completed (`cntr <= cnt` always
/// holds, see `post_put_inject`), in particular every one issued before the wait started. The old loop also wanted
/// the issued count unchanged across two samples, so a thread that kept issuing kept a waiter spinning. A wait cannot
/// be made to cover only the operations issued before it started: operations complete out of order, so a success
/// count of N does not say which N completed. Hence the [`IssueGate`] for a wait that still starves.
///
/// Why reading the error count only every [`CNTR_ERR_CHECK_POLLS`] polls cannot miss an error (AUDIT-LFWAIT1): a
/// failed operation is counted in `pending` but never in the success count, so `cur_cnt < expected_cnt` holds for
/// the rest of this wait and the loop cannot finish. It keeps polling, and the poll count reaches the next multiple
/// within [`CNTR_ERR_CHECK_POLLS`] successful polls, where the error count is read and returned. A wait that does
/// finish saw every operation it waited for succeed, so skipping the read there loses nothing. The check is
/// periodic, not tied to a stall of the success count, so other threads' completions on the same counter cannot
/// postpone it.
fn cntr_wait_loop(
    pending: &AtomicU64,
    gate: &IssueGate,
    mut read: impl FnMut() -> u64,
    mut try_poll: impl FnMut(bool) -> Option<Result<u64, u64>>,
    mut on_pass: impl FnMut(),
) -> Result<(), u64> {
    // the success count first, the issued count second (see above)
    if read() >= pending.load(Ordering::SeqCst) {
        return Ok(());
    }
    let start = pending.load(Ordering::SeqCst);
    let mut polls: u32 = 0;
    let mut passes: u32 = 0;
    let mut hold: Option<GateHold<'_>> = None;
    loop {
        let check_err = polls % CNTR_ERR_CHECK_POLLS == CNTR_ERR_CHECK_POLLS - 1;
        if let Some(r) = try_poll(check_err) {
            polls = polls.wrapping_add(1);
            let done = r?;
            if done >= pending.load(Ordering::SeqCst) {
                return Ok(());
            }
        }
        passes += 1;
        match hold {
            None if passes >= GATE_AFTER_PASSES && pending.load(Ordering::Relaxed) > start => {
                hold = Some(gate.close());
                passes = 0;
            }
            Some(_) if passes >= GATE_HOLD_PASSES => {
                hold = None;
                passes = 0;
            }
            _ => {}
        }
        on_pass();
        std::thread::yield_now();
    }
}

#[cfg(test)]
mod cntr_wait_tests {
    use super::{CNTR_ERR_CHECK_POLLS, GATE_AFTER_PASSES, GATE_HELD, IssueGate, cntr_wait_loop};
    use std::cell::Cell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// A fake counter: `ops` issued, `ok` of them complete one per poll, the rest fail. Returns the wait's result,
    /// the number of successful polls and the number of error-count reads.
    fn run(ops: u64, ok: u64, contended_every: u32) -> (Result<(), u64>, u32, u32) {
        let pending = AtomicU64::new(ops);
        let gate = IssueGate::new();
        let done = Cell::new(0u64);
        let (polls, err_reads, tries) = (Cell::new(0u32), Cell::new(0u32), Cell::new(0u32));
        let res = cntr_wait_loop(
            &pending,
            &gate,
            || done.get(),
            |check_err| {
                tries.set(tries.get() + 1);
                if contended_every != 0 && tries.get() % contended_every == 0 {
                    return None;
                }
                polls.set(polls.get() + 1);
                if done.get() < ok {
                    done.set(done.get() + 1);
                }
                if check_err {
                    err_reads.set(err_reads.get() + 1);
                    let failed = ops - ok;
                    // the fake reports a failure only once the successful ones have finished
                    if failed != 0 && done.get() == ok {
                        return Some(Err(failed));
                    }
                }
                Some(Ok(done.get()))
            },
            || {},
        );
        (res, polls.get(), err_reads.get())
    }

    #[test]
    fn all_succeed_finishes_without_error_reads_on_short_waits() {
        let (res, polls, err_reads) = run(3, 3, 0);
        assert_eq!(res, Ok(()));
        assert!(polls < CNTR_ERR_CHECK_POLLS);
        assert_eq!(err_reads, 0);
    }

    #[test]
    fn nothing_in_flight_finishes_without_polling() {
        let (res, polls, _) = run(0, 0, 0);
        assert_eq!(res, Ok(()));
        assert_eq!(polls, 0);
    }

    #[test]
    fn long_wait_reads_error_count_periodically() {
        let n = 10 * CNTR_ERR_CHECK_POLLS as u64;
        let (res, polls, err_reads) = run(n, n, 0);
        assert_eq!(res, Ok(()));
        assert_eq!(err_reads, polls / CNTR_ERR_CHECK_POLLS);
    }

    #[test]
    fn failed_op_is_reported_not_hung() {
        for (ops, ok) in [(1, 0), (5, 4), (1000, 999)] {
            let (res, polls, _) = run(ops, ok, 0);
            assert_eq!(res, Err(ops - ok));
            // seen within one check period of the success count stalling
            assert!(polls as u64 <= ok + CNTR_ERR_CHECK_POLLS as u64);
        }
    }

    #[test]
    fn failed_op_is_reported_under_lock_contention() {
        let (res, _, _) = run(10, 7, 2);
        assert_eq!(res, Err(3));
    }

    /// T-23 (c): another thread issues one operation per poll and one completes per poll, so one is always in flight
    /// and the issued count never stops moving. The old loop (two equal samples) never finished; this one closes the
    /// gate, the fake issuer honours it, the last operation completes and the wait finishes.
    #[test]
    fn waiter_is_not_starved_by_continuous_issue() {
        let pending = AtomicU64::new(1);
        let gate = IssueGate::new();
        let done = Cell::new(0u64);
        let polls = Cell::new(0u32);
        let closed_seen = Cell::new(false);
        let res = cntr_wait_loop(
            &pending,
            &gate,
            || done.get(),
            |_| {
                polls.set(polls.get() + 1);
                assert!(polls.get() < 100 * GATE_AFTER_PASSES, "the wait starved");
                if gate.is_closed() {
                    closed_seen.set(true);
                } else {
                    pending.fetch_add(1, Ordering::SeqCst);
                }
                done.set(done.get() + 1);
                Some(Ok(done.get()))
            },
            || {},
        );
        assert_eq!(res, Ok(()));
        assert!(closed_seen.get());
        assert!(
            polls.get() <= GATE_AFTER_PASSES + 2,
            "polls {}",
            polls.get()
        );
        // the gate is open again and this thread holds none
        assert!(!gate.is_closed());
        assert_eq!(GATE_HELD.with(Cell::get), 0);
    }

    /// T-23 (c): a long wait (the in-flight operation takes many polls) with a thread issuing all along: the gate is
    /// closed for at most `GATE_HOLD_PASSES` passes at a time, so the issuer keeps going.
    #[test]
    fn gate_is_reopened_during_a_long_wait() {
        let pending = AtomicU64::new(1);
        let gate = IssueGate::new();
        let (passes, open_after_close) = (Cell::new(0u32), Cell::new(0u32));
        let was_closed = Cell::new(false);
        let slow = 3 * (super::GATE_AFTER_PASSES + super::GATE_HOLD_PASSES);
        let res = cntr_wait_loop(
            &pending,
            &gate,
            || 0,
            |_| {
                passes.set(passes.get() + 1);
                let closed = gate.is_closed();
                if was_closed.get() && !closed {
                    open_after_close.set(open_after_close.get() + 1);
                }
                was_closed.set(closed);
                if !closed {
                    pending.fetch_add(1, Ordering::SeqCst);
                }
                // nothing completes until `slow` passes, then everything at once
                Some(Ok(if passes.get() >= slow {
                    pending.load(Ordering::SeqCst)
                } else {
                    0
                }))
            },
            || {},
        );
        assert_eq!(res, Ok(()));
        assert!(open_after_close.get() >= 2, "{}", open_after_close.get());
        assert!(!gate.is_closed());
    }

    /// T-23 (c) with real threads: an issuer thread that honours the gate as the issue paths do, and a waiter.
    #[test]
    fn waiter_finishes_while_a_thread_issues() {
        let pending = Arc::new(AtomicU64::new(1));
        let done = Arc::new(AtomicU64::new(0));
        let gate = Arc::new(IssueGate::new());
        let stop = Arc::new(AtomicBool::new(false));
        let issuer = {
            let (pending, gate, stop) = (pending.clone(), gate.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if !gate.is_closed() {
                        pending.fetch_add(1, Ordering::SeqCst);
                    }
                    std::thread::yield_now();
                }
            })
        };
        for _ in 0..20 {
            let res = cntr_wait_loop(
                &pending,
                &gate,
                || done.load(Ordering::SeqCst),
                |_| {
                    // complete one in-flight operation per poll, never more than were issued
                    let p = pending.load(Ordering::SeqCst);
                    let d = done.load(Ordering::SeqCst);
                    if d < p {
                        done.store(d + 1, Ordering::SeqCst);
                    }
                    Some(Ok(done.load(Ordering::SeqCst)))
                },
                || {},
            );
            assert_eq!(res, Ok(()));
        }
        stop.store(true, Ordering::Relaxed);
        issuer.join().unwrap();
    }
}

impl CommGroup {
    fn wait_for_join_event(&self, ctx: *mut std::ffi::c_void) {
        // `fi_eq_read` targets `self.eq`, a separate fabric object from the CQ -- it needs
        // no lock of its own. Only the `self.progress()` call below touches the CQ, so it
        // alone needs `self.lock`, and it must take it via `try_lock` (not a blocking
        // `.lock()`) -- another thread may be holding it for its own blocking wait (e.g.
        // `wait_tickets`/`wait_for_cntr`), and losing that race here should just skip this
        // iteration's progress and retry next time around rather than stall this join.
        loop {
            {
                let mut pending = self.pending_join_events.lock();
                if let Some(i) = pending.iter().position(|c| *c == ctx as usize) {
                    pending.swap_remove(i);
                    return;
                }
            }
            let mut event_entry = MaybeUninit::<libfabric_sys::fi_eq_entry>::uninit();
            let mut event_type = 0;
            let ret = unsafe {
                fab(|| {
                    libfabric_sys::inlined_fi_eq_read(
                        self.eq,
                        &raw mut event_type,
                        event_entry.as_mut_ptr().cast::<libc::c_void>(),
                        std::mem::size_of::<libfabric_sys::fi_eq_cm_entry>(),
                        0,
                    )
                })
            };

            if ret >= 0 {
                let entry = unsafe { event_entry.assume_init() };
                if event_type == libfabric_sys::FI_JOIN_COMPLETE {
                    if entry.context == ctx {
                        return;
                    }
                    self.pending_join_events.lock().push(entry.context as usize);
                } else {
                    eprintln!(
                        "[LAMELLAR WARNING] unexpected EQ event {} while waiting for join",
                        event_type
                    );
                }
            } else if ret != -(libfabric_sys::FI_EAGAIN as isize) {
                panic!("Error reading EQ: {}", ret);
            }

            if let Some(_lock) = self.lock.try_lock() {
                self.progress();
            }
            std::thread::yield_now();
        }
    }

    /// Reads a single CQ entry and dispatches by its `op_context`: a null context means the
    /// completion belongs to the old collective counting scheme (`coll_cnt_issued`/
    /// `coll_cnt_completed`), unchanged from before Stage 2. A non-null context is a
    /// [`TicketCtx`] leaked by a ticket-based (put/get/atomic Future) op — reclaim it and mark
    /// the ticket done. Every caller of `progress()` already holds `self.lock` (or, for the
    /// poll variants, opportunistically `try_lock`s it), so this never races another CQ read.
    ///
    /// A blocking `fi_cq_sread`-based variant of this was tried and reproducibly hung real-HW
    /// `am_latency` runs on the verbs provider -- the same class of problem already documented
    /// on `wait_for_cntr` for `fi_cntr_wait`: this provider's
    /// blocking wait primitives are not reliable here even with a bounded timeout. Reverted;
    /// stick to non-blocking `fi_cq_read`, self-driven by whichever thread is waiting.
    fn progress(&self) {
        if let Err(msg) = self.try_progress() {
            panic!("Error reading CQ: {msg}");
        }
    }

    /// [`Self::progress`] that returns a CQ error (its text, after `Error reading CQ: `) instead of panicking (T-10).
    /// The failed op's ticket, if it has one, is marked failed either way (see [`Self::decode_cq_error`]).
    ///
    /// LF-GET-SMALL1: one call reads up to [`cq_batch`] entries (one `fi_cq_read`), not one. The managed ops' tickets
    /// are reaped only by the command queue's receive loop (`background_flush`, once per pass over every PE), so with
    /// one entry per call a PE with many gets in flight completed one get per loop pass, whatever its window.
    fn try_progress(&self) -> Result<(), String> {
        let mut cq_entries =
            [const { MaybeUninit::<libfabric_sys::fi_cq_entry>::uninit() }; CQ_BATCH_MAX];
        let ret = unsafe {
            fab(|| {
                libfabric_sys::inlined_fi_cq_read(
                    self.cq,
                    cq_entries.as_mut_ptr().cast::<libc::c_void>(),
                    cq_batch(),
                )
            })
        };

        if ret >= 0 {
            let ret = ret.cast_unsigned();
            lf_diag::CQ_ENTRIES.fetch_add(ret as u64, Ordering::Relaxed);
            lf_diag::CQ_READS.fetch_add(1, Ordering::Relaxed);
            for cq_entry in &cq_entries[..ret] {
                // SAFETY: `fi_cq_read` wrote `ret` (<= the requested count) entries at the start of the array.
                let entry = unsafe { cq_entry.assume_init_read() };
                self.complete_entry(entry.op_context);
            }
        } else if ret != -(libfabric_sys::FI_EAGAIN as isize) {
            return Err(format!("{} ({})", ret, self.decode_cq_error()));
        }
        Ok(())
    }

    /// Dispatches one successful CQ entry by its `op_context` (see [`Self::progress`]).
    fn complete_entry(&self, op_context: *mut std::ffi::c_void) {
        if op_context.is_null() {
            self.coll_cnt_completed.fetch_add(1, Ordering::SeqCst);
        } else {
            // SAFETY: every non-null op context is a `TicketCtx` leaked at post and reclaimed exactly once (an op has
            // one completion, successful or failed).
            let (ticket, coll) = unsafe { TicketCtx::reclaim(op_context) };
            if coll {
                // a ticketed collective (C1) still counts like every other collective, before its own waiter is
                // released
                self.coll_cnt_completed.fetch_add(1, Ordering::SeqCst);
                // LF-COLLDROP1: the buffers of its dropped future, if any, can go now, but not under `self.lock`
                if let Some(parked) = ticket.complete_coll() {
                    self.defer_drop(parked);
                }
            } else {
                ticket.complete();
            }
        }
    }

    /// LF-COLLDROP1: queue `parked` for [`Self::drain_deferred`]. Called from `progress()`, under `self.lock`.
    fn defer_drop(&self, parked: Box<dyn Send>) {
        self.deferred.lock().push(parked);
        self.deferred_len.fetch_add(1, Ordering::Release);
    }

    /// LF-COLLDROP1: drops the buffers of completed collectives whose futures were dropped early. Must be called with
    /// neither `self.lock` nor `self.coll_lock` held: the drops can free a `LibfabricAlloc` (which waits for puts and
    /// gets) or a user buffer.
    fn drain_deferred(&self) {
        if self.deferred_len.load(Ordering::Acquire) == 0 {
            return;
        }
        let parked = std::mem::take(&mut *self.deferred.lock());
        self.deferred_len.fetch_sub(parked.len(), Ordering::AcqRel);
        drop(parked);
    }

    /// Drains and decodes a pending CQ error entry via `fi_cq_readerr`/`fi_cq_strerror`,
    /// mirroring rofi's error-reporting helpers (`rofi_transport_ctx_check_err` et al.,
    /// transport.c). Called only from error paths after a non-EAGAIN error was observed,
    /// so failure to read a useful entry still degrades to *some* message.
    ///
    /// T-10: the entry's op is done in error, so when it carries a ticket the ticket is reclaimed and marked failed
    /// ([`Ticket::fail`]): whoever waits for that op stops waiting, also on another thread than the one reporting the
    /// error here. Before, only this thread panicked, and a waiter elsewhere spun for good.
    fn decode_cq_error(&self) -> String {
        let mut err_entry = MaybeUninit::<libfabric_sys::fi_cq_err_entry>::uninit();
        // SAFETY: `cq` is this CommGroup's open CQ and `err_entry` is a writable fi_cq_err_entry.
        let ret = unsafe {
            fab(|| libfabric_sys::inlined_fi_cq_readerr(self.cq, err_entry.as_mut_ptr(), 0))
        };
        if ret <= 0 {
            return format!("fi_cq_readerr failed: {}", ret);
        }
        let entry = unsafe { err_entry.assume_init() };
        if !entry.op_context.is_null() {
            // SAFETY: as for a successful entry in `try_progress`: every non-null op context is a `TicketCtx` leaked at
            // post and reclaimed exactly once, here or there (an op has one completion, successful or failed).
            let (ticket, _coll) = unsafe { TicketCtx::reclaim(entry.op_context) };
            if let Some(parked) = ticket.fail() {
                self.defer_drop(parked);
            }
        }
        let msg = unsafe {
            let ptr = libfabric_sys::inlined_fi_cq_strerror(
                self.cq,
                entry.prov_errno,
                entry.err_data,
                std::ptr::null_mut(),
                0,
            );
            if ptr.is_null() {
                "<no error string>".to_string()
            } else {
                std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        };
        format!(
            "err={} prov_errno={} ({})",
            entry.err, entry.prov_errno, msg
        )
    }

    /// True when every put and get issued so far has completed. The completion counters are read first and the issued
    /// counts after, so `completed >= issued` proves everything issued before the call finished (see
    /// `poll_wait_for_cntr`).
    fn quiescent(&self) -> bool {
        let tx = self.read_cntr_locked(self.put_cntr);
        let rx = self.read_cntr_locked(self.get_cntr);
        tx >= self.put_cnt.load(Ordering::SeqCst) && rx >= self.get_cnt.load(Ordering::SeqCst)
    }

    /// Only this PE's puts and gets (the tx and rx counters), not collectives.
    pub(crate) fn wait_rma(&self) {
        self.wait_for_tx_cntr();
        trace!("wait_rma put done");
        self.wait_for_rx_cntr();
        trace!("wait_rma get done");
    }

    pub(crate) fn wait_all(&self) {
        trace!("wait_all");
        self.wait_for_tx_cntr();
        trace!("wait_all put done");
        self.wait_for_rx_cntr();
        trace!("wait_all get done");
        self.wait_for_collectives();
        trace!("wait_all collective done");
        trace!("wait_all done");
    }

    fn wait_for_tx_cntr(&self) {
        self.wait_for_cntr(&self.put_cnt, self.put_cntr, "tx");
    }

    fn wait_for_rx_cntr(&self) {
        self.wait_for_cntr(&self.get_cnt, self.get_cntr, "rx");
    }

    // Neither loop below holds `self.lock` across the whole wait -- only around the
    // `self.progress()` calls that actually touch the CQ. A blocking `.lock()` held for
    // the duration would compete unfairly against another thread's own blocking wait
    // (e.g. `wait_tickets`/`wait_for_cntr`) and can starve for the full wait (observed
    // live: a multi-minute hang in the analogous `wait_for_join_event` case, fixed the
    // same way -- try_lock and just skip progress this iteration on contention).
    fn wait_for_collectives(&self) {
        // ROFI-B2-LAM1 / T-10: inert unless `ROFI_WAIT_TIMEOUT_MS` is set (see `lamellae::comm::PeerWatch`)
        let mut watch = crate::lamellae::comm::PeerWatch::new();
        if let Some(_lock) = self.lock.try_lock() {
            self.progress();
        }
        // T-23 (c): the completed count first, the issued count second, as in `poll_wait_for_collectives`; one such
        // sample with `completed >= issued` proves every collective issued before it finished. The old loop also
        // wanted the issued count unchanged over a second sample, which let a thread that kept issuing starve this one.
        while self.coll_cnt_completed.load(Ordering::SeqCst)
            < self.coll_cnt_issued.load(Ordering::SeqCst)
        {
            if let Some(_lock) = self.lock.try_lock() {
                self.progress();
            }
            crate::lamellae::comm::blocking_progress();
            watch.tick("waiting for this PE's libfabric collectives");
            std::thread::yield_now();
        }
    }

    /// Every `fi_cntr_read`/`fi_cntr_readerr`/`fi_cntr_wait` runs `cntr->progress` ->
    /// `ep->progress`, which for rxm with FI_COLLECTIVE is `rxm_ep_progress_coll`
    /// (libfabric 1.22 rxm_ep.c/util_cntr.c) -- it walks and frees the coll provider's
    /// unlocked work queues exactly like `fi_cq_read` does. So cntr access must hold
    /// `self.lock` like `progress()`; unlocked reads raced the CQ path and double-freed
    /// coll work items (glibc heap corruption). Returns None on lock contention.
    ///
    /// AUDIT-LFWAIT1: with `check_err` it also reads the counter's error count and returns it as `Err` once an
    /// operation counted on it has failed (the caller panics). A failed operation never increments the success count,
    /// so a wait for `cntr >= pending` would otherwise spin forever, and every later blocking op, `wait_all` and barrier
    /// with it, whenever the error is not seen as a CQ error entry by this thread (the provider reports it on the counter
    /// only, or another thread's `progress` read the entry).
    ///
    /// LFWAIT1-COST1: `fi_cntr_readerr` is not a plain memory read. In the util counter (rxm) it runs
    /// `cntr->progress` first, a full endpoint progress pass, just like `fi_cntr_read`. Reading it on every poll cost
    /// about 4% of the barrier, so `wait_for_cntr` asks for it only every [`CNTR_ERR_CHECK_POLLS`] polls.
    fn try_progress_read_cntr(
        &self,
        cntr: *mut libfabric_sys::fid_cntr,
        check_err: bool,
    ) -> Option<Result<u64, u64>> {
        let _lock = self.lock.try_lock()?;
        self.progress();
        // SAFETY: `cntr` is one of this CommGroup's open counters (`put_cntr`/`get_cntr`), and `self.lock` is held, as
        // every counter access needs (see above).
        let done = unsafe { fab(|| libfabric_sys::inlined_fi_cntr_read(cntr)) };
        if check_err {
            // SAFETY: as for `fi_cntr_read` just above.
            let failed = unsafe { fab(|| libfabric_sys::inlined_fi_cntr_readerr(cntr)) };
            if failed != 0 {
                return Some(Err(failed));
            }
        }
        Some(Ok(done))
    }

    fn read_cntr_locked(&self, cntr: *mut libfabric_sys::fid_cntr) -> u64 {
        let _lock = self.lock.lock();
        // SAFETY: `cntr` is one of this CommGroup's open counters, and `self.lock` is held.
        unsafe { fab(|| libfabric_sys::inlined_fi_cntr_read(cntr)) }
    }

    // Pure polling: no `fi_cntr_wait` (it would have to hold `self.lock` for its whole
    // timeout, starving other waiters -- the old starvation hang). Whoever gets the lock
    // progresses the CQ and reads the cntr; everyone else yields and retries.
    fn wait_for_cntr(&self, pending: &AtomicU64, cntr: *mut libfabric_sys::fid_cntr, dir: &str) {
        // ROFI-B2-LAM1 / T-10: inert unless `ROFI_WAIT_TIMEOUT_MS` is set (see `lamellae::comm::PeerWatch`)
        let mut watch = crate::lamellae::comm::PeerWatch::new();
        let what = if dir == "tx" {
            "waiting for this PE's libfabric puts"
        } else {
            "waiting for this PE's libfabric gets"
        };
        let res = cntr_wait_loop(
            pending,
            &self.issue_gate,
            || self.read_cntr_locked(cntr),
            |check_err| self.try_progress_read_cntr(cntr, check_err),
            || watch.tick(what),
        );
        if let Err(failed) = res {
            panic!(
                "libfabric: {failed} {dir} operation(s) completed in error, so waiting for them would never end ({})",
                self.decode_cq_error()
            );
        }
    }

    // Fresh-read order matters here: read the completed count first and the issued count second.
    fn poll_wait_for_collectives(&self) -> Poll<()> {
        if let Some(_lock) = self.lock.try_lock() {
            self.progress();
        }
        let completed = self.coll_cnt_completed.load(Ordering::SeqCst);
        let issued = self.coll_cnt_issued.load(Ordering::SeqCst);
        if completed >= issued {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    /// Unlike RMA issue (Stage 3), the collective issue call itself MUST hold `self.lock`:
    /// collectives are implemented by the coll peer provider (libfabric 1.22 `prov/coll`),
    /// whose issue path (`coll_progress_work`) and progress path (`coll_ep_progress`, run
    /// inside `fi_cq_read`) both mutate the endpoint's `coll_ready_queue`/op work queues
    /// with no locking of their own, `FI_THREAD_SAFE` notwithstanding. Every `progress()`
    /// caller already holds `self.lock`, so holding it here serializes the two. Only the
    /// issue is locked; the completion wait below still uses `try_lock` progress. An
    /// `FI_EAGAIN` retry self-progresses under the same held lock.
    fn post_collective<F>(&self, blocking: bool, mut fun: F)
    where
        F: FnMut() -> isize,
    {
        self.post_collective_ctx(blocking, None, |_| fun())
    }

    /// [`Self::post_collective`], where `fun` posts with the context it is given. Without a ticket that is null, as
    /// `post_collective` has always posted. With one (C1), it is a [`TicketCtx`] for `ticket`, which `progress()`
    /// completes from this collective's own successful CQ entry (an error entry panics there instead), and still counts
    /// in `coll_cnt_completed` like every collective.
    fn post_collective_ctx<F>(&self, blocking: bool, ticket: Option<Arc<Ticket>>, mut fun: F)
    where
        F: FnMut(*mut std::ffi::c_void) -> isize,
    {
        // The context is created once: a post that returns FI_EAGAIN was not accepted, so the retry reuses it.
        let ctx = match ticket {
            Some(ticket) => TicketCtx::leak_coll(ticket),
            None => std::ptr::null_mut(),
        };
        // Non-blocking issues take it too (released right after issue) so no new
        // collective can slip in while a blocking waiter holds it; `issued == cnt` for the
        // whole wait, making `completed >= cnt` exact.
        let mut coll_guard = Some(self.coll_lock.lock());
        let cnt = self.coll_cnt_issued.fetch_add(1, Ordering::SeqCst) + 1;
        let mut watch = None; // T-10, see `post_retry_tick`
        loop {
            let ret = {
                let _lock = self.lock.lock();
                let ret = fab(|| fun(ctx));
                if ret == -(libfabric_sys::FI_EAGAIN as isize) {
                    self.progress();
                }
                ret
            };
            if ret >= 0 {
                break;
            } else if ret == -(libfabric_sys::FI_EAGAIN as isize) {
                // Outside `self.lock` (released above): the peer check progresses with `try_lock`. `coll_lock` is
                // still held, which the check does not take.
                post_retry_tick(
                    &mut watch,
                    "posting a libfabric collective (the provider keeps returning EAGAIN)",
                );
                std::thread::yield_now();
            } else {
                panic!("Error posting collective: {}", ret);
            }
        }
        if !blocking {
            coll_guard.take();
        }
        if blocking {
            let mut watch = None; // T-10
            loop {
                if self.coll_cnt_completed.load(Ordering::SeqCst) >= cnt {
                    break;
                }
                if let Some(_lock) = self.lock.try_lock() {
                    self.progress();
                }
                post_retry_tick(&mut watch, "waiting for a blocking libfabric collective");
                std::thread::yield_now();
            }
        }
    }

    /// Issue for FI_INJECT-class ops (`fi_inject_write`, `fi_inject_atomic`). No CQ entry
    /// is generated, but the bound write counter still increments: with a counter bound,
    /// rxm (libfabric 1.22 `rxm_ep_inject_write`/`rxm_ep_rma_inject_common`) always takes
    /// the emulated-inject path (tx buf + `fi_writemsg(FI_COMPLETION)`) and bumps CNTR_WR in
    /// `rxm_finish_rma`; inject atomics bump it on the atomic response. So these are counted
    /// in `put_cnt` like any other write, which is what lets `wait_all`/`thread_wait` cover
    /// them (previously uncounted, so a waiter could return with these still in flight).
    ///
    /// Counting discipline for `put_cnt`/`get_cnt` (all post_* paths): reserve the count
    /// *before* issuing, never resync it from the hardware counter. Every op bumping a
    /// counter is counted, so `cntr <= cnt` always holds and `cntr >= cnt` means every op
    /// issued so far has completed. The old post-issue `fetch_add` + `fetch_max(cntr)`
    /// resync could strand waiters: an op completing before its own `fetch_add` lets another
    /// thread's `fetch_max` lift `cnt` to the counter, and the late `fetch_add` then pushes
    /// `cnt` one past anything the counter will ever reach.
    ///
    /// With `blocking` the call returns only once the target has applied the op (the put counter reached this
    /// op), exactly like [`Self::post_put`]: a blocking write or atomic that returned earlier would let later
    /// operations by this PE, and by same-node peers that update the word directly with CPU atomics, be
    /// overwritten when the target finally applies the late op.
    fn post_put_inject<F>(&self, blocking: bool, mut fun: F)
    where
        F: FnMut() -> isize,
    {
        self.issue_gate.pass(self); // T-23 (c)
        self.put_cnt.fetch_add(1, Ordering::SeqCst);
        let mut watch = None; // T-10, see `post_retry_tick`
        loop {
            let ret = fab(&mut fun);
            if ret == 0 {
                break;
            } else if ret == -(libfabric_sys::FI_EAGAIN as isize) {
                if let Some(_lock) = self.lock.try_lock() {
                    self.progress();
                }
                post_retry_tick(&mut watch, POST_RETRY_WHAT);
                std::thread::yield_now();
            } else {
                panic!("Error posting put: {}", ret);
            }
        }
        if blocking {
            // same wait as `post_put`: through wait_for_cntr, never a raw counter read
            self.wait_for_cntr(&self.put_cnt, self.put_cntr, "tx");
        }
    }

    /// See [`Self::post_collective`] for the Stage 3 lock/progress rationale.
    fn post_put<F>(&self, blocking: bool, mut fun: F) -> u64
    where
        F: FnMut() -> isize,
    {
        self.issue_gate.pass(self); // T-23 (c)
        // Reserve before issue -- see `post_put_inject` for the counting discipline.
        let cnt = self.put_cnt.fetch_add(1, Ordering::SeqCst) + 1;
        let mut watch = None; // T-10, see `post_retry_tick`
        loop {
            let ret = fab(&mut fun);
            if ret == 0 {
                break;
            } else if ret == -(libfabric_sys::FI_EAGAIN as isize) {
                if let Some(_lock) = self.lock.try_lock() {
                    self.progress();
                }
                post_retry_tick(&mut watch, POST_RETRY_WHAT);
                std::thread::yield_now();
            } else {
                panic!("Error posting put: {}", ret);
            }
        }
        if blocking {
            // Must go through wait_for_cntr, never a raw cntr read/wait: cntr access
            // drives coll progress and needs `self.lock` (see try_progress_read_cntr).
            self.wait_for_cntr(&self.put_cnt, self.put_cntr, "tx");
        }
        cnt
    }

    /// See [`Self::post_collective`] for the Stage 3 lock/progress rationale.
    fn post_get<F>(&self, blocking: bool, mut fun: F) -> u64
    where
        F: FnMut() -> isize,
    {
        self.issue_gate.pass(self); // T-23 (c)
        // Reserve before issue -- see `post_put_inject` for the counting discipline.
        let new_cnt = self.get_cnt.fetch_add(1, Ordering::SeqCst) + 1;
        let mut watch = None; // T-10, see `post_retry_tick`
        loop {
            let ret = fab(&mut fun);
            if ret >= 0 {
                break;
            } else if ret == -(libfabric_sys::FI_EAGAIN as isize) {
                if let Some(_lock) = self.lock.try_lock() {
                    self.progress();
                }
                post_retry_tick(&mut watch, POST_RETRY_WHAT);
                std::thread::yield_now();
            } else {
                panic!("Error posting get: {}", ret);
            }
        }
        trace!(target: "libfabric-sys", "done posting get {}", new_cnt);

        if blocking {
            // See post_put's comment above: must go through wait_for_cntr.
            self.wait_for_cntr(&self.get_cnt, self.get_cntr, "rx");
        }
        new_cnt
    }

    /// Issue path for ticket-based ops (msg-variant RMA/atomic calls with `FI_COMPLETION` set).
    /// The op's own completion is tracked via the `Ticket` leaked into its context and
    /// reclaimed by `progress()`. The hardware cntr still increments for these ops (the cntr
    /// bind is per-EP-per-capability, not call-variant), so they are also counted in the
    /// matching software count -- `pending` is `put_cnt` for writes/non-fetching atomics
    /// (CNTR_WR) and `get_cnt` for reads/fetch/compare atomics (CNTR_RD) -- which keeps
    /// `wait_all`/`poll_wait_for_*_cntr` exact and lets them cover ticketed ops too. See
    /// `post_put_inject` for the counting discipline.
    /// See [`Self::post_collective`] for the Stage 3 lock/progress rationale.
    fn post_ticketed<F>(&self, pending: &AtomicU64, mut fun: F)
    where
        F: FnMut() -> isize,
    {
        self.issue_gate.pass(self); // T-23 (c)
        pending.fetch_add(1, Ordering::SeqCst);
        let mut watch = None; // T-10, see `post_retry_tick`
        loop {
            let ret = fab(&mut fun);
            if ret >= 0 {
                return;
            } else if ret == -(libfabric_sys::FI_EAGAIN as isize) {
                if let Some(_lock) = self.lock.try_lock() {
                    self.progress();
                }
                post_retry_tick(&mut watch, POST_RETRY_WHAT);
                std::thread::yield_now();
            } else {
                panic!("Error posting ticketed op: {}", ret);
            }
        }
    }
}

/// LF-GET-SMALL1 round 2: a registration made for one operation ([`OptOfi::op_mr`]), closed on drop. Must be dropped
/// only once the operation using `desc` has completed, or leaked with `mem::forget` when it may still be in flight.
pub(crate) struct OpMr {
    mr: *mut libfabric_sys::fid_mr,
    pub(crate) desc: *mut std::ffi::c_void,
}

// SAFETY: the MR handle is only closed (once, in `drop`, through `fab`), and `desc` is only passed to libfabric.
unsafe impl Send for OpMr {}

impl Drop for OpMr {
    fn drop(&mut self) {
        // SAFETY: `mr` is the live registration made in `op_mr`, not closed before this drop.
        let fid = unsafe { &raw mut (*self.mr).fid };
        // SAFETY: `fid` is that registration's fid; it is closed only here.
        unsafe { close_fid("memory region", fid) };
    }
}

/// LF-GET-SMALL1 round 2: `LAMELLAR_LF_OPREG_MIN` (see [`OptOfi::op_mr`]). Read once per process.
fn opreg_min() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("LAMELLAR_LF_OPREG_MIN")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1 << 20)
    })
}

/// Memory owned by the program (e.g. its `.data`/`.bss`) that we only register with the fabric;
/// it is never allocated or freed here. The allocation ref counts live in this struct instead of
/// past the end of the range (which is where `Mmap`/`Shmem` allocations keep them).
pub(crate) struct ExternalMem {
    ptr: usize,
    len: usize,
    ref_cnts: [AtomicUsize; 2], // [fabric, runtime]
}

#[derive(Clone)]
pub(crate) enum LibfabricMem {
    Mmap(Arc<memmap2::MmapMut>),
    #[cfg(feature = "enable-on-node-shmem")]
    Shmem(Arc<ShmemSegment>),
    External(Arc<ExternalMem>),
}

impl LibfabricMem {
    /// Address of the allocation ref count: `idx` 0 is the fabric count, 1 the runtime count.
    /// Owned memory keeps them `offset` bytes into the allocation; external memory keeps them
    /// beside it so nothing is written outside the registered range.
    fn ref_cnt_ptr(&self, offset: usize, idx: usize) -> *const AtomicUsize {
        match self {
            LibfabricMem::External(ext) => &raw const ext.ref_cnts[idx],
            _ => unsafe { self.as_ptr().add(offset) as *const AtomicUsize },
        }
    }

    fn as_ptr(&self) -> *mut u8 {
        match self {
            LibfabricMem::External(ext) => ext.ptr as *mut u8,
            LibfabricMem::Mmap(mem) => mem.as_ptr().cast_mut(),
            #[cfg(feature = "enable-on-node-shmem")]
            LibfabricMem::Shmem(segment) => segment.base_ptr(),
        }
    }

    fn len(&self) -> usize {
        match self {
            LibfabricMem::External(ext) => ext.len,
            LibfabricMem::Mmap(mem) => mem.len(),
            #[cfg(feature = "enable-on-node-shmem")]
            LibfabricMem::Shmem(segment) => segment.len(),
        }
    }

    #[expect(dead_code)]
    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.as_ptr(), self.len()) }
    }
}

use crate::lamellae::comm::staging_rt::{RtStaging, RtStagingPool};
use std::sync::OnceLock;

/// A registered scratch buffer of some bytes for one RDMA operation; the block returns to the staging pool when this is
/// dropped (see `comm::staging_rt`).
pub(crate) type Staging = RtStaging<LibfabricAlloc>;

/// See `OptOfi::staging_parked`.
struct ParkedStaging {
    staging: Staging,
    copy_out: Option<Box<dyn FnOnce(&Staging) + Send>>,
}

/// The libfabric provider family the backend asked `fi_getinfo` for, which only picks the hints (see `OptOfi::new`).
/// What the backend does with the selected provider is decided from its fi_info at run time, never from the family
/// name, so a provider that reports the same modes behaves the same:
/// - `mr_mode & FI_MR_ENDPOINT`: every memory region is bound to the endpoint and enabled after registration
///   (`bind_and_enable_mr_if_required`; CXI needs it, verbs does not).
/// - `mr_mode & (FI_MR_VIRT_ADDR | FI_MR_BASIC)`: RMA and atomics name the remote virtual address (verbs); without it
///   they name the byte offset into the remote memory region (CXI; `RemoteMemAddressInfo::rma_base`).
/// - `caps & FI_COLLECTIVE`: the libfabric collectives (multicast groups, `fi_allgather` memory-region exchange, native
///   barrier and collectives) are used; without it the PMI exchange, the RMA barrier and the put/get collectives are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ProviderFamily {
    Verbs,
    /// HPE Slingshot (`cxi`). UNTESTED on CXI hardware; collaborators to validate.
    Cxi,
}

impl ProviderFamily {
    /// `Cxi` when the requested provider list names `cxi`, otherwise `Verbs` (the backend's only family before).
    fn requested(provider: Option<&str>) -> Self {
        if provider.is_some_and(|p| p.split(';').any(|n| n.trim().eq_ignore_ascii_case("cxi"))) {
            ProviderFamily::Cxi
        } else {
            ProviderFamily::Verbs
        }
    }

    /// The provider name `fi_getinfo` entries are matched against.
    fn name(self) -> &'static str {
        match self {
            ProviderFamily::Verbs => "verbs",
            ProviderFamily::Cxi => "cxi",
        }
    }
}

pub(crate) struct OptOfi {
    pub(crate) num_pes: usize,
    pub(crate) my_pe: usize,
    #[cfg(feature = "enable-on-node-shmem")]
    same_node_pes: Vec<bool>,
    #[cfg(feature = "enable-on-node-shmem")]
    disable_on_node_shmem: bool,
    #[cfg(feature = "enable-on-node-shmem")]
    job_id: usize,
    domain: *mut libfabric_sys::fid_domain,
    #[allow(dead_code)] // WIP: held for ownership/lifetime, not yet read
    fabric: *mut libfabric_sys::fid_fabric,
    _my_pmi: Arc<dyn Pmi>,
    alloc_manager: Arc<AllocInfoManager>,
    comm_group: CommGroup,
    /// Runtime (rt_alloc) sub-allocation pool, shared by any `LibfabricAlloc`
    /// reachable via its `ofi: Arc<OptOfi>` field. Lives here (rather than on
    /// LibfabricComm) so that `LibfabricAlloc`/`OneSidedLibfabricAlloc` --
    /// which have no other path back to LibfabricComm -- can still reach an
    /// already-registered scratch pool (e.g. from inside `get_buffer`).
    ///
    /// NOTE: each `LibfabricAlloc` stored here holds its own `Arc<OptOfi>`
    /// clone pointing back at this very `OptOfi`, i.e. this field creates a
    /// genuine Arc reference cycle (mirrors the existing `alloc_manager` cycle
    /// broken via `clear_allocs()`). It MUST be `.clear()`-ed during teardown
    /// (see `Drop for LibfabricComm`) or `OptOfi` would never be freed.
    pub(crate) runtime_allocs: RwLock<Vec<(LibfabricAlloc, BTreeAlloc)>>,
    /// Whether the provider supports `FI_ALLGATHER` (probed once at startup via
    /// `fi_query_collective`). When true, `exchange_mr_info` uses the OFI collective
    /// path (`collective_exchange_mr_info`); otherwise it falls back to PMI
    /// (`manual_exchange_mr_info`). Mirrors `libfabric_basic_lamellae::Ofi::mr_exchange_via_collective`.
    mr_exchange_via_collective: bool,
    /// Multicast groups used by `collective_exchange_mr_info` and by every allocation's
    /// `mcast_group`, one per distinct PE set, joined on first use and reused after. Must be cached: the
    /// coll provider (libfabric 1.22 `prov/coll`) hands out group ids from a fixed 256-entry
    /// per-endpoint mask on `fi_join_collective` and never returns them on `fi_close`, so a
    /// join per allocation exhausts the id space after ~254 allocations (later joins then all get
    /// id 256, and marking it writes one byte past the 32-byte mask). Cleared in
    /// `clear_barrier` (before the endpoint is closed).
    mr_exchange_groups: Mutex<HashMap<Vec<usize>, Arc<RawMcGroup>>>,
    /// Registered scratch memory for RDMA ops whose local buffer is plain heap/stack memory, so rxm never registers
    /// such a buffer on the fly (see `comm::staging_rt`). Created on first use; released in `staging_teardown`.
    staging: OnceLock<RtStagingPool<LibfabricAlloc>>,
    /// Staging blocks of unmanaged operations whose transfer may still be in flight, with the copy-out of an
    /// unmanaged get. Released (and the copy-outs run) by `wait_all` once every issued operation has completed.
    staging_parked: Mutex<Vec<ParkedStaging>>,
    /// Guards `final_teardown` so it runs exactly once no matter who calls it:
    /// LibfabricComm::drop calls it explicitly (on a known-good thread),
    /// and Drop::drop below calls it too as a fallback for any other path that
    /// drops the last Arc<OptOfi> without going through comm.rs first.
    teardown_done: AtomicBool,
    /// LF-TEARDOWN1: set once the world teardown has started (`LibfabricComm::drop`). From then on an allocation whose
    /// last handle drops closes its MR as before but parks its backing memory in `teardown_mem` instead of unmapping
    /// it; `final_teardown` releases it after the domain is closed. The verbs provider's MR cache keeps a closed MR
    /// registered until the domain closes, so unmapping first leaves the pages pinned by the registration alone, and
    /// the domain close then frees them one page at a time (measured: about 5.6 s per PE at 16 PEs on a node with a
    /// 4 GiB heap, against 0.16 s at 1 PE). Kept mapped, the domain close only unpins them, and the unmap that follows
    /// frees them in batches.
    keep_mem_for_teardown: AtomicBool,
    teardown_mem: Mutex<Vec<LibfabricMem>>,
    /// C4: answers of the provider capability queries (`atomic_avail`, `atomic_op_avail`, `collective_avail`) by element
    /// type and query. They depend only on the domain and endpoint opened at start-up, so each is asked of the provider
    /// once instead of before every atomic or collective (rofi_c caches its answers the same way).
    /// One byte per (element type, query), `CAP_TYPES * CAP_QUERIES` of them: 0 = not asked yet, 1 = no, 2 = yes. Read
    /// lock-free: `UnsafeArray` asks a dozen of these each time an array handle is rebuilt from its byte form, which
    /// happens for every array active message, so a lookup must cost no more than the provider call it replaces.
    cap_cache: Box<[AtomicU8]>,
    /// The selected provider's `mr_mode` has FI_MR_VIRT_ADDR (or FI_MR_BASIC): RMA and atomics name the remote virtual
    /// address (verbs). Otherwise they name the offset into the remote region (CXI). See `ProviderFamily`.
    virt_addr: bool,
    /// The selected provider has FI_COLLECTIVE: multicast groups, the `fi_allgather` memory-region exchange and the
    /// native barrier and collectives are used. Otherwise none of them is (CXI). See `ProviderFamily`.
    collectives: bool,
    /// Vestigial: was a contention signal for an earlier `Ticket::block()` design (now
    /// self-driven unconditionally, see `wait_tickets`). Declared/initialized but no
    /// longer read anywhere.
    #[expect(dead_code)]
    blocked_count: AtomicUsize,
}

unsafe impl Send for OptOfi {}
unsafe impl Sync for OptOfi {}

impl std::fmt::Debug for OptOfi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OptOfi")
            .field("num_pes", &self.num_pes)
            .field("my_pe", &self.my_pe)
            .finish()
    }
}

impl OptOfi {
    pub(crate) fn new(provider: Option<&str>, domain: Option<&str>) -> FabricResult<Arc<Self>> {
        let my_pmi = crate::pmi_session::get().map_err(|e| {
            eprintln!("Error initializing PMI: {:?}", e);
            FabricError::InitError(1)
        })?;

        let num_pes = my_pmi.ranks().len();
        // PMI (and the caller) may already have started threads. Environment defaults belong to the launcher,
        // before child exec; fabric initialization only validates the cache configuration (see comm::ofi_mr_cache).
        crate::lamellae::comm::ofi_mr_cache::configure_mr_cache_monitor(my_pmi.rank());

        #[cfg(feature = "enable-on-node-shmem")]
        let disable_on_node_shmem = crate::env_var::on_node_shmem_disabled();
        #[cfg(feature = "enable-on-node-shmem")]
        let mut same_node_pes = vec![false; num_pes];
        #[cfg(feature = "enable-on-node-shmem")]
        if !disable_on_node_shmem {
            for pe in my_pmi.ranks_on_node(my_pmi.node()) {
                if pe < same_node_pes.len() {
                    same_node_pes[pe] = true;
                }
            }
        }
        #[cfg(feature = "enable-on-node-shmem")]
        crate::lamellae::shmem_utils::set_pes_on_node(same_node_pes.iter().filter(|b| **b).count());
        #[cfg(feature = "enable-on-node-shmem")]
        let job_id = crate::lamellae::shm_job_token::shm_job_token_pmi(&*my_pmi); // T-22

        // The provider family is chosen at run time (C ROFI compiles it in with `__OFI_PROV_CXI__`): a requested
        // provider (`LAMELLAR_ROFI_PROVIDER`) naming `cxi` gets the CXI hints, anything else the verbs hints, unchanged.
        // Everything the backend does differently afterwards (endpoint-bound MRs, offset or virtual-address RMA targets,
        // whether the libfabric collectives are used) is decided from the selected fi_info, see `ProviderFamily`.
        let family = ProviderFamily::requested(provider);
        let info = unsafe {
            let hints = libfabric_sys::inlined_fi_allocinfo();
            match family {
                ProviderFamily::Verbs => {
                    (*hints).caps = (libfabric_sys::FI_RMA
                        | libfabric_sys::FI_ATOMIC
                        | libfabric_sys::FI_COLLECTIVE) as u64;
                    (*hints).mode = libfabric_sys::FI_CONTEXT;
                    (*(*hints).ep_attr).type_ = libfabric_sys::fi_ep_type_FI_EP_RDM;
                    // LF-GET-SMALL1 round 2: FI_THREAD_DOMAIN unless LAMELLAR_LF_THREADING=safe; the backend then
                    // serialises its own libfabric calls (see `FabLock`).
                    (*(*hints).domain_attr).threading = if fab_thread_domain() {
                        libfabric_sys::fi_threading_FI_THREAD_DOMAIN
                    } else {
                        libfabric_sys::fi_threading_FI_THREAD_SAFE
                    };
                    // (*(*hints).domain_attr).control_progress = libfabric_sys::fi_progress_FI_PROGRESS_AUTO as u8;
                    libfabric_sys::compat::set_domain_data_progress(
                        (*hints).domain_attr,
                        libfabric_sys::fi_progress_FI_PROGRESS_MANUAL,
                    );
                    // verbs doesn't need FI_MR_ENDPOINT (CXI does, see below);
                    // bind_and_enable_mr_if_required() stays a no-op guard for verbs.
                    (*(*hints).domain_attr).mr_mode = (libfabric_sys::FI_MR_PROV_KEY
                        | libfabric_sys::FI_MR_VIRT_ADDR
                        | libfabric_sys::FI_MR_ALLOCATED)
                        as i32;
                    (*(*hints).domain_attr).resource_mgmt =
                        libfabric_sys::fi_resource_mgmt_FI_RM_ENABLED;
                    (*(*hints).tx_attr).tclass = libfabric_sys::FI_TC_LOW_LATENCY;
                    (*(*hints).tx_attr).op_flags = (libfabric_sys::FI_DELIVERY_COMPLETE) as u64;
                    (*hints).addr_format = libfabric_sys::FI_FORMAT_UNSPEC;
                }
                ProviderFamily::Cxi => {
                    // UNTESTED on CXI hardware. The hints of C ROFI's `__OFI_PROV_CXI__` build (core.c), except:
                    // - caps: RMA and atomics, which is all this backend needs (C ROFI leaves caps unset and gets every
                    //   capability). FI_COLLECTIVE is not requested: CXI's hardware collectives need fabric-manager
                    //   set-up, and without it the backend runs the put/get collectives, the PMI memory-region
                    //   exchange and the RMA barrier (it checks `caps & FI_COLLECTIVE` of the selected info).
                    // - FI_THREAD_SAFE and an RDM endpoint, as for verbs: the backend issues from many threads without
                    //   a global lock (C ROFI keeps the provider default, FI_THREAD_DOMAIN behind its own lock).
                    // - op_flags FI_DELIVERY_COMPLETE, as for verbs. C ROFI keeps CXI's default (FI_TRANSMIT_COMPLETE,
                    //   lower latency; its notes ask whether that breaks Lamellar). This backend's blocking puts and
                    //   atomics promise that the target has applied the operation when they return (see
                    //   `post_put_inject`), which is delivery completion.
                    // The rest as C ROFI: prov_name "cxi" (freed by fi_freeinfo, so malloc'd), endpoint-bound,
                    // provider-keyed, allocated MRs with no FI_MR_VIRT_ADDR (so RMA targets are offsets into the
                    // remote region, see `RemoteMemAddressInfo::rma_base`), manual data and control progress, and a
                    // 4096-entry transmit queue (a hard cap on CXI). Mode 0, as C ROFI's CXI hints (no FI_CONTEXT).
                    (*(*hints).fabric_attr).prov_name = libc::strdup(c"cxi".as_ptr());
                    (*hints).caps = (libfabric_sys::FI_RMA | libfabric_sys::FI_ATOMIC) as u64;
                    (*hints).mode = 0;
                    (*(*hints).ep_attr).type_ = libfabric_sys::fi_ep_type_FI_EP_RDM;
                    (*(*hints).domain_attr).threading = libfabric_sys::fi_threading_FI_THREAD_SAFE;
                    (*(*hints).domain_attr).control_progress =
                        libfabric_sys::fi_progress_FI_PROGRESS_MANUAL;
                    libfabric_sys::compat::set_domain_data_progress(
                        (*hints).domain_attr,
                        libfabric_sys::fi_progress_FI_PROGRESS_MANUAL,
                    );
                    (*(*hints).domain_attr).mr_mode = (libfabric_sys::FI_MR_ENDPOINT
                        | libfabric_sys::FI_MR_ALLOCATED
                        | libfabric_sys::FI_MR_PROV_KEY)
                        .cast_signed();
                    (*(*hints).tx_attr).size = 4096;
                    (*(*hints).tx_attr).op_flags = (libfabric_sys::FI_DELIVERY_COMPLETE) as u64;
                    (*hints).addr_format = libfabric_sys::FI_FORMAT_UNSPEC;
                }
            }
            let version = (2 << 16) | 7; // FI_VERSION(2, 7): the API validated with; libfabric-src vendors 2.8.0 (see info.rs)
            let mut c_info = MaybeUninit::<*mut libfabric_sys::fi_info>::uninit();
            let ret = libfabric_sys::fi_getinfo(
                version,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                hints,
                c_info.as_mut_ptr(),
            );
            if ret != 0 {
                libfabric_sys::fi_freeinfo(hints);
                eprintln!("Error querying libfabric providers: {ret}");
                Err(FabricError::InitError(-ret as u32))?;
            }
            let info = c_info.assume_init();
            // No provider-fallback ceremony: the first entry of the requested family ("verbs" unless `cxi` was asked
            // for), in the requested domain if one was given.
            let mut curr_info = info;
            while !curr_info.is_null() {
                if !std::ffi::CStr::from_ptr(
                    (*curr_info)
                        .fabric_attr
                        .as_ref()
                        .expect("fi_getinfo entry without fabric attributes")
                        .prov_name,
                )
                .to_str()
                .expect("libfabric provider name is not UTF-8")
                .split(';')
                .any(|p| p == family.name())
                {
                    curr_info = (*curr_info).next;
                    continue;
                }
                if !domain.is_none()
                    && !std::ffi::CStr::from_ptr(
                        (*curr_info)
                            .domain_attr
                            .as_ref()
                            .expect("fi_getinfo entry without domain attributes")
                            .name,
                    )
                    .to_str()
                    .expect("libfabric domain name is not UTF-8")
                    .split(';')
                    .any(|d| Some(d) == domain)
                {
                    curr_info = (*curr_info).next;
                    continue;
                }
                break;
            }
            if curr_info.is_null() {
                libfabric_sys::fi_freeinfo(hints);
                libfabric_sys::fi_freeinfo(info);
                eprintln!(
                    "No libfabric \"{}\" provider available (domain={domain:?})",
                    family.name()
                );
                Err(FabricError::InitError(libfabric_sys::FI_ENODATA))?;
            }
            // `curr_info` is a non-null entry of the list returned by `fi_getinfo`, whose provider name is a valid C string.
            crate::lamellae::record_libfabric_provider(
                &std::ffi::CStr::from_ptr(
                    (*curr_info)
                        .fabric_attr
                        .as_ref()
                        .expect("fi_getinfo entry without fabric attributes")
                        .prov_name,
                )
                .to_string_lossy(),
            );
            let ret: *mut libfabric_sys::fi_info = libfabric_sys::fi_dupinfo(curr_info);
            libfabric_sys::fi_freeinfo(hints);
            libfabric_sys::fi_freeinfo(info);
            if ret.is_null() {
                eprintln!("Error duplicating selected libfabric provider info");
                Err(FabricError::InitError(libfabric_sys::FI_ENOMEM))?;
            }

            match family {
                ProviderFamily::Verbs => {
                    let base_caps = (libfabric_sys::FI_RMA
                        | libfabric_sys::FI_WRITE
                        | libfabric_sys::FI_READ
                        | libfabric_sys::FI_REMOTE_WRITE
                        | libfabric_sys::FI_REMOTE_READ
                        | libfabric_sys::FI_ATOMIC
                        | libfabric_sys::FI_COLLECTIVE) as u64;
                    (*ret).caps = base_caps;
                    (*ret).mode = 0;
                    (*(*ret).tx_attr).mode = 0;
                    (*(*ret).tx_attr).size = 1024;
                    (*(*ret).tx_attr).caps = base_caps;
                    (*(*ret).rx_attr).mode = 0;
                    (*(*ret).rx_attr).size = 1024;
                    (*(*ret).rx_attr).caps =
                        (libfabric_sys::FI_RECV | libfabric_sys::FI_COLLECTIVE) as u64;
                }
                ProviderFamily::Cxi => {
                    // UNTESTED on CXI hardware. C ROFI uses the CXI entry as returned, with only the endpoint's
                    // context counts taken from the domain (transport.c, as libfabric's own CXI tests do); so here.
                    (*(*ret).ep_attr).tx_ctx_cnt = (*(*ret).domain_attr).tx_ctx_cnt;
                    (*(*ret).ep_attr).rx_ctx_cnt = (*(*ret).domain_attr).rx_ctx_cnt;
                    // Not requested (see the hints); dropped too if the provider adds it, so the endpoint is never
                    // opened for hardware collectives that the job did not set up.
                    let coll = libfabric_sys::FI_COLLECTIVE as u64;
                    (*ret).caps &= !coll;
                    (*(*ret).tx_attr).caps &= !coll;
                    (*(*ret).rx_attr).caps &= !coll;
                }
            }

            ret
        };

        let fabric = unsafe {
            let mut fabric = MaybeUninit::<*mut libfabric_sys::fid_fabric>::uninit();
            let ret = libfabric_sys::fi_fabric(
                (*info).fabric_attr,
                fabric.as_mut_ptr(),
                std::ptr::null_mut(),
            );
            if ret != 0 {
                eprintln!("Error creating fabric: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            fabric.assume_init()
        };

        if std::env::var_os("LAMELLAR_LF_DIAG").is_some() {
            // SAFETY: `info` is the fi_info selected above.
            let attr = unsafe { (*info).domain_attr };
            // SAFETY: its domain_attr is non-null (the provider fills it in).
            let threading = unsafe { (*attr).threading };
            eprintln!(
                "LF_DIAG threading={threading} (domain={}, safe={}) fab_thread_domain={} fablock={:?}",
                libfabric_sys::fi_threading_FI_THREAD_DOMAIN,
                libfabric_sys::fi_threading_FI_THREAD_SAFE,
                fab_thread_domain(),
                std::env::var("LAMELLAR_LF_FABLOCK").unwrap_or_else(|_| "spin".into())
            );
        }
        let domain = unsafe {
            let mut domain = MaybeUninit::<*mut libfabric_sys::fid_domain>::uninit();
            let ret = libfabric_sys::inlined_fi_domain(
                fabric,
                info,
                domain.as_mut_ptr(),
                std::ptr::null_mut(),
            );
            if ret != 0 {
                eprintln!("Error creating domain: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            domain.assume_init()
        };

        let eq = unsafe {
            let mut eq = MaybeUninit::<*mut libfabric_sys::fid_eq>::uninit();
            let mut eq_attr = libfabric_sys::fi_eq_attr {
                size: 0,
                flags: 0,
                wait_obj: libfabric_sys::fi_wait_obj_FI_WAIT_UNSPEC,
                signaling_vector: 0,
                wait_set: std::ptr::null_mut(),
            };

            let ret = libfabric_sys::inlined_fi_eq_open(
                fabric,
                &raw mut eq_attr,
                eq.as_mut_ptr(),
                std::ptr::null_mut(),
            );
            if ret != 0 {
                eprintln!("Error creating EQ: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            eq.assume_init()
        };

        let cq = unsafe {
            let mut cq = MaybeUninit::<*mut libfabric_sys::fid_cq>::uninit();
            let mut cq_attr = libfabric_sys::fi_cq_attr {
                size: (*(*info).rx_attr).size,
                flags: 0,
                format: libfabric_sys::fi_cq_format_FI_CQ_FORMAT_CONTEXT,
                wait_obj: libfabric_sys::fi_wait_obj_FI_WAIT_UNSPEC,
                signaling_vector: 0,
                wait_cond: libfabric_sys::fi_cq_wait_cond_FI_CQ_COND_NONE,
                wait_set: std::ptr::null_mut(),
                // fields added by newer libfabric (xpu_ctx, ...) stay null
                ..std::mem::zeroed()
            };
            let ret = libfabric_sys::inlined_fi_cq_open(
                domain,
                &raw mut cq_attr,
                cq.as_mut_ptr(),
                std::ptr::null_mut(),
            );
            if ret != 0 {
                eprintln!("Error creating CQ: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            cq.assume_init()
        };

        let av = unsafe {
            let mut av = MaybeUninit::<*mut libfabric_sys::fid_av>::uninit();
            let mut av_attr = libfabric_sys::fi_av_attr {
                type_: libfabric_sys::fi_av_type_FI_AV_UNSPEC,
                rx_ctx_bits: 0,
                count: 0,
                ep_per_node: 0,
                name: std::ptr::null(),
                map_addr: std::ptr::null_mut(),
                flags: 0,
            };
            let ret = libfabric_sys::inlined_fi_av_open(
                domain,
                &raw mut av_attr,
                av.as_mut_ptr(),
                std::ptr::null_mut(),
            );
            if ret != 0 {
                eprintln!("Error creating AV: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            av.assume_init()
        };

        let put_cntr = unsafe {
            let mut cntr = MaybeUninit::<*mut libfabric_sys::fid_cntr>::uninit();
            let mut cntr_attr = libfabric_sys::fi_cntr_attr {
                events: libfabric_sys::fi_cntr_events_FI_CNTR_EVENTS_COMP,
                wait_obj: libfabric_sys::fi_wait_obj_FI_WAIT_UNSPEC,
                wait_set: std::ptr::null_mut(),
                flags: 0,
                // fields added by newer libfabric (xpu_ctx, ...) stay null
                ..std::mem::zeroed()
            };
            let ret = libfabric_sys::inlined_fi_cntr_open(
                domain,
                &raw mut cntr_attr,
                cntr.as_mut_ptr(),
                std::ptr::null_mut(),
            );
            if ret != 0 {
                eprintln!("Error creating put counter: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            cntr.assume_init()
        };

        let get_cntr = unsafe {
            let mut cntr = MaybeUninit::<*mut libfabric_sys::fid_cntr>::uninit();
            let mut cntr_attr = libfabric_sys::fi_cntr_attr {
                events: libfabric_sys::fi_cntr_events_FI_CNTR_EVENTS_COMP,
                wait_obj: libfabric_sys::fi_wait_obj_FI_WAIT_UNSPEC,
                wait_set: std::ptr::null_mut(),
                flags: 0,
                // fields added by newer libfabric (xpu_ctx, ...) stay null
                ..std::mem::zeroed()
            };
            let ret = libfabric_sys::inlined_fi_cntr_open(
                domain,
                &raw mut cntr_attr,
                cntr.as_mut_ptr(),
                std::ptr::null_mut(),
            );
            if ret != 0 {
                eprintln!("Error creating put counter: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            cntr.assume_init()
        };

        let ep = unsafe {
            let mut ep = MaybeUninit::<*mut libfabric_sys::fid_ep>::uninit();
            let ret = libfabric_sys::inlined_fi_endpoint(
                domain,
                info,
                ep.as_mut_ptr(),
                std::ptr::null_mut(),
            );
            if ret != 0 {
                eprintln!("Error creating endpoint: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            ep.assume_init()
        };

        unsafe {
            let ret = libfabric_sys::inlined_fi_ep_bind(ep, &raw mut (*eq).fid, 0);
            if ret != 0 {
                eprintln!("Error binding EQ: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            let flags = (libfabric_sys::FI_TRANSMIT | libfabric_sys::FI_RECV) as u64
                | libfabric_sys::FI_SELECTIVE_COMPLETION;
            let ret = libfabric_sys::inlined_fi_ep_bind(ep, &raw mut (*cq).fid, flags);
            if ret != 0 {
                eprintln!("Error binding CQ: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            let ret = libfabric_sys::inlined_fi_ep_bind(ep, &raw mut (*av).fid, 0);
            if ret != 0 {
                eprintln!("Error binding AV: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            let ret = libfabric_sys::inlined_fi_ep_bind(
                ep,
                &raw mut (*put_cntr).fid,
                libfabric_sys::FI_WRITE as u64,
            );
            if ret != 0 {
                eprintln!("Error binding put counter: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            let ret = libfabric_sys::inlined_fi_ep_bind(
                ep,
                &raw mut (*get_cntr).fid,
                libfabric_sys::FI_READ as u64,
            );
            if ret != 0 {
                eprintln!("Error binding get counter: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
        }

        unsafe {
            let ret = libfabric_sys::inlined_fi_enable(ep);
            if ret != 0 {
                eprintln!("Error enabling endpoint: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
        }
        let address_bytes = unsafe {
            let mut len = 0;
            let ret = libfabric_sys::inlined_fi_getname(
                &raw mut (*ep).fid,
                std::ptr::null_mut(),
                &raw mut len,
            );
            if ret != -(libfabric_sys::FI_ETOOSMALL as i32) {
                eprintln!("Error getting endpoint name: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            let mut addr = vec![0u8; len];
            let ret = libfabric_sys::inlined_fi_getname(
                &raw mut (*ep).fid,
                addr.as_mut_ptr().cast(),
                &raw mut len,
            );
            if ret != 0 {
                eprintln!("Error getting endpoint name: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            }
            addr
        };

        my_pmi
            .put("epname", &address_bytes)
            .expect("PMI put failed during epname exchange");
        my_pmi
            .exchange()
            .expect("PMI exchange failed during epname exchange");

        let unmapped_addresses: Vec<Vec<u8>> = my_pmi
            .ranks()
            .iter()
            .map(|r| {
                my_pmi
                    .get("epname", r)
                    .expect("PMI get failed during epname exchange")
            })
            .collect();

        let mapped_addresses = unsafe {
            let mut mapped_addresses = vec![0u64; unmapped_addresses.len()];
            let total_size = unmapped_addresses
                .iter()
                .fold(0, |acc, unmapped_addresses| acc + unmapped_addresses.len());
            let mut serialized: Vec<u8> = Vec::with_capacity(total_size);
            for a in unmapped_addresses {
                serialized.extend(a.iter())
            }
            let ret = libfabric_sys::inlined_fi_av_insert(
                av,
                serialized.as_mut_ptr().cast(),
                mapped_addresses.len(),
                mapped_addresses.as_mut_ptr(),
                0,
                std::ptr::null_mut(),
            );
            if ret < 0 {
                eprintln!("Error inserting addresses into AV: {}", ret);
                Err(FabricError::InitError(-ret as u32))?;
            } else if ret as usize != mapped_addresses.len() {
                eprintln!(
                    "Error inserting addresses into AV: number of addresses inserted = {}; number of addresses given = {}",
                    ret,
                    mapped_addresses.len()
                );
                Err(FabricError::InitError(ret as u32))?;
            }
            mapped_addresses
        };

        // See `ProviderFamily`: what the selected provider needs, read from its fi_info.
        // SAFETY: `info` is the fi_info selected above (non-null, with valid attr sub-structs), owned by the comm group.
        let (virt_addr, collectives) = unsafe {
            let mr_mode = (*(*info).domain_attr).mr_mode.cast_unsigned();
            (
                mr_mode & (libfabric_sys::FI_MR_VIRT_ADDR | libfabric_sys::compat::FI_MR_BASIC)
                    != 0,
                (*info).caps & libfabric_sys::FI_COLLECTIVE as u64 != 0,
            )
        };
        if family != ProviderFamily::Verbs && my_pmi.rank() == 0 {
            // printed once per job, for the testers of the CXI path (nothing changes or prints on verbs)
            eprintln!(
                "[LAMELLAR WARNING] libfabric backend on provider family {:?} (untested on this hardware): RMA targets \
                 are {}, libfabric collectives {}",
                family,
                if virt_addr {
                    "virtual addresses"
                } else {
                    "region offsets"
                },
                if collectives { "on" } else { "off" }
            );
        }

        let comm_group = CommGroup {
            mapped_addresses,
            ep,
            cq,
            put_cntr,
            get_cntr,
            coll_cnt_completed: AtomicU64::new(0),
            coll_cnt_issued: AtomicU64::new(0),
            av,
            eq,
            info_entry: info,
            put_cnt: AtomicU64::new(0),
            get_cnt: AtomicU64::new(0),
            lock: Mutex::new(()),
            coll_lock: Mutex::new(()),
            join_lock: Mutex::new(()),
            pending_join_events: Mutex::new(Vec::new()),
            deferred: Mutex::new(Vec::new()),
            deferred_len: AtomicUsize::new(0),
            issue_gate: IssueGate::new(),
            bg_seen_issued: AtomicU64::new(0),
            bg_quiet: AtomicU32::new(0),
            bg_skips: AtomicU32::new(0),
            barrier_impl: RwLock::new(BarrierImpl::Pmi(my_pmi.clone())),
        };

        // Probed like `libfabric_basic_lamellae`. The PMI fallback is expensive here: every
        // `PMIx_Commit` re-sends every `mr_info_{N}` key this process ever put, so per-alloc
        // cost grows with the number of allocations made so far. Verbs (via the coll peer
        // provider) does support FI_ALLGATHER; earlier hangs on this path came from issuing
        // join/allgather without `comm_group.lock` (the coll provider's work queues are
        // unlocked, see `post_collective`) and from joining a new group per allocation (see
        // `mr_exchange_groups`), both fixed.
        let mr_exchange_via_collective = collectives && {
            let data_type = rust_type_to_fi_type::<u64>().expect("u64 must map to an fi_datatype");
            let mut attr = libfabric_sys::fi_collective_attr {
                op: 0,
                datatype: data_type,
                datatype_attr: libfabric_sys::fi_atomic_attr { count: 0, size: 0 },
                max_members: 0,
                mode: 0,
            };
            (unsafe {
                fab(|| {
                    libfabric_sys::inlined_fi_query_collective(
                        domain,
                        libfabric_sys::fi_collective_op_FI_ALLGATHER,
                        &raw mut attr,
                        0,
                    )
                })
            }) == 0
        };

        let alloc_manager = AllocInfoManager::new();
        let ofi = Arc::new(Self {
            num_pes,
            my_pe: my_pmi.rank(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            disable_on_node_shmem,
            #[cfg(feature = "enable-on-node-shmem")]
            job_id,
            _my_pmi: my_pmi,
            // info_entry,
            fabric,
            domain,
            alloc_manager: Arc::new(alloc_manager),
            comm_group,
            runtime_allocs: RwLock::new(Vec::new()),
            mr_exchange_via_collective,
            mr_exchange_groups: Mutex::new(HashMap::new()),
            staging: OnceLock::new(),
            staging_parked: Mutex::new(Vec::new()),
            teardown_done: AtomicBool::new(false),
            keep_mem_for_teardown: AtomicBool::new(false),
            teardown_mem: Mutex::new(Vec::new()),
            cap_cache: (0..CAP_TYPES * CAP_QUERIES)
                .map(|_| AtomicU8::new(0))
                .collect(),
            virt_addr,
            collectives,
            blocked_count: AtomicUsize::new(0),
        });

        Ok(ofi)
    }

    /// C4: the cached answer of `query` for element type `T`, asking the provider (`ask`) only the first time. Two threads
    /// asking at once may both call `ask`; they get the same answer.
    fn cached_cap<T: 'static>(&self, query: CapQuery, ask: impl FnOnce() -> bool) -> bool {
        let Some(row) = cap_type_index::<T>() else {
            return ask();
        };
        let slot = &self.cap_cache[row * CAP_QUERIES + query.column()];
        match slot.load(Ordering::Relaxed) {
            0 => {
                let avail = ask();
                slot.store(if avail { 2 } else { 1 }, Ordering::Relaxed);
                avail
            }
            v => v == 2,
        }
    }

    fn atomic_avail_inner<T: 'static>(&self) -> bool {
        let cg = &self.comm_group;
        let Some(data_type) = rust_type_to_fi_type::<T>() else {
            return false;
        };
        let mut count: usize = 0;
        let mut avail = true;
        let ret = unsafe {
            fab(|| {
                libfabric_sys::inlined_fi_atomicvalid(
                    cg.ep,
                    data_type,
                    libfabric_sys::fi_op_FI_SUM,
                    &raw mut count,
                )
            })
        };
        avail &= ret == 0;

        let ret = unsafe {
            fab(|| {
                libfabric_sys::inlined_fi_fetch_atomicvalid(
                    cg.ep,
                    data_type,
                    libfabric_sys::fi_op_FI_ATOMIC_READ,
                    &raw mut count,
                )
            })
        };
        avail &= ret == 0;

        let ret = unsafe {
            fab(|| {
                libfabric_sys::inlined_fi_compare_atomicvalid(
                    cg.ep,
                    data_type,
                    libfabric_sys::fi_op_FI_CSWAP,
                    &raw mut count,
                )
            })
        };
        avail &= ret == 0;
        avail
    }

    fn atomic_op_avail_inner<T: 'static>(&self, op: AtomicOpKind) -> bool {
        let cg = &self.comm_group;
        let Some(data_type) = rust_type_to_fi_type::<T>() else {
            return false;
        };
        let mut count: usize = 0;
        let fi_op = match op {
            AtomicOpKind::Min => libfabric_sys::fi_op_FI_MIN,
            AtomicOpKind::Max => libfabric_sys::fi_op_FI_MAX,
            AtomicOpKind::Sum => libfabric_sys::fi_op_FI_SUM,
            AtomicOpKind::Prod => libfabric_sys::fi_op_FI_PROD,
            AtomicOpKind::BitAnd => libfabric_sys::fi_op_FI_BAND,
            AtomicOpKind::BitOr => libfabric_sys::fi_op_FI_BOR,
            AtomicOpKind::BitXor => libfabric_sys::fi_op_FI_BXOR,
            AtomicOpKind::Read => libfabric_sys::fi_op_FI_ATOMIC_READ,
            AtomicOpKind::Write => libfabric_sys::fi_op_FI_ATOMIC_WRITE,
            AtomicOpKind::Cas => libfabric_sys::fi_op_FI_CSWAP,
        };

        let mut avail = true;
        if matches!(op, AtomicOpKind::Read) {
            // LF-LOAD1: `FI_ATOMIC_READ` is only defined as a fetching atomic (fi_atomic(3)); the non-fetch query rejects it
            // (util `ofi_atomic_valid`, as used by rxm, and verbs both do), which sent every `NetworkAtomicArray` load down
            // the active-message path. Ask only the fetch query, as `atomic_avail_inner` does.
            let ret = unsafe {
                fab(|| {
                    libfabric_sys::inlined_fi_fetch_atomicvalid(
                        cg.ep,
                        data_type,
                        fi_op,
                        &raw mut count,
                    )
                })
            };
            avail &= ret == 0;
        } else if matches!(op, AtomicOpKind::Cas) {
            let ret = unsafe {
                fab(|| {
                    libfabric_sys::inlined_fi_compare_atomicvalid(
                        cg.ep,
                        data_type,
                        fi_op,
                        &raw mut count,
                    )
                })
            };
            avail &= ret == 0;
        } else {
            let ret = unsafe {
                fab(|| {
                    libfabric_sys::inlined_fi_atomicvalid(cg.ep, data_type, fi_op, &raw mut count)
                })
            };
            avail &= ret == 0;

            let ret = unsafe {
                fab(|| {
                    libfabric_sys::inlined_fi_fetch_atomicvalid(
                        cg.ep,
                        data_type,
                        fi_op,
                        &raw mut count,
                    )
                })
            };
            avail &= ret == 0;
        }
        avail
    }

    pub(crate) fn atomic_avail<T: 'static>(&self) -> bool {
        self.cached_cap::<T>(CapQuery::Atomic, || self.atomic_avail_uncached::<T>())
    }

    fn atomic_avail_uncached<T: 'static>(&self) -> bool {
        let id = std::any::TypeId::of::<T>();
        if id == std::any::TypeId::of::<u8>() {
            self.atomic_avail_inner::<u8>()
        } else if id == std::any::TypeId::of::<u16>() {
            self.atomic_avail_inner::<u16>()
        } else if id == std::any::TypeId::of::<u32>() {
            self.atomic_avail_inner::<u32>()
        } else if id == std::any::TypeId::of::<u64>() {
            self.atomic_avail_inner::<u64>()
        } else if id == std::any::TypeId::of::<i8>() {
            self.atomic_avail_inner::<i8>()
        } else if id == std::any::TypeId::of::<i16>() {
            self.atomic_avail_inner::<i16>()
        } else if id == std::any::TypeId::of::<i32>() {
            self.atomic_avail_inner::<i32>()
        } else if id == std::any::TypeId::of::<i64>() {
            self.atomic_avail_inner::<i64>()
        } else if id == std::any::TypeId::of::<usize>() {
            self.atomic_avail_inner::<usize>()
        } else if id == std::any::TypeId::of::<isize>() {
            self.atomic_avail_inner::<isize>()
        } else {
            false
        }
    }

    pub(crate) fn atomic_op_avail<T: 'static>(&self, op: AtomicOpType) -> bool {
        let op_kind = match op {
            AtomicOpType::Min | AtomicOpType::FetchMin => AtomicOpKind::Min,
            AtomicOpType::Max | AtomicOpType::FetchMax => AtomicOpKind::Max,
            AtomicOpType::Sum | AtomicOpType::FetchSum => AtomicOpKind::Sum,
            AtomicOpType::Prod | AtomicOpType::FetchProd => AtomicOpKind::Prod,
            AtomicOpType::BitOr | AtomicOpType::FetchBitOr => AtomicOpKind::BitOr,
            AtomicOpType::BitXor | AtomicOpType::FetchBitXor => AtomicOpKind::BitXor,
            AtomicOpType::BitAnd | AtomicOpType::FetchBitAnd => AtomicOpKind::BitAnd,
            AtomicOpType::Read => AtomicOpKind::Read,
            AtomicOpType::Write => AtomicOpKind::Write,
            AtomicOpType::Cas => AtomicOpKind::Cas,
        };
        self.cached_cap::<T>(CapQuery::AtomicOp(op_kind), || {
            self.atomic_op_avail_uncached::<T>(op_kind)
        })
    }

    fn atomic_op_avail_uncached<T: 'static>(&self, op_kind: AtomicOpKind) -> bool {
        let id = std::any::TypeId::of::<T>();
        if id == std::any::TypeId::of::<u8>() {
            self.atomic_op_avail_inner::<u8>(op_kind)
        } else if id == std::any::TypeId::of::<u16>() {
            self.atomic_op_avail_inner::<u16>(op_kind)
        } else if id == std::any::TypeId::of::<u32>() {
            self.atomic_op_avail_inner::<u32>(op_kind)
        } else if id == std::any::TypeId::of::<u64>() {
            self.atomic_op_avail_inner::<u64>(op_kind)
        } else if id == std::any::TypeId::of::<i8>() {
            self.atomic_op_avail_inner::<i8>(op_kind)
        } else if id == std::any::TypeId::of::<i16>() {
            self.atomic_op_avail_inner::<i16>(op_kind)
        } else if id == std::any::TypeId::of::<i32>() {
            self.atomic_op_avail_inner::<i32>(op_kind)
        } else if id == std::any::TypeId::of::<i64>() {
            self.atomic_op_avail_inner::<i64>(op_kind)
        } else if id == std::any::TypeId::of::<usize>() {
            self.atomic_op_avail_inner::<usize>(op_kind)
        } else if id == std::any::TypeId::of::<isize>() {
            self.atomic_op_avail_inner::<isize>(op_kind)
        } else {
            false
        }
    }

    pub(crate) fn collective_avail<T: 'static>(&self, op: CollectiveOpKind) -> bool {
        // no multicast groups without FI_COLLECTIVE (see `alloc_mc_group`)
        if !self.collectives {
            return false;
        }
        let op_index = match op {
            CollectiveOpKind::Barrier => 0,
            CollectiveOpKind::Broadcast => 1,
            CollectiveOpKind::AllToAll => 2,
            CollectiveOpKind::AllReduce(_) => 3,
            CollectiveOpKind::AllGather => 4,
            CollectiveOpKind::ReduceScatter(_) => 5,
            CollectiveOpKind::Reduce(_) => 6,
            CollectiveOpKind::Scatter => 7,
            CollectiveOpKind::Gather => 8,
        };
        let (fi_op, reduce_op) = match op {
            CollectiveOpKind::Barrier => (libfabric_sys::fi_collective_op_FI_BARRIER, None),
            CollectiveOpKind::Broadcast => (libfabric_sys::fi_collective_op_FI_BROADCAST, None),
            CollectiveOpKind::AllToAll => (libfabric_sys::fi_collective_op_FI_ALLTOALL, None),
            CollectiveOpKind::AllReduce(reduce_op) => (
                libfabric_sys::fi_collective_op_FI_ALLREDUCE,
                Some(reduce_op),
            ),
            CollectiveOpKind::AllGather => (libfabric_sys::fi_collective_op_FI_ALLGATHER, None),
            CollectiveOpKind::ReduceScatter(reduce_op) => (
                libfabric_sys::fi_collective_op_FI_REDUCE_SCATTER,
                Some(reduce_op),
            ),
            CollectiveOpKind::Reduce(reduce_op) => {
                (libfabric_sys::fi_collective_op_FI_REDUCE, Some(reduce_op))
            }
            CollectiveOpKind::Scatter => (libfabric_sys::fi_collective_op_FI_SCATTER, None),
            CollectiveOpKind::Gather => (libfabric_sys::fi_collective_op_FI_GATHER, None),
        };

        let Some(data_type) = rust_type_to_fi_type::<T>() else {
            return false;
        };
        let mut attr = libfabric_sys::fi_collective_attr {
            op: 0,
            datatype: data_type,
            datatype_attr: libfabric_sys::fi_atomic_attr { count: 0, size: 0 },
            max_members: 0,
            mode: 0,
        };

        let reduce_index = match &reduce_op {
            None => 0,
            Some(ReduceOp::Min) => 1,
            Some(ReduceOp::Max) => 2,
            Some(ReduceOp::Sum) => 3,
            Some(ReduceOp::Prod) => 4,
            Some(ReduceOp::BitAnd) => 5,
            Some(ReduceOp::BitOr) => 6,
            Some(ReduceOp::BitXor) => 7,
        };
        if let Some(reduce_op) = reduce_op {
            let reduce_fi_op = match reduce_op {
                ReduceOp::Min => libfabric_sys::fi_op_FI_MIN,
                ReduceOp::Max => libfabric_sys::fi_op_FI_MAX,
                ReduceOp::Sum => libfabric_sys::fi_op_FI_SUM,
                ReduceOp::Prod => libfabric_sys::fi_op_FI_PROD,
                ReduceOp::BitAnd => libfabric_sys::fi_op_FI_BAND,
                ReduceOp::BitOr => libfabric_sys::fi_op_FI_BOR,
                ReduceOp::BitXor => libfabric_sys::fi_op_FI_BXOR,
            };
            attr.op = reduce_fi_op;
        }
        let query = CapQuery::Collective {
            op: op_index,
            reduce: reduce_index,
        };
        self.cached_cap::<T>(query, || {
            // SAFETY: `self.domain` is the domain opened at start-up, live until teardown, and `attr` is an initialised
            // local the provider may write during the call.
            (unsafe {
                fab(|| {
                    libfabric_sys::inlined_fi_query_collective(self.domain, fi_op, &raw mut attr, 0)
                })
            }) == 0
        })
    }

    /// Returns the cached multicast group for `pes`, joining it on first use. Allocations must
    /// go through this rather than `create_mc_group`: see `mr_exchange_groups` (cid exhaustion).
    /// The multicast group an allocation over `pes` runs its native collectives on: [`Self::cached_mc_group`], or none
    /// when the provider has no libfabric collectives (CXI, see `ProviderFamily`). Without one, `collective_avail` is
    /// false, so the allocation's collectives take the put/get path and never reach a native collective.
    fn alloc_mc_group(&self, pes: &[usize]) -> Option<Arc<RawMcGroup>> {
        self.collectives.then(|| self.cached_mc_group(pes))
    }

    fn cached_mc_group(&self, pes: &[usize]) -> Arc<RawMcGroup> {
        self.mr_exchange_groups
            .lock()
            .entry(pes.to_vec())
            .or_insert_with(|| self.create_mc_group(pes))
            .clone()
    }

    fn create_mc_group(&self, pes: &[usize]) -> Arc<RawMcGroup> {
        let cg = &self.comm_group;
        let mut av_set_attr = libfabric_sys::fi_av_set_attr {
            flags: 0,
            count: pes.len(),
            start_addr: cg.mapped_addresses[pes[0]],
            end_addr: cg.mapped_addresses[pes[0]],
            stride: 1,
            comm_key_size: 0,
            comm_key: std::ptr::null_mut(),
        };
        let av_set = unsafe {
            let mut av_set = MaybeUninit::<*mut libfabric_sys::fid_av_set>::uninit();
            let res = fab(|| {
                libfabric_sys::inlined_fi_av_set(
                    cg.av,
                    &raw mut av_set_attr,
                    av_set.as_mut_ptr(),
                    std::ptr::null_mut(),
                )
            });
            if res != 0 {
                panic!("Error creating AV set: {}", res);
            }
            av_set.assume_init()
        };

        for pe in pes.iter().skip(1) {
            let ret = unsafe {
                fab(|| libfabric_sys::inlined_fi_av_set_insert(av_set, cg.mapped_addresses[*pe]))
            };
            if ret < 0 {
                panic!("Error inserting address into AV set: {}", ret);
            }
        }

        let mut ctx = libfabric_sys::fi_context2 {
            internal: [std::ptr::null_mut(); 8],
        };

        let av_set_addr = unsafe {
            let mut addr: u64 = 0;
            let ret = fab(|| libfabric_sys::inlined_fi_av_set_addr(av_set, &raw mut addr));
            if ret != 0 {
                panic!("Error getting AV set address: {}", ret);
            }
            addr
        };
        // One join in flight per PE: held across issue and completion wait.
        let _join_guard = cg.join_lock.lock();
        let mc = unsafe {
            let mut mc = MaybeUninit::<*mut libfabric_sys::fid_mc>::uninit();
            // Join issue queues coll-provider work unlocked -- serialize it against
            // `progress()` exactly like `post_collective` does.
            let ret = {
                let _lock = cg.lock.lock();
                fab(|| {
                    libfabric_sys::inlined_fi_join_collective(
                        cg.ep,
                        av_set_addr,
                        av_set,
                        0,
                        mc.as_mut_ptr(),
                        (&raw mut ctx).cast::<libc::c_void>(),
                    )
                })
            };
            if ret != 0 {
                panic!("Error registering memory for MC group: {}", ret);
            }
            cg.wait_for_join_event((&raw mut ctx).cast::<libc::c_void>());
            mc.assume_init()
        };
        Arc::new(RawMcGroup {
            mc,
            av_set,
            coll_addr: av_set_addr,
        })
    }

    /// `token`: what the on-node backing hands to same-node peers through this exchange (the xpmem segid; 0 = nothing).
    /// It is appended to the slot at compile time under `enable-on-node-shmem`, so every PE uses the same slot size.
    fn build_local_mr_info_bytes(
        &self,
        mem: *const [u8],
        mr: *mut libfabric_sys::fid_mr,
        strict_mr: *mut libfabric_sys::fid_mr,
        token: u64,
    ) -> Vec<u8> {
        // The region's virtual address, whatever the addressing mode: peers translate addresses between PEs with it
        // (`AllocInfoManager::local_addr`/`remote_addr`), which needs one distinct range per region. With
        // FI_MR_VIRT_ADDR (verbs) it is also what RMA names; without it (CXI) RMA names an offset from it, see
        // `RemoteMemAddressInfo::rma_base`. (It was 0 without FI_MR_VIRT_ADDR, which no provider used here.)
        let addr = mem.cast::<u8>() as u64;

        let addr_size = mem.len();

        let mut key_bytes = unsafe {
            let mut base_addr = addr;
            let mut key_size = (*(*self.comm_group.info_entry).domain_attr).mr_key_size;
            let mut raw_key = vec![0u8; key_size + std::mem::size_of::<u64>()];
            if (*(*self.comm_group.info_entry).domain_attr).mr_mode
                & (libfabric_sys::FI_MR_RAW as i32)
                != 0
            {
                let err = libfabric_sys::inlined_fi_mr_raw_attr(
                    mr,
                    &raw mut base_addr,
                    raw_key.as_mut_ptr().cast(),
                    &raw mut key_size,
                    0,
                );

                if err != 0 {
                    panic!("Error getting raw MR key: {}", err);
                }

                let raw_key_len = raw_key.len();
                raw_key[raw_key_len - std::mem::size_of::<u64>()..].copy_from_slice(
                    std::slice::from_raw_parts((&raw const base_addr).cast::<u8>(), 8),
                );
                raw_key
            } else {
                let key = libfabric_sys::inlined_fi_mr_key(mr);
                if key == u64::MAX {
                    panic!("Error getting MR key: {}", key);
                }

                let mut bytes = vec![0; std::mem::size_of::<u64>() + std::mem::size_of::<usize>()];
                bytes[..std::mem::size_of::<u64>()].copy_from_slice(std::slice::from_raw_parts(
                    (&raw const key).cast::<u8>(),
                    std::mem::size_of::<u64>(),
                ));
                bytes[std::mem::size_of::<u64>()..].copy_from_slice(std::slice::from_raw_parts(
                    (&raw const base_addr).cast::<u8>(),
                    std::mem::size_of::<usize>(),
                ));

                bytes
            }
        };

        key_bytes.extend(unsafe {
            std::slice::from_raw_parts(
                (&raw const addr_size).cast::<u8>(),
                std::mem::size_of::<usize>(),
            )
        });

        // LFBW-RO2: the strict-order alias's key (`OptOfi::reg_mr`), in every record so every PE uses the same slot size
        let strict_key = if strict_mr.is_null() {
            NO_STRICT_KEY
        } else {
            // SAFETY: `strict_mr` is a live MR registered by `reg_mr` (only without raw keys, so `fi_mr_key` applies).
            let k = unsafe { libfabric_sys::inlined_fi_mr_key(strict_mr) };
            if k == u64::MAX {
                panic!("Error getting strict-order MR key: {}", k);
            }
            k
        };
        key_bytes.extend_from_slice(&strict_key.to_ne_bytes());

        #[cfg(feature = "enable-on-node-shmem")]
        key_bytes.extend_from_slice(&token.to_ne_bytes());
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let _ = token;
        key_bytes
    }

    /// REG-ERR1: the failed-entry marker, sent by a PE that could not allocate or register its memory for a collective
    /// allocation: a record of the same length as `build_local_mr_info_bytes` builds, all zero, so its length word
    /// (the last word before the strict-order key) is 0. No registration is 0 bytes long, so it cannot be mistaken for
    /// a real record.
    fn failed_mr_info_bytes(&self) -> Vec<u8> {
        // SAFETY: `info_entry` and its `domain_attr` are valid for the lifetime of the comm group.
        let (key_size, mr_mode) = unsafe {
            let attr = &*(*self.comm_group.info_entry).domain_attr;
            (attr.mr_key_size, attr.mr_mode)
        };
        // `mr_mode` is a C int bit mask: reinterpret the bits, as the FI_MR_* constants are u32
        let key_part = if mr_mode.cast_unsigned() & libfabric_sys::FI_MR_RAW != 0 {
            key_size + std::mem::size_of::<u64>()
        } else {
            std::mem::size_of::<u64>() + std::mem::size_of::<usize>()
        };
        let token = if cfg!(feature = "enable-on-node-shmem") {
            std::mem::size_of::<u64>()
        } else {
            0
        };
        // key part, length, strict-order key, token
        vec![0u8; key_part + std::mem::size_of::<usize>() + std::mem::size_of::<u64>() + token]
    }

    /// Whether a received record (token already split off) is the failed-entry marker (`failed_mr_info_bytes`).
    fn is_failed_mr_info(info: &[u8]) -> bool {
        let words = std::mem::size_of::<usize>() + std::mem::size_of::<u64>();
        info.len() >= words
            && info[info.len() - words..info.len() - std::mem::size_of::<u64>()]
                .iter()
                .all(|&b| b == 0)
    }

    /// Splits the token off a received slot (see `build_local_mr_info_bytes`).
    fn split_mr_token(chunk: &[u8]) -> (&[u8], u64) {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            let (info, tok) = chunk.split_at(chunk.len() - 8);
            (
                info,
                u64::from_ne_bytes(tok.try_into().expect("split_at(len - 8) leaves 8 bytes")),
            )
        }
        #[cfg(not(feature = "enable-on-node-shmem"))]
        (chunk, 0)
    }

    /// Decodes a record of `build_local_mr_info_bytes` (token already split off): the strict-order key is its last word.
    fn decode_remote_mem_info_strict(&self, chunk: &[u8]) -> RemoteMemAddressInfo {
        let (info, strict) = chunk
            .split_last_chunk::<{ std::mem::size_of::<u64>() }>()
            .expect("MR info record ends with its 8-byte strict-order key");
        let strict = u64::from_ne_bytes(*strict);
        let mut info = self.decode_remote_mem_info(info);
        if strict != NO_STRICT_KEY {
            info.strict_key = strict;
        }
        info
    }

    fn decode_remote_mem_info(&self, chunk: &[u8]) -> RemoteMemAddressInfo {
        let addr_len = unsafe {
            *chunk[chunk.len() - std::mem::size_of::<usize>()..]
                .as_ptr()
                .cast::<u64>()
        };
        let key_addr = unsafe {
            *chunk[chunk.len() - std::mem::size_of::<usize>() - std::mem::size_of::<u64>()
                ..chunk.len() - std::mem::size_of::<usize>()]
                .as_ptr()
                .cast::<u64>()
        };
        let mut key = chunk
            [..chunk.len() - std::mem::size_of::<usize>() - std::mem::size_of::<u64>()]
            .to_vec();

        if unsafe { (*(*self.comm_group.info_entry).domain_attr).mr_mode }
            & (libfabric_sys::FI_MR_RAW as i32)
            != 0
        {
            let mut mapped_key = 0u64;
            let err = unsafe {
                libfabric_sys::inlined_fi_mr_map_raw(
                    self.domain,
                    key_addr,
                    key.as_mut_ptr(),
                    key.len(),
                    &raw mut mapped_key,
                    0,
                )
            };
            if err != 0 {
                panic!("Error mapping raw MR key: {}", err);
            }
            RemoteMemAddressInfo {
                mem_address: key_addr as *const u8,
                mr_base: key_addr as *const u8,
                virt_addr: self.virt_addr,
                key: mapped_key,
                strict_key: mapped_key,
                len: addr_len as usize,
            }
        } else {
            let mut key_mapped = 0u64;
            unsafe {
                std::slice::from_raw_parts_mut((&raw mut key_mapped).cast::<u8>(), 8)
                    .copy_from_slice(&key)
            };
            RemoteMemAddressInfo {
                mem_address: key_addr as *const u8,
                mr_base: key_addr as *const u8,
                virt_addr: self.virt_addr,
                key: key_mapped,
                strict_key: key_mapped,
                len: addr_len as usize,
            }
        }
    }

    /// Dispatches to the OFI collective (`FI_ALLGATHER`) path when the provider
    /// supports it, else the PMI fallback. Mirrors `libfabric_basic_lamellae::Ofi::exchange_mr_info`.
    ///
    /// `local` is this PE's registration `(memory, mr, strict-order alias)`, or `None` when this PE could not allocate
    /// or register its memory. That PE still takes part, sending the failed-entry marker (REG-ERR1), and every PE gets
    /// `Err` with the lowest PE that failed, so none waits forever. `mr_key_id` must be the same on every PE (it names the
    /// PMI key of the fallback path), so callers draw it before anything can fail.
    fn exchange_mr_info(
        &self,
        pes: &[usize],
        local: Option<MrView>,
        mr_key_id: u64,
        token: u64,
    ) -> Result<MrInfos, usize> {
        let local_bytes = match local {
            Some((mem, mr, strict_mr)) => self.build_local_mr_info_bytes(mem, mr, strict_mr, token),
            None => self.failed_mr_info_bytes(),
        };
        let mut tokens = HashMap::new();
        let mut infos = HashMap::new();
        let mut failed: Option<usize> = None;
        let each = |pe: usize, record: &[u8]| {
            let (info, tok) = Self::split_mr_token(record);
            if Self::is_failed_mr_info(info) {
                failed = Some(failed.map_or(pe, |f| f.min(pe)));
            } else if failed.is_none() {
                tokens.insert(pe, tok);
                infos.insert(pe, self.decode_remote_mem_info_strict(info));
            }
        };
        if self.mr_exchange_via_collective {
            self.collective_exchange_mr_info(pes, &local_bytes, each);
        } else {
            self.manual_exchange_mr_info(pes, &local_bytes, mr_key_id, each);
        }
        match (local, failed) {
            (None, _) => Err(self.my_pe),
            (Some(_), Some(pe)) => Err(pe),
            (Some(_), None) => Ok((infos, tokens)),
        }
    }

    /// `FI_ALLGATHER`-based MR-info exchange: no PMI KVS growth, no per-call
    /// fence -- just one multicast-group allgather. Preferred whenever the
    /// provider supports it (see `mr_exchange_via_collective`).
    /// Calls `each` with every PE's record, in `pes` order.
    fn collective_exchange_mr_info(
        &self,
        pes: &[usize],
        key_bytes: &[u8],
        mut each: impl FnMut(usize, &[u8]),
    ) {
        // Held across a first-use join: every member reaches its first exchange over `pes`
        // at the same point in the (already collectively ordered) alloc sequence.
        let mcast_group = self.cached_mc_group(pes);
        let cg = &self.comm_group;

        let mut all_mem_info_bytes = vec![0u8; key_bytes.len() * pes.len()];
        cg.post_collective(true, || unsafe {
            libfabric_sys::inlined_fi_allgather(
                cg.ep,
                key_bytes.as_ptr().cast(),
                key_bytes.len(),
                std::ptr::null_mut(),
                all_mem_info_bytes.as_mut_ptr().cast(),
                std::ptr::null_mut(),
                mcast_group.coll_addr,
                rust_type_to_fi_type::<u8>().expect("libfabric has a datatype for u8"),
                0,
                std::ptr::null_mut(),
            )
        });

        for (pe, chunk) in all_mem_info_bytes.chunks_exact(key_bytes.len()).enumerate() {
            each(pes[pe], chunk);
        }
    }

    /// PMI-based fallback for exchanging MR info when the provider doesn't
    /// support `FI_ALLGATHER` (`mr_exchange_via_collective == false`). Reuses
    /// the put/get pattern already used for endpoint-address discovery in
    /// `OptOfi::new`. `mr_key_id` must be unique per exchanged allocation;
    /// callers pass the same key used to register the MR (already unique via
    /// `AllocInfoManager::next_key`).
    ///
    /// Uses `barrier(false)` (no `PMIX_COLLECT_DATA`) instead of the generic
    /// `Pmi::exchange()` -- `exchange()` hardcodes `collect_data=true`, which
    /// makes `PMIx_Fence` gather/broadcast the *entire* accumulated PMIx KVS
    /// namespace on every call. Since `mr_key_id` is never reused, that KVS
    /// only grows across the run, so `collect_data=true` here made per-call
    /// cost scale with the total number of allocations ever made, not just
    /// this one -- the root cause of the iteration-to-iteration slowdown seen
    /// on this backend. `barrier(false)` only synchronizes; each PE still
    /// lazily fetches exactly the keys it needs via the `get()` calls below.
    ///
    /// Calls `each` with every PE's record, in `pes` order.
    fn manual_exchange_mr_info(
        &self,
        pes: &[usize],
        local_bytes: &[u8],
        mr_key_id: u64,
        mut each: impl FnMut(usize, &[u8]),
    ) {
        let key = format!("mr_info_{}", mr_key_id);

        self._my_pmi
            .put(&key, local_bytes)
            .expect("PMI put failed during MR-info exchange");
        self._my_pmi
            .barrier(false)
            .expect("PMI barrier failed during MR-info exchange");

        for &pe in pes {
            let bytes = self
                ._my_pmi
                .get(&key, &pe)
                .expect("PMI get failed during MR-info exchange");
            each(pe, &bytes);
        }
    }

    pub(crate) fn init_barrier(self: &Arc<OptOfi>) -> FabricResult<()> {
        let mut coll_attr = libfabric_sys::fi_collective_attr {
            op: 0,
            datatype: 0,
            datatype_attr: libfabric_sys::fi_atomic_attr { count: 0, size: 0 },
            max_members: 0,
            mode: 0,
        };

        // Without FI_COLLECTIVE (CXI, see `ProviderFamily`) the RMA barrier, without asking the provider.
        let err = if self.collectives {
            unsafe {
                fab(|| {
                    libfabric_sys::inlined_fi_query_collective(
                        self.domain,
                        libfabric_sys::fi_collective_op_FI_BARRIER,
                        &raw mut coll_attr,
                        0,
                    )
                })
            }
        } else {
            -(libfabric_sys::FI_ENOSYS.cast_signed())
        };

        if err != 0 {
            let all_pes: Vec<_> = (0..self.num_pes).collect();
            let barrier_size = all_pes.len() * std::mem::size_of::<usize>();
            let barrier_addr = self
                .sub_alloc(&all_pes, barrier_size, std::mem::align_of::<usize>())
                .map_err(|e| {
                    if let AllocError::FabricAllocationError(err_no) = e {
                        FabricError::BarrierError(err_no as u32)
                    } else {
                        FabricError::BarrierError(u32::MAX)
                    }
                })?;

            *self.comm_group.barrier_impl.write() =
                BarrierImpl::Manual(barrier_addr, AtomicUsize::new(0));
            Ok(())
        } else {
            let all_pes: Vec<_> = (0..self.num_pes).collect();
            let mcast_group = self.create_mc_group(&all_pes);
            *self.comm_group.barrier_impl.write() = BarrierImpl::Collective(mcast_group);
            Ok(())
        }
    }

    pub(crate) fn clear_barrier(&self) {
        let mut barrier_impl = self.comm_group.barrier_impl.write();
        *barrier_impl = BarrierImpl::Uninit;
        self.mr_exchange_groups.lock().clear();
    }

    pub(crate) fn alloc(
        self: &Arc<OptOfi>,
        size: usize,
        alloc: AllocationType,
        align: usize,
    ) -> AllocResult<LibfabricAlloc> {
        match alloc {
            AllocationType::Sub(pes) => self.sub_alloc(&pes, size, align),
            AllocationType::Global => self.full_alloc(size, align),
            _ => Err(AllocError::UnexpectedAllocationType(alloc)),
        }
    }

    /// Non-collective: sub-allocates from the pool of already-mmap'd,
    /// already-registered `runtime_allocs` entries (created once, collectively,
    /// at startup / via `alloc_pool()`). Safe to call from a single PE without
    /// any other PE's participation. Returns `Err(AllocError::OutOfMemoryError)`
    /// if no pool entry has room -- callers must not treat this as fatal, only
    /// as "pool exhausted, fall back to some other allocation strategy."
    pub(crate) fn rt_alloc(
        self: &Arc<OptOfi>,
        size: usize,
        align: usize,
    ) -> AllocResult<LibfabricAlloc> {
        // add space for ref count
        let (padding, size, align) = calc_alloc_padding_size_align(size, align);

        let allocs = self.runtime_allocs.read();
        for (inner_alloc, alloc) in allocs.iter() {
            if let Some(addr) = alloc.try_malloc(size, align) {
                let alloc = inner_alloc.rt_alloc(
                    alloc.clone(),
                    addr - inner_alloc.start(),
                    padding,
                    size,
                )?;
                trace!(
                    target: "libfabric-sys",
                    "new rt alloc (OptOfi pool): 0x{:x}-0x{:x} {} {} {:?}",
                    addr,
                    addr + size,
                    addr - inner_alloc.start(),
                    size,
                    alloc,
                );
                return Ok(alloc);
            }
        }
        Err(AllocError::OutOfMemoryError(size))
    }

    /// LF-GET-SMALL1 round 2: registers `len` bytes at `ptr` for local access, for one operation whose unregistered
    /// destination is at least `LAMELLAR_LF_OPREG_MIN` bytes (default 1 MiB, as the ucx backend's staging limit; 0
    /// turns it off and every unregistered destination is staged). The get then lands in the caller's buffer instead of
    /// a staging block, so there is no copy-out. `None` (below the limit, off, a provider without provider-assigned
    /// keys, or a failed registration) means "stage as before". The registration is closed when the [`OpMr`] drops,
    /// which the futures do only after the operation has completed, so pinned memory is bounded by the operations in
    /// flight.
    ///
    /// # Safety
    /// `ptr` must be valid for `len` bytes until the returned [`OpMr`] is dropped.
    pub(crate) unsafe fn op_mr(&self, ptr: *mut u8, len: usize) -> Option<OpMr> {
        let min = opreg_min();
        if min == 0 || len < min {
            return None;
        }
        // SAFETY: `info_entry` is valid for the lifetime of the comm group.
        let attr = unsafe { (*self.comm_group.info_entry).domain_attr };
        // SAFETY: its `domain_attr` is valid for the same lifetime.
        let mr_mode = unsafe { (*attr).mr_mode }.cast_unsigned();
        if mr_mode & libfabric_sys::FI_MR_PROV_KEY == 0 {
            return None;
        }
        let mut mr = MaybeUninit::<*mut libfabric_sys::fid_mr>::uninit();
        // SAFETY: `domain` is this backend's live domain; `ptr`/`len` are valid (fn contract); `mr` is written on
        // success.
        let ret = unsafe {
            fab(|| {
                libfabric_sys::inlined_fi_mr_reg(
                    self.domain,
                    ptr.cast::<libc::c_void>(),
                    len,
                    (libfabric_sys::FI_READ | libfabric_sys::FI_WRITE) as u64,
                    0,
                    0,
                    // the destination of RDMA reads: the same PCIe relaxed ordering as the heap (LF-BW1: without it,
                    // concurrent reads into many processes of a node land at about a fifth of line rate)
                    mr_reg_flags(),
                    mr.as_mut_ptr(),
                    std::ptr::null_mut(),
                )
            })
        };
        if ret != 0 {
            return None;
        }
        // SAFETY: `fi_mr_reg` succeeded, so it wrote `mr`.
        let mr = unsafe { mr.assume_init() };
        // SAFETY: `mr` was just registered on this domain.
        if unsafe { self.bind_and_enable_mr_if_required(mr) }.is_err() {
            return None;
        }
        lf_diag::OP_MRS.fetch_add(1, Ordering::Relaxed);
        Some(OpMr {
            mr,
            // SAFETY: `mr` is live.
            desc: unsafe { libfabric_sys::inlined_fi_mr_desc(mr) },
        })
    }

    /// Registered scratch memory for an RDMA op whose local buffer would
    /// otherwise be plain heap/stack memory. With verbs;ofi_rxm the provider
    /// registers such buffers on the fly through the MR cache, and a cached
    /// entry can go stale when the heap range is recycled -- a GET then lands
    /// in old physical pages. A sub-range of our already-registered pool is a
    /// pure cache hit, so staging removes both the staleness and the per-op
    /// registration cost.
    ///
    /// Blocks are recycled by the shared staging pool; the returned [`Staging`] goes back to it when dropped.
    ///
    /// `None` means "use the caller's own buffer" (staging disabled, empty
    /// op, or pool exhausted after letting in-flight ops drain).
    pub(crate) fn staging_alloc(self: &Arc<OptOfi>, bytes: usize, align: usize) -> Option<Staging> {
        let pool = self.staging_pool();
        pool.alloc(bytes, align, || {
            // let unmanaged operations in flight finish (their staging blocks are released by `wait_all`), then retry
            if self.staging_parked.lock().is_empty() {
                self.progress_all();
            } else {
                self.wait_all();
            }
        })
    }

    fn staging_pool(self: &Arc<OptOfi>) -> &RtStagingPool<LibfabricAlloc> {
        self.staging.get_or_init(|| {
            let ofi = Arc::downgrade(self);
            RtStagingPool::new("libfabric", move |len, align| {
                let alloc = ofi.upgrade()?.rt_alloc(len, align).ok()?;
                Some((alloc.start(), alloc))
            })
        })
    }

    /// LI-14: how an unregistered local buffer of `len` `T`s is staged in pieces when it is too big for one pooled
    /// staging block (more than `LAMELLAR_RDMA_STAGING_MAX` bytes): `Some((n, w))`, `n` elements per piece (at most
    /// `LAMELLAR_RDMA_STAGING_PIECE` bytes, LI14-PIECE1) and `w` pieces in flight. `None`: stage it whole as before
    /// (it fits one block, staging is off, or one `T` is bigger than a block).
    pub(crate) fn staging_piece_plan<T>(self: &Arc<OptOfi>, len: usize) -> Option<(usize, usize)> {
        let elem = std::mem::size_of::<T>();
        if elem == 0 || std::mem::align_of::<T>() > crate::lamellae::comm::staging::BLOCK_ALIGN {
            return None;
        }
        let pool = self.staging_pool();
        let max = pool.max_pooled_bytes()?;
        let whole = max / elem;
        if whole == 0 || whole >= len {
            return None;
        }
        let (piece_bytes, window) = pool.piece_plan(len.saturating_mul(elem));
        Some(((piece_bytes / elem).clamp(1, whole), window))
    }

    /// Keep `staging` (and run `copy_out` on it afterwards, if given) until every operation issued so far has
    /// completed: the next `wait_all`. For unmanaged puts and gets, whose source or destination must stay valid until
    /// then anyway.
    pub(crate) fn park_staging(
        &self,
        staging: Staging,
        copy_out: Option<Box<dyn FnOnce(&Staging) + Send>>,
    ) {
        self.staging_parked
            .lock()
            .push(ParkedStaging { staging, copy_out });
    }

    /// Final teardown: every operation has completed (the caller has just drained), so run the pending copy-outs and
    /// give the staging slabs back. They hold an `Arc<OptOfi>`, which would otherwise keep it alive forever.
    pub(crate) fn staging_teardown(&self) {
        let parked = std::mem::take(&mut *self.staging_parked.lock());
        for ParkedStaging { staging, copy_out } in parked {
            if let Some(copy_out) = copy_out {
                copy_out(&staging);
            }
        }
        if let Some(pool) = self.staging.get() {
            pool.release_all();
        }
    }

    /// Release the parked staging blocks if no operation is in flight. The blocks were all parked after their
    /// operation was posted and before this runs, and "everything issued so far has completed" is sampled after, so
    /// every parked operation is covered; when other threads keep issuing, the blocks simply stay parked for the next
    /// `wait_all`.
    fn release_parked(&self) {
        let parked = std::mem::take(&mut *self.staging_parked.lock());
        if parked.is_empty() {
            return;
        }
        if !self.comm_group.quiescent() {
            self.staging_parked.lock().extend(parked);
            return;
        }
        for ParkedStaging { staging, copy_out } in parked {
            if let Some(copy_out) = copy_out {
                copy_out(&staging);
            }
        }
    }

    pub(crate) fn staging_fallbacks(&self) -> usize {
        self.staging.get().map_or(0, |pool| pool.fallbacks())
    }

    pub(crate) fn inject_size(&self) -> usize {
        unsafe { (*(*self.comm_group.info_entry).tx_attr).inject_size }
    }

    /// Returns the MR descriptor of the registered memory that actually backs the local buffer at `addr`: a
    /// `runtime_allocs` (staging pool) entry, else any other live allocation of this backend (an array or shared
    /// memory region segment), else null. The provider validates the local-buffer desc against its real backing MR:
    /// a staged buffer's real MR is the pool's, not the target alloc's (passing the wrong one causes SIGBUS at real
    /// network scale under `FI_MR_ENDPOINT`), and on verbs a desc whose MR does not contain the buffer fails the
    /// operation with a local protection error (LF-LLGB1: a put out of an array segment into a pool-backed receive
    /// buffer used to get the pool's desc). Null is the "not registered" desc: the domain is opened without
    /// `FI_MR_LOCAL`, so the provider registers such a buffer itself.
    pub(crate) fn local_desc_for(&self, addr: usize) -> *mut std::ffi::c_void {
        {
            let allocs = self.runtime_allocs.read();
            for (alloc, _) in allocs.iter() {
                let start = alloc.start();
                if addr >= start && addr < start + alloc.num_bytes() {
                    return alloc.mr_desc;
                }
            }
        }
        self.alloc_manager
            .local_desc_for(addr)
            .unwrap_or(std::ptr::null_mut())
    }

    /// Registers `len` bytes at `ptr` for local and remote read and write with this backend's flags
    /// ([`mr_reg_flags`]) and binds the region when the domain needs it.
    ///
    /// LFBW-RO2: with PCIe relaxed ordering on, the range is registered a second time without it. Peers write flags
    /// through that strict-order alias's key (`CommAllocRdma::put_flag_unmanaged`): a write without relaxed ordering
    /// cannot pass earlier writes into this memory, so a flag cannot be seen before the data it guards. The second
    /// value is the alias, or null when there is none (relaxed ordering off, or a provider without provider-assigned
    /// keys or with raw keys; relaxed ordering only takes effect on verbs, which has neither).
    ///
    /// # Safety
    /// `ptr` must be valid for `len` bytes until both regions are closed.
    unsafe fn reg_mr(
        &self,
        ptr: *mut u8,
        len: usize,
        mr_key: u64,
    ) -> AllocResult<(*mut libfabric_sys::fid_mr, *mut libfabric_sys::fid_mr)> {
        let reg = |flags: u64, key: u64| -> AllocResult<*mut libfabric_sys::fid_mr> {
            let mut mr = MaybeUninit::<*mut libfabric_sys::fid_mr>::uninit();
            // SAFETY: `domain` is this backend's live domain; `ptr`/`len` are valid (fn contract); `mr` is written on
            // success.
            let ret = unsafe {
                fab(|| {
                    libfabric_sys::inlined_fi_mr_reg(
                        self.domain,
                        ptr.cast::<libc::c_void>(),
                        len,
                        (libfabric_sys::FI_READ
                            | libfabric_sys::FI_WRITE
                            | libfabric_sys::FI_REMOTE_READ
                            | libfabric_sys::FI_REMOTE_WRITE) as u64,
                        0,
                        key,
                        flags,
                        mr.as_mut_ptr(),
                        std::ptr::null_mut(),
                    )
                })
            };
            if ret != 0 {
                eprintln!("Error registering memory region: {}", ret);
                return Err(AllocError::FabricAllocationError(-ret));
            }
            // SAFETY: `fi_mr_reg` succeeded, so it wrote `mr`.
            let mr = unsafe { mr.assume_init() };
            // SAFETY: `mr` was just registered on this domain (on error it is closed there).
            unsafe { self.bind_and_enable_mr_if_required(mr)? };
            Ok(mr)
        };
        let flags = mr_reg_flags();
        let mr = reg(flags, mr_key)?;
        // SAFETY: `info_entry` and its `domain_attr` are valid for the lifetime of the comm group.
        // `mr_mode` is a C int bit mask: reinterpret the bits, as the FI_MR_* constants are u32.
        let mr_mode =
            unsafe { (*(*self.comm_group.info_entry).domain_attr).mr_mode }.cast_unsigned();
        let alias = flags & FI_MR_RELAXED_ORDERING != 0
            && mr_mode & (libfabric_sys::FI_MR_PROV_KEY | libfabric_sys::compat::FI_MR_BASIC) != 0
            && mr_mode & libfabric_sys::FI_MR_RAW == 0;
        if !alias {
            return Ok((mr, std::ptr::null_mut()));
        }
        // The requested key is ignored under FI_MR_PROV_KEY; keep it distinct anyway.
        match reg(0, mr_key | STRICT_ALIAS_KEY_BIT) {
            Ok(strict) => {
                static LOGGED: std::sync::Once = std::sync::Once::new();
                LOGGED.call_once(|| {
                    debug!("libfabric memory registrations: strict-order aliases for flag writes")
                });
                Ok((mr, strict))
            }
            Err(e) => {
                // SAFETY: `mr` was registered above and is not used afterwards.
                unsafe { close_fid("memory region", &raw mut (*mr).fid) };
                Err(e)
            }
        }
    }

    /// Binds and enables a newly registered MR when the negotiated domain
    /// requires endpoint-bound memory regions (`FI_MR_ENDPOINT`). No-op for
    /// providers that don't require it (everything reachable today).
    ///
    /// # Safety
    /// `mr` must be a live, registered libfabric memory region and `self.comm_group` must have a valid endpoint and `info_entry`.
    unsafe fn bind_and_enable_mr_if_required(
        &self,
        mr: *mut libfabric_sys::fid_mr,
    ) -> AllocResult<()> {
        // SAFETY: `info_entry` and its `domain_attr` are valid for the lifetime of the comm group (set up by libfabric at start-up).
        // `mr_mode` is a C int bit mask: reinterpret the bits, as the FI_MR_* constants are u32.
        let mr_mode =
            unsafe { (*(*self.comm_group.info_entry).domain_attr).mr_mode }.cast_unsigned();
        if mr_mode & libfabric_sys::FI_MR_ENDPOINT == 0 {
            return Ok(());
        }
        // SAFETY: `mr` is a live MR (fn contract) and `comm_group.ep` is the valid endpoint owned by the comm group; both derefs and the FFI call use those live objects.
        let ep = self.comm_group.ep;
        // SAFETY: as above.
        let ep_fid = unsafe { &raw mut (*ep).fid };
        // SAFETY: as above; `ep_fid` is the live endpoint's fid.
        let ret = unsafe { fab(|| libfabric_sys::inlined_fi_mr_bind(mr, ep_fid, 0)) };
        if ret != 0 {
            eprintln!("Error binding memory region to endpoint: {}", ret);
            // SAFETY: `mr` is a live MR (fn contract); the bind failed so the MR is closed here and not used afterwards (error is returned).
            unsafe { close_fid("memory region", &raw mut (*mr).fid) };
            Err(AllocError::FabricAllocationError(-ret))?;
        }
        // SAFETY: `mr` is a live MR (fn contract), bound to the endpoint above.
        let ret = unsafe { fab(|| libfabric_sys::inlined_fi_mr_enable(mr)) };
        if ret != 0 {
            eprintln!("Error enabling memory region: {}", ret);
            // SAFETY: `mr` is a live MR (fn contract); enabling failed so it is closed here and not used afterwards (error is returned).
            unsafe { close_fid("memory region", &raw mut (*mr).fid) };
            Err(AllocError::FabricAllocationError(-ret))?;
        }
        Ok(())
    }

    /// Collectively register `len` bytes at `ptr` (owned by the caller, never freed here) and
    /// exchange the per-PE base addresses and keys. Every PE must call this in the same order;
    /// `ptr` may differ between PEs. Returned offsets/addresses are relative to each PE's own `ptr`.
    pub(crate) fn register_external(
        self: &Arc<OptOfi>,
        ptr: *mut u8,
        len: usize,
    ) -> AllocResult<LibfabricAlloc> {
        let mr_key = self.alloc_manager.next_key() as u64;
        // REG-ERR1: a failed registration still takes part in the MR exchange (failed-entry marker), so that every PE
        // returns the error. `ptr` is valid for `len` bytes and outlives the registrations (this fn's contract).
        let registered = self.register_mem(Ok(((), ptr)), len, mr_key);
        let exchanged = self.exchange_mr_info(
            &(0..self.num_pes).collect::<Vec<_>>(),
            Self::exchange_view(&registered, len),
            mr_key,
            0,
        );
        let ((), mr, strict_mr, (remote_alloc_infos, _)) = self.agree(registered, exchanged)?;
        let mem = LibfabricMem::External(Arc::new(ExternalMem {
            ptr: ptr as usize,
            len,
            ref_cnts: [AtomicUsize::new(0), AtomicUsize::new(0)],
        }));
        // registration is collective over every PE, so the world group serves the collectives of this range too
        let mcast_group = self.alloc_mc_group(&(0..self.num_pes).collect::<Vec<_>>());
        let alloc = LibfabricAlloc::new(
            self.clone(),
            mem,
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(vec![None; self.num_pes]),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(vec![None; self.num_pes]),
            mr,
            strict_mr,
            remote_alloc_infos,
            len,
            0, // no padding: the ref count is not stored in this memory
            self.alloc_manager.clone(),
            mcast_group,
        )
        .map_err(AllocError::FabricAllocationError)?;
        self.alloc_manager.insert(alloc.clone());
        Ok(alloc)
    }

    /// Anonymous, zero-filled memory for an allocation, with its base address.
    fn map_anon(len: usize) -> AllocResult<(LibfabricMem, *mut u8)> {
        let mmap = memmap2::MmapOptions::new()
            .len(len)
            .map_anon()
            .map_err(|_| AllocError::OutOfMemoryError(len))?;
        // anonymous mmap pages are already zero-filled by the kernel
        let mem_base_ptr = mmap.as_ptr().cast::<u8>().cast_mut();
        Ok((LibfabricMem::Mmap(Arc::new(mmap)), mem_base_ptr))
    }

    /// Registers an allocation's memory (`reg_mr`, behind the test-only fault-injection hook). Passes an earlier failure
    /// through. On success: the memory, its base address, the MR and the strict-order alias.
    fn register_mem<M>(
        &self,
        mem: AllocResult<(M, *mut u8)>,
        len: usize,
        mr_key: u64,
    ) -> AllocResult<Registered<M>> {
        let (mem, base) = mem?;
        if crate::lamellae::comm::fault::registration_fails(self.my_pe) {
            return Err(AllocError::RegistrationFailed(
                "injected registration failure (test-fault-injection)".into(),
            ));
        }
        // SAFETY: `base` is valid for `len` bytes (it is `mem`'s mapping, or memory the caller owns) and outlives the
        // registrations: they are closed in `LibfabricAlloc`'s drop, or by `agree` when the collective fails.
        let (mr, strict_mr) = unsafe { self.reg_mr(base, len, mr_key)? };
        Ok((mem, base, mr, strict_mr))
    }

    /// What the MR exchange needs of a registration: `None` for a PE that failed (it sends the failed-entry marker).
    /// Only the address and length of the memory are used: a raw slice pointer, so no `&mut` claims memory that peers
    /// may write as soon as they have the key.
    fn exchange_view<M>(registered: &AllocResult<Registered<M>>, len: usize) -> Option<MrView> {
        registered.as_ref().ok().map(|&(_, base, mr, strict_mr)| {
            (
                std::ptr::slice_from_raw_parts(base.cast_const(), len),
                mr,
                strict_mr,
            )
        })
    }

    /// REG-ERR1: the outcome of a collective allocation or registration on this PE, from its own result and the MR
    /// exchange's. A PE that failed returns its own error; the others close their MRs and return
    /// `PeerRegistrationFailed` with the lowest failed PE (their memory is released when it drops). So every PE of the
    /// collective returns an error, and none is left waiting.
    fn agree<M, K>(
        &self,
        registered: AllocResult<Registered<M>>,
        exchanged: Result<K, usize>,
    ) -> AllocResult<Agreed<M, K>> {
        match (registered, exchanged) {
            (Err(e), _) => {
                tracing::warn!(target: "libfabric-sys", "PE {}: collective memory registration failed: {e}", self.my_pe);
                Err(e)
            }
            (Ok((mem, _, mr, strict_mr)), Err(pe)) => {
                // Both MRs were registered by `register_mem` for this allocation and nothing else holds them: no
                // allocation was built, and the peers drop the keys of a failed collective unused. They are closed before
                // `mem` unmaps the memory. A `fid_mr` starts with its `fid` (libfabric's C layout), so the casts give the
                // fid that `close_fid` takes.
                // SAFETY: `mr` is a live MR (above), not used after this.
                unsafe { close_fid("memory region", mr.cast::<libfabric_sys::fid>()) };
                // SAFETY: as for `mr`; `close_fid` ignores a null `strict_mr` (no alias).
                unsafe { close_fid("memory region", strict_mr.cast::<libfabric_sys::fid>()) };
                drop(mem);
                Err(AllocError::PeerRegistrationFailed(pe))
            }
            (Ok((mem, _, mr, strict_mr)), Ok(keys)) => Ok((mem, mr, strict_mr, keys)),
        }
    }

    fn full_alloc(
        self: &Arc<OptOfi>,
        data_size: usize,
        align: usize,
    ) -> AllocResult<LibfabricAlloc> {
        //add space for ref count and padding to align it
        let (padding, size, _align) = calc_alloc_padding_size_align(data_size, align);

        // Align to page boundaries
        let aligned_size = if (self.alloc_manager.page_size() - 1) & size != 0 {
            (size + self.alloc_manager.page_size()) & !(self.alloc_manager.page_size() - 1)
        } else {
            size
        };

        trace!(target: "libfabric-sys", "Full Allocating aligned size: {} aligned", aligned_size);
        // REG-ERR1: allocation and registration failures are not returned before the MR exchange: this PE still takes
        // part in it (with the failed-entry marker), so that every PE returns the error together
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let mem = Self::map_anon(aligned_size);

        #[cfg(feature = "enable-on-node-shmem")]
        let (mem, mut same_node_bases, mut same_node_segments, token) =
            if self.disable_on_node_shmem {
                (
                    Self::map_anon(aligned_size),
                    vec![None; self.num_pes],
                    vec![None; self.num_pes],
                    0u64,
                )
            } else if use_xpmem() {
                // owner: anonymous 2 MiB aligned memory exported with xpmem_make BEFORE the MR exchange (the segid rides in
                // it); same-node peers attach after the exchange
                let (segment, token) = create_xpmem_segment(aligned_size);
                let local_segment = Arc::new(segment);
                let mem_base_ptr = local_segment.base_ptr();
                let mut same_node_bases = vec![None; self.num_pes];
                let mut same_node_segments = vec![None; self.num_pes];
                same_node_bases[self.my_pe] = Some(mem_base_ptr as usize);
                same_node_segments[self.my_pe] = Some(local_segment.clone());
                (
                    Ok((LibfabricMem::Shmem(local_segment), mem_base_ptr)),
                    same_node_bases,
                    same_node_segments,
                    token,
                )
            } else {
                let alloc_id = LIBFABRIC_SYS_SHMEM_ALLOC_ID.fetch_add(1, Ordering::SeqCst);
                let shmem_id = format!("libfabric_basic_alloc_{}_pe_{}", alloc_id, self.my_pe);
                let local_segment = Arc::new(attach_shmem_segment(
                    self.job_id,
                    aligned_size,
                    align,
                    &shmem_id,
                    alloc_id,
                    true,
                ));
                let mem_base_ptr = local_segment.base_ptr();
                // SAFETY: `mem_base_ptr` is the base of the `aligned_size`-byte segment this PE just created; no peer has
                // its key or has attached it yet, so nothing else accesses it.
                unsafe { std::ptr::write_bytes(mem_base_ptr, 0, aligned_size) };
                let (mut same_node_bases, same_node_segments) = build_same_node_segments(
                    &(0..self.num_pes).collect::<Vec<_>>(),
                    &self.same_node_pes,
                    self.job_id,
                    aligned_size,
                    align,
                    alloc_id,
                    self.my_pe,
                );
                let mut same_node_segments = same_node_segments;
                same_node_bases[self.my_pe] = Some(mem_base_ptr as usize);
                same_node_segments[self.my_pe] = Some(local_segment.clone());
                (
                    Ok((LibfabricMem::Shmem(local_segment), mem_base_ptr)),
                    same_node_bases,
                    same_node_segments,
                    0u64,
                )
            };
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let token = 0u64;
        let mr_key = self.alloc_manager.next_key() as u64;
        let registered = self.register_mem(mem, aligned_size, mr_key);
        let exchanged = self.exchange_mr_info(
            &(0..self.num_pes).collect::<Vec<_>>(),
            Self::exchange_view(&registered, aligned_size),
            mr_key,
            token,
        );
        // every same-node PE attached this PE's segment before it entered the exchange: drop the name now, so a job that
        // is killed later leaves nothing in /dev/shm (a no-op for xpmem, which has no name). Done on the failure path
        // too, before the segments are dropped.
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(segment) = same_node_segments[self.my_pe].as_ref() {
            segment.unlink_name();
        }
        let (mem, mr, strict_mr, (remote_alloc_infos, tokens)) =
            self.agree(registered, exchanged)?;
        #[cfg(feature = "enable-on-node-shmem")]
        if !self.disable_on_node_shmem && use_xpmem() {
            let tokens: Vec<u64> = (0..self.num_pes)
                .map(|pe| tokens.get(&pe).copied().unwrap_or(0))
                .collect();
            attach_xpmem_peers(
                &mut same_node_bases,
                &mut same_node_segments,
                &self.same_node_pes,
                &tokens,
                aligned_size,
                self.my_pe,
            );
        }
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let _ = tokens;

        let mcast_group = self.alloc_mc_group(&(0..self.num_pes).collect::<Vec<_>>());

        let alloc = LibfabricAlloc::new(
            self.clone(),
            mem,
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_bases),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_segments),
            mr,
            strict_mr,
            remote_alloc_infos,
            data_size,
            padding,
            self.alloc_manager.clone(),
            mcast_group,
        )
        .map_err(AllocError::FabricAllocationError)?;
        self.alloc_manager.insert(alloc.clone());
        Ok(alloc)
    }

    fn sub_alloc(
        self: &Arc<OptOfi>,
        pes: &[usize],
        data_size: usize,
        align: usize,
    ) -> AllocResult<LibfabricAlloc> {
        //add space for ref count and padding to align it
        let (padding, size, _align) = calc_alloc_padding_size_align(data_size, align);
        // Align to page boundaries
        let aligned_size = if (self.alloc_manager.page_size() - 1) & size != 0 {
            (size + self.alloc_manager.page_size()) & !(self.alloc_manager.page_size() - 1)
        } else {
            size
        };

        trace!(target: "libfabric-sys", "Sub Allocating aligned size: {} aligned pes: {:?}", aligned_size, pes);

        // REG-ERR1: failures are not returned before the MR exchange (see `full_alloc`)
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let mem = Self::map_anon(aligned_size);
        #[cfg(feature = "enable-on-node-shmem")]
        // A sub-allocation is collective over `pes` only, so PEs outside the group do not advance the
        // per-process shared-memory allocation id. Naming a segment after that id would let the ids drift
        // apart between PEs and hang the next world-wide allocation, so sub-allocations never use shared
        // memory: no same-node peers, and every access goes through the fabric.
        let (mem, same_node_bases, same_node_segments) = (
            Self::map_anon(aligned_size),
            vec![None; self.num_pes],
            vec![None; self.num_pes],
        );
        let mr_key = self.alloc_manager.next_key() as u64;
        let registered = self.register_mem(mem, aligned_size, mr_key);
        let exchanged = self.exchange_mr_info(
            pes,
            Self::exchange_view(&registered, aligned_size),
            mr_key,
            0,
        );
        let (mem, mr, strict_mr, (remote_alloc_infos, _)) = self.agree(registered, exchanged)?;

        let mcast_group = self.alloc_mc_group(pes);

        let alloc = LibfabricAlloc::new(
            self.clone(),
            mem,
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_bases),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_segments),
            mr,
            strict_mr,
            remote_alloc_infos,
            data_size,
            padding,
            self.alloc_manager.clone(),
            mcast_group,
        )
        .map_err(AllocError::FabricAllocationError)?;
        self.alloc_manager.insert(alloc.clone());
        Ok(alloc)
    }

    pub(crate) fn get_alloc_from_start_addr(
        &self,
        addr: CommAllocAddr,
    ) -> AllocResult<LibfabricAlloc> {
        self.alloc_manager.get_alloc_from_start_addr(addr)
    }

    pub(crate) fn clear_allocs(&self) -> Result<(), FabricError> {
        self.alloc_manager.clear();
        Ok(())
    }

    pub(crate) fn barrier(&self) -> Result<(), FabricError> {
        // trace!("Running barrier");
        match &*self.comm_group.barrier_impl.read() {
            BarrierImpl::Uninit => {
                panic!("Barrier is not initialized");
            }
            BarrierImpl::Collective(mcast_group) => {
                let cg = &self.comm_group;
                cg.post_collective(true, || unsafe {
                    libfabric_sys::inlined_fi_barrier(
                        cg.ep,
                        mcast_group.coll_addr,
                        std::ptr::null_mut(),
                    )
                });
                // trace!("Done with barrier");
                Ok(())
            }
            BarrierImpl::Manual(barrier_alloc, barrier_id) => {
                let n = 2usize;
                let pes = (0..self.num_pes).collect::<Vec<_>>();
                let num_pes = pes.len();
                let num_rounds = ((num_pes as f64).log2() / (n as f64).log2()).ceil();
                let my_barrier = barrier_id.fetch_add(1, Ordering::SeqCst);
                for round in 0..num_rounds as usize {
                    for i in 1..=n {
                        let send_pe = (self.my_pe + i * (n + 1).pow(round as u32)) % num_pes;

                        // let dst = barrier_addr + 8 * self.my_pe;
                        unsafe {
                            barrier_alloc.inner_put::<usize>(
                                send_pe,
                                self.my_pe,
                                std::slice::from_ref(&my_barrier),
                                false,
                            );
                        }
                    }

                    // The lock is only held around each progress() call: this waits for other PEs to reach the barrier, and
                    // they may be waiting on something this PE's other threads need the lock for (e.g. an AM response put).
                    for i in 1..=n {
                        let recv_pe = (self.my_pe as i64
                            - i as i64 * (n as i64 + 1).pow(round as u32))
                        .rem_euclid(num_pes as i64);
                        // let barrier_vec = unsafe {
                        //     std::slice::from_raw_parts(barrier_addr as *const usize, num_pes)
                        // };
                        while my_barrier
                            > barrier_alloc.atomic_load_usize(
                                recv_pe as usize,
                                std::sync::atomic::Ordering::SeqCst,
                            )
                        {
                            {
                                let _lock = self.comm_group.lock.lock();
                                self.comm_group.progress();
                            }
                            std::thread::yield_now();
                        }
                    }
                }
                Ok(())
            }
            BarrierImpl::Pmi(pmi) => {
                pmi.barrier(true).expect("PMI Barrier failed");
                Ok(())
            }
        }
    }

    pub(crate) fn local_addr(&self, remote_pe: usize, remote_addr: usize) -> usize {
        self.alloc_manager
            .local_addr(remote_pe, remote_addr)
            .unwrap_or_else(|| {
                panic!(
                    "Local address not found from remote PE {}, remote addr: {:x}",
                    remote_pe, remote_addr
                )
            })
    }

    pub(crate) fn one_sided_alloc_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
        num_bytes: usize,
    ) -> CommAlloc {
        self.alloc_manager.one_sided_alloc_from_remote_pe_and_addr(
            remote_pe,
            remote_addr,
            num_bytes,
        )
    }

    pub(crate) fn local_alloc_and_offset_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
    ) -> Option<(CommAlloc, usize)> {
        self.alloc_manager
            .local_alloc_and_offset_from_remote_pe_and_addr(remote_pe, remote_addr)
    }

    pub(crate) fn remote_addr(&self, pe: usize, local_addr: usize) -> usize {
        self.alloc_manager
            .remote_addr(pe, local_addr)
            .unwrap_or_else(|| panic!("Remote address not found for PE {}", pe))
    }

    /// One-sided operations only (see [`CommGroup::wait_rma`]); does not wait for collectives.
    pub(crate) fn wait_all(&self) {
        self.comm_group.wait_rma();
        self.release_parked();
        self.comm_group.drain_deferred();
    }

    pub(crate) fn thread_wait(&self) {
        self.comm_group.wait_rma();
        self.release_parked();
    }

    /// Everything outstanding: one-sided operations and collectives.
    pub(crate) fn quiesce(&self) {
        self.comm_group.wait_all();
        self.release_parked();
        // LF-COLLDROP1: every collective has completed, so this drops every parked collective buffer (and the
        // `Arc<OptOfi>` they may hold) before a team drop or the backend teardown goes on
        self.comm_group.drain_deferred();
    }

    /// C1: the completion ticket for a blocking collective, when `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT=own`; `None` (the
    /// default, `fence`) keeps the collective on the null context it has always been posted with.
    pub(crate) fn blocking_collective_ticket(&self) -> Option<Arc<Ticket>> {
        crate::env_var::libfabric_collective_wait_own().then(Ticket::new)
    }

    /// C1: the wait of a blocking collective, given the ticket it was posted with (from
    /// [`Self::blocking_collective_ticket`]).
    /// - `None` (default, `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT=fence`): [`Self::quiesce`], which waits for every
    ///   collective issued so far, this one included, and also for every put and get the PE has issued: a blocking
    ///   collective has always also been a fence for earlier one-sided operations on this backend.
    /// - `Some` (`own`): only this collective. Its ticket is completed by `progress()` from the collective's own
    ///   successful CQ entry, so its result buffer is written once this returns. Earlier puts and gets may still be in
    ///   flight; `wait_all` is the documented fence. Progress is made under `try_lock` (another waiter may hold the
    ///   lock), and between tries the thread serves incoming messages or yields, as rofi_c's collective wait does.
    pub(crate) fn wait_blocking_collective(&self, ticket: Option<&Ticket>) {
        let Some(ticket) = ticket else {
            self.quiesce();
            return;
        };
        while !ticket.is_done() {
            // T-10: its CQ error entry was read (and reported) by another thread
            assert!(
                !ticket.is_failed(),
                "[LAMELLAR ERROR] libfabric: a blocking collective completed in error (the error was reported where \
                 its completion was read)"
            );
            if let Some(_lock) = self.comm_group.lock.try_lock() {
                self.comm_group.progress();
            }
            if ticket.is_done() {
                break;
            }
            crate::lamellae::comm::serve_or_yield();
        }
        self.comm_group.drain_deferred();
    }

    /// T-10 / ROFI-B2-LAM1 on libfabric: with `ROFI_WAIT_TIMEOUT_MS` set, install the peer liveness check that
    /// Lamellar's own waits run (`lamellae::comm::PeerWatch`: barriers, active message waits, `block_on`, and on this
    /// backend also the ticket waits of the put/get/atomic futures, their `Drop` included, and the counter and
    /// collective waits). The same opt-in setting and policy as rofi_c, of which this backend is the Rust port; nothing
    /// is installed without it, so nothing changes then. `rt` is the runtime allocation, which every PE registers at
    /// start-up and keeps until shutdown: the check reads one word at its start from every other PE, into a slot of this
    /// PE's own copy ([`Self::probe_peers`]).
    pub(crate) fn install_peer_check(self: &Arc<Self>, rt: &LibfabricAlloc) {
        let Some(ms) = crate::lamellae::comm::rofi_wait_timeout_ms() else {
            return;
        };
        if self.num_pes < 2 {
            return;
        }
        let Some(dst) = self.runtime_allocs.read().first().and_then(|(_, pool)| {
            pool.try_malloc(
                std::mem::size_of::<u64>() * self.num_pes,
                std::mem::align_of::<u64>(),
            )
        }) else {
            eprintln!(
                "[LAMELLAR WARNING] ROFI_WAIT_TIMEOUT_MS is set, but there is no room for the libfabric peer check: \
                 Lamellar's own waits will not detect a failed peer"
            );
            return;
        };
        let targets = (0..self.num_pes)
            .filter(|&pe| pe != self.my_pe)
            .filter_map(|pe| {
                let info = rt.remote_allocs.get(&pe)?;
                Some((pe, info.rma_base() as u64, info.key()))
            })
            .collect();
        let probe = PeerProbe {
            dst,
            desc: rt.local_desc(dst) as usize,
            targets,
        };
        let deadline = std::time::Duration::from_millis(ms);
        let ofi = Arc::downgrade(self);
        crate::lamellae::comm::install_peer_check(
            deadline,
            format!("ROFI_WAIT_TIMEOUT_MS={ms}"),
            self.my_pe,
            Box::new(move || match ofi.upgrade() {
                Some(ofi) => ofi.probe_peers(&probe, deadline),
                None => Ok(()),
            }),
        );
    }

    /// The liveness check of [`Self::install_peer_check`]: one 8-byte `fi_readmsg` from every other PE, all posted at
    /// once, then progressed until all are done. A live peer's NIC answers at once whatever the peer is doing; a dead
    /// peer's get cannot be posted, fails, or does not complete within `deadline` (counted from the first post), and
    /// that peer is named in the error. A get that did not
    /// complete may still write its slot later; the slots are never freed or read, so that is harmless.
    fn probe_peers(
        &self,
        probe: &PeerProbe,
        deadline: std::time::Duration,
    ) -> Result<(), (usize, String)> {
        let cg = &self.comm_group;
        let t0 = std::time::Instant::now();
        let mut tickets = Vec::with_capacity(probe.targets.len());
        for &(pe, addr, key) in &probe.targets {
            let ticket = Ticket::new();
            let ctx = TicketCtx::leak(ticket.clone());
            let iov = libfabric_sys::iovec {
                iov_base: (probe.dst + std::mem::size_of::<u64>() * pe) as *mut std::ffi::c_void,
                iov_len: std::mem::size_of::<u64>(),
            };
            let rma_iov = libfabric_sys::fi_rma_iov {
                addr,
                len: std::mem::size_of::<u64>(),
                key,
            };
            let mut desc = probe.desc as *mut std::ffi::c_void;
            let msg = libfabric_sys::fi_msg_rma {
                msg_iov: &raw const iov,
                desc: &raw mut desc,
                iov_count: 1,
                addr: cg.mapped_addresses[pe],
                rma_iov: &raw const rma_iov,
                rma_iov_count: 1,
                context: ctx,
                data: 0,
            };
            // Counted like any read (`post_ticketed`), but posted by this loop, which gives up at the deadline: rxm
            // returns EAGAIN for good when the target has died (it keeps trying to reconnect). An op that was never
            // posted gives its count and context back.
            cg.get_cnt.fetch_add(1, Ordering::SeqCst);
            loop {
                // SAFETY: `msg` and what it points to live across the call; the destination slot is this PE's
                // registered runtime memory (`desc`), reserved for the check and never freed, and the source is the
                // start of the peer's runtime allocation, registered on every PE until shutdown.
                let ret = unsafe {
                    fab(|| {
                        libfabric_sys::inlined_fi_readmsg(
                            cg.ep,
                            &raw const msg,
                            libfabric_sys::FI_COMPLETION as u64,
                        )
                    })
                };
                if ret >= 0 {
                    break;
                }
                let detail = if ret != -(libfabric_sys::FI_EAGAIN as isize) {
                    format!("posting its probe get failed ({ret})")
                } else if t0.elapsed() >= deadline {
                    format!(
                        "its probe get could not be posted within {} ms (EAGAIN)",
                        deadline.as_millis()
                    )
                } else {
                    if let Some(_lock) = cg.lock.try_lock() {
                        let _ = cg.try_progress();
                    }
                    std::thread::yield_now();
                    continue;
                };
                cg.get_cnt.fetch_sub(1, Ordering::SeqCst);
                // SAFETY: the op was not posted, so the provider never saw `ctx`; reclaimed once, here.
                drop(unsafe { TicketCtx::reclaim(ctx) });
                return Err((pe, detail));
            }
            tickets.push((pe, ticket));
        }
        loop {
            let mut cq_err = None;
            if let Some(_lock) = cg.lock.try_lock()
                && let Err(msg) = cg.try_progress()
            {
                cq_err = Some(msg);
            }
            if let Some((pe, _)) = tickets.iter().find(|(_, t)| t.is_failed()) {
                return Err((*pe, "its probe get completed in error".into()));
            }
            let pending = tickets
                .iter()
                .find(|(_, t)| !t.is_done())
                .map(|(pe, _)| *pe);
            if let Some(msg) = cq_err {
                return Err((
                    pending.unwrap_or(probe.targets[0].0),
                    format!("a CQ error was read during the check: {msg}"),
                ));
            }
            match pending {
                None => return Ok(()),
                Some(pe) if t0.elapsed() >= deadline => {
                    return Err((
                        pe,
                        format!(
                            "its probe get did not complete within {} ms",
                            deadline.as_millis()
                        ),
                    ));
                }
                Some(_) => std::thread::yield_now(),
            }
        }
    }

    pub(crate) fn poll_wait_for_collectives(&self) -> Poll<()> {
        let ready = self.comm_group.poll_wait_for_collectives();
        // LF-COLLDROP1: the CQ lock taken in there has been released
        self.comm_group.drain_deferred();
        ready
    }

    pub(crate) fn progress_all(&self) {
        let _lock = self.comm_group.lock.lock();
        self.comm_group.progress()
    }

    /// Whether a collective (counted by the older issued/completed scheme, not by tickets) is in flight.
    pub(crate) fn collective_in_flight(&self) -> bool {
        self.comm_group.coll_cnt_issued.load(Ordering::Relaxed)
            != self.comm_group.coll_cnt_completed.load(Ordering::Relaxed)
    }

    pub(crate) fn thread_progress(&self) {
        let _lock = self.comm_group.lock.lock();
        self.comm_group.progress()
    }

    /// LF-GET-SMALL1: the background CQ read of the command queue's receive loop (`background_flush`), for when no
    /// collective is in flight. Every `fi_cq_read` runs rxm's endpoint progress under the rxm endpoint mutex, which
    /// every post (`fi_readmsg`, `fi_writemsg`, ...) also takes; a receive loop that reads the CQ on every pass while
    /// another thread posts a burst of operations makes the two contend for that mutex, and each contended
    /// lock/unlock is a futex system call (eu-stack: 37% of an issuing thread's time in `rxm_ep_rma_common`'s
    /// lock/unlock at 8 B, window 32). So this pass skips the read until [`BG_QUIET_PASSES`] passes in a row have
    /// seen no new operation of this PE, at most [`bg_defer_max`] passes in a row, and never waits for the CQ lock (a
    /// thread holding it is progressing already). The issuer's own waits (`wait_tickets`, counter waits, EAGAIN
    /// retries) still read the CQ themselves.
    pub(crate) fn background_progress(&self) {
        let cg = &self.comm_group;
        let max = bg_defer_max();
        if max > 0 {
            let issued = cg
                .put_cnt
                .load(Ordering::Relaxed)
                .wrapping_add(cg.get_cnt.load(Ordering::Relaxed));
            // passes in a row that saw no new operation (a pass can be shorter than the gap between two posts of a
            // burst, so one unchanged sample does not mean the burst is over)
            let quiet = if cg.bg_seen_issued.swap(issued, Ordering::Relaxed) != issued {
                cg.bg_quiet.store(0, Ordering::Relaxed);
                0
            } else {
                let q = (cg.bg_quiet.load(Ordering::Relaxed) + 1).min(BG_QUIET_PASSES);
                cg.bg_quiet.store(q, Ordering::Relaxed);
                q
            };
            if quiet < BG_QUIET_PASSES && cg.bg_skips.fetch_add(1, Ordering::Relaxed) < max {
                return;
            }
            cg.bg_skips.store(0, Ordering::Relaxed);
            if let Some(_lock) = cg.lock.try_lock() {
                cg.progress();
            }
        } else {
            self.thread_progress();
        }
    }

    /// Raw PMIx_Fence teardown sync + fid closes. Runs exactly once regardless
    /// of caller (guarded by `teardown_done`). Called explicitly from
    /// LibfabricComm::drop once it has confirmed it holds the last
    /// Arc<OptOfi> reference -- that guarantees this runs on the same thread as
    /// comm's own drop (empirically always the process main thread) rather than
    /// leaving it to whichever thread happens to release the final Arc clone.
    /// libpmix's PMIx_Fence is not safe to call from an arbitrary thread:
    /// measured ~90% hang rate when a non-main thread runs it, vs 0% on main.
    /// Drop::drop below also calls this, as a fallback for any path that drops
    /// the last Arc<OptOfi> without going through comm.rs's explicit call.
    /// LF-TEARDOWN1: from now on, memory of allocations dropped before `final_teardown` is released after the domain
    /// close (see `keep_mem_for_teardown`).
    pub(crate) fn begin_teardown(&self) {
        self.keep_mem_for_teardown.store(true, Ordering::SeqCst);
    }

    pub(crate) fn final_teardown(&self) {
        if self.teardown_done.swap(true, Ordering::SeqCst) {
            return;
        }
        trace!(target: "drop", "tearing down libfabric-sys OptOfi");
        lf_diag::report(self.my_pe);
        // Drain first (local, no cross-rank dependency).
        self.comm_group.wait_all();

        // Any collective barrier group must be closed while the endpoint and AV
        // are still alive. Normally LibfabricComm::drop has already cleared it.
        *self.comm_group.barrier_impl.write() = BarrierImpl::Uninit;

        // Final cross-rank sync point, required here (not optional): the fid closes
        // below are destructive at the verbs/RC level (closing ep/domain/fabric tears
        // down the QP), and a peer that hasn't yet reached its own close sequence can
        // hang inside its own fi_close(ep) waiting on a disconnect handshake against a
        // QP/domain we've already destroyed. Confirmed live: one rank reached "all
        // fids closed" while its peer hung forever on the very first fi_close(ep)
        // call. The mutual hardware barrier in LibfabricComm::drop happens
        // *before* this and does not cover this window -- clear_barrier/clear_allocs
        // and the Arc<OptOfi> refcount drop to 0 in between are both local-only and
        // can run at very different speeds per rank, so ranks arrive here far apart
        // in time.
        //
        // libpmix's PMIx_Fence is NOT safe to call from an arbitrary thread: measured
        // ~90% hang rate when the thread that drops the last Arc<OptOfi> (and thus
        // runs this fence) is not the process main thread, vs 0% when it is. A stray
        // extra Arc<OptOfi> clone (source not fully identified, but confirmed real --
        // strong_count sometimes reads 2 rather than 1 right before
        // LibfabricComm's own drop releases its clone) can let a background
        // thread be the one to actually trigger this drop instead of main. The fix
        // is upstream in LibfabricComm::drop (comm.rs): it busy-waits for
        // strong_count==1 before its own clone drops, guaranteeing whichever thread
        // runs comm's drop is also the one that drives this fence to 0 refs.
        self._my_pmi
            .barrier(false)
            .expect("PMI barrier failed during final OFI teardown sync");

        unsafe {
            close_fid("endpoint", &raw mut (*self.comm_group.ep).fid);
            close_fid("write counter", &raw mut (*self.comm_group.put_cntr).fid);
            close_fid("read counter", &raw mut (*self.comm_group.get_cntr).fid);
            close_fid("completion queue", &raw mut (*self.comm_group.cq).fid);
            close_fid("event queue", &raw mut (*self.comm_group.eq).fid);
            close_fid("address vector", &raw mut (*self.comm_group.av).fid);
            close_fid("domain", &raw mut (*self.domain).fid);
            close_fid("fabric", &raw mut (*self.fabric).fid);
            libfabric_sys::fi_freeinfo(self.comm_group.info_entry);
        }
        // LF-TEARDOWN1: no registration is left (the domain is closed), so the parked memory can go now
        drop(std::mem::take(&mut *self.teardown_mem.lock()));
        trace!(target: "drop", "end teardown libfabric-sys OptOfi");
    }
}

impl Drop for OptOfi {
    fn drop(&mut self) {
        self.final_teardown();
    }
}

fn atomic_op_to_fi_atomic_op<T: 'static>(op: &AtomicOp<T>) -> u32 {
    match op {
        AtomicOp::Min(_) | AtomicOp::FetchMin(_) => libfabric_sys::fi_op_FI_MIN,
        AtomicOp::Max(_) | AtomicOp::FetchMax(_) => libfabric_sys::fi_op_FI_MAX,
        AtomicOp::Sum(_) | AtomicOp::FetchSum(_) => libfabric_sys::fi_op_FI_SUM,
        AtomicOp::Sub(_) | AtomicOp::FetchSub(_) => libfabric_sys::fi_op_FI_SUM, // Sub can be implemented as Add with negative value
        AtomicOp::Prod(_) | AtomicOp::FetchProd(_) => libfabric_sys::fi_op_FI_PROD,
        AtomicOp::BitOr(_) | AtomicOp::FetchBitOr(_) => libfabric_sys::fi_op_FI_BOR,
        AtomicOp::BitXor(_) | AtomicOp::FetchBitXor(_) => libfabric_sys::fi_op_FI_BXOR,
        AtomicOp::BitAnd(_) | AtomicOp::FetchBitAnd(_) => libfabric_sys::fi_op_FI_BAND,
        AtomicOp::Read(_) => libfabric_sys::fi_op_FI_ATOMIC_READ,
        AtomicOp::Write(_) => libfabric_sys::fi_op_FI_ATOMIC_WRITE,
        AtomicOp::Cas => libfabric_sys::fi_op_FI_CSWAP,
    }
}

fn rust_type_to_fi_type<T: 'static>() -> Option<u32> {
    let tid = std::any::TypeId::of::<T>();
    if tid == std::any::TypeId::of::<u8>() {
        Some(libfabric_sys::fi_datatype_FI_UINT8)
    } else if tid == std::any::TypeId::of::<u16>() {
        Some(libfabric_sys::fi_datatype_FI_UINT16)
    } else if tid == std::any::TypeId::of::<u32>() {
        Some(libfabric_sys::fi_datatype_FI_UINT32)
    } else if tid == std::any::TypeId::of::<u64>() {
        Some(libfabric_sys::fi_datatype_FI_UINT64)
    } else if tid == std::any::TypeId::of::<usize>() {
        #[cfg(target_pointer_width = "64")]
        {
            Some(libfabric_sys::fi_datatype_FI_UINT64)
        }
        #[cfg(target_pointer_width = "32")]
        {
            Some(libfabric_sys::fi_datatype_FI_UINT32)
        }
    } else if tid == std::any::TypeId::of::<u128>() {
        Some(libfabric_sys::fi_datatype_FI_UINT128)
    } else if tid == std::any::TypeId::of::<i8>() {
        Some(libfabric_sys::fi_datatype_FI_INT8)
    } else if tid == std::any::TypeId::of::<i16>() {
        Some(libfabric_sys::fi_datatype_FI_INT16)
    } else if tid == std::any::TypeId::of::<i32>() {
        Some(libfabric_sys::fi_datatype_FI_INT32)
    } else if tid == std::any::TypeId::of::<i64>() {
        Some(libfabric_sys::fi_datatype_FI_INT64)
    } else if tid == std::any::TypeId::of::<isize>() {
        #[cfg(target_pointer_width = "64")]
        {
            Some(libfabric_sys::fi_datatype_FI_INT64)
        }
        #[cfg(target_pointer_width = "32")]
        {
            Some(libfabric_sys::fi_datatype_FI_INT32)
        }
    } else if tid == std::any::TypeId::of::<i128>() {
        Some(libfabric_sys::fi_datatype_FI_INT128)
    } else if tid == std::any::TypeId::of::<f32>() {
        Some(libfabric_sys::fi_datatype_FI_FLOAT)
    } else if tid == std::any::TypeId::of::<f64>() {
        Some(libfabric_sys::fi_datatype_FI_DOUBLE)
    } else {
        None
    }
}

pub(crate) struct AllocInfoManager {
    pub(crate) mr_info_table: Arc<RwLock<Vec<LibfabricAlloc>>>,
    mr_next_key: AtomicUsize,
    page_size: usize,
}

impl AllocInfoManager {
    pub(crate) fn new() -> Self {
        Self {
            mr_info_table: Arc::new(RwLock::new(Vec::new())),
            mr_next_key: AtomicUsize::new(0),
            page_size: page_size::get(),
        }
    }

    pub(crate) fn insert(&self, alloc: LibfabricAlloc) {
        self.mr_info_table.write().push(alloc);
    }

    pub(crate) fn clear(&self) {
        let mut table = self.mr_info_table.write();
        let allocs = table.drain(..).collect::<Vec<_>>();
        drop(table); // we do this because when the allocs are dropped, they may call back into the AllocInfoManager to remove themselves thus deadlocking
        for alloc in allocs {
            trace!(target: "libfabric-sys", "Clearing alloc: {:?}", alloc);
        }
    }

    pub(crate) fn remove_from_alloc(&self, mem_addr: &LibfabricAlloc) {
        let mut table = self.mr_info_table.write();
        if !table.is_empty() {
            let idx = table
                .iter()
                .position(|e| e.mem.as_ptr() == mem_addr.mem.as_ptr())
                .expect("Error! Invalid memory address");
            table.remove(idx);
        }
    }

    /// LF-LLGB1: the MR descriptor of the live allocation whose data range contains the local address `addr`.
    pub(crate) fn local_desc_for(&self, addr: usize) -> Option<*mut std::ffi::c_void> {
        let table = self.mr_info_table.read();
        table
            .iter()
            .find(|e| addr >= e.start() && addr < e.start() + e.num_bytes())
            .map(|e| e.mr_desc)
    }

    pub(crate) fn get_alloc_from_start_addr(
        &self,
        mem_addr: CommAllocAddr,
    ) -> AllocResult<LibfabricAlloc> {
        let table = self.mr_info_table.read();
        table
            .iter()
            .find(|e| e.start() == mem_addr.0)
            .cloned()
            .ok_or(AllocError::LocalNotFound(mem_addr))
    }

    pub(crate) fn local_addr(&self, remote_pe: usize, remote_addr: usize) -> Option<usize> {
        let table = self.mr_info_table.read();
        let alloc_info = table
            .iter()
            .find(|x| x.remote_contains(&remote_pe, &remote_addr))?;
        let remote_alloc_info = alloc_info.remote_allocs.get(&remote_pe)?;
        let remote_offset = remote_addr - remote_alloc_info.mem_address as usize;
        Some(alloc_info.start() + remote_offset)
    }

    pub(crate) fn one_sided_alloc_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
        num_bytes: usize,
    ) -> CommAlloc {
        trace!(target: "libfabric-sys",
            "looking for remote_addr: {:x} on pe {:x}",
            remote_pe,
            remote_addr
        );
        let table = self.mr_info_table.read();
        let alloc_info = table
            .iter()
            .find(|x| x.remote_contains(&remote_pe, &remote_addr))
            .expect("Remote address not found in any allocation");
        let remote_alloc_info = alloc_info
            .remote_allocs
            .get(&remote_pe)
            .expect("Remote PE not part of the allocation");
        let remote_offset = remote_addr - remote_alloc_info.mem_address as usize;
        let alloc = alloc_info
            .sub_alloc(remote_offset, num_bytes)
            .expect("Failed to create one-sided allocation from remote PE and address");
        OneSidedLibfabricAlloc { alloc, remote_pe }.into()
    }

    pub(crate) fn local_alloc_and_offset_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
    ) -> Option<(CommAlloc, usize)> {
        trace!(
            target: "libfabric-sys",
            "looking for remote_addr: {:x} on pr {:x}",
            remote_pe,
            remote_addr
        );
        let table = self.mr_info_table.read();
        let alloc_info = table
            .iter()
            .find(|x| x.remote_contains(&remote_pe, &remote_addr))?;
        let remote_alloc_info = alloc_info.remote_allocs.get(&remote_pe)?;
        let remote_offset = remote_addr - remote_alloc_info.mem_address as usize;
        Some((alloc_info.clone().into(), remote_offset))
    }

    pub(crate) fn remote_addr(&self, remote_pe: usize, local_addr: usize) -> Option<usize> {
        let table = self.mr_info_table.read();
        if let Some(alloc_info) = table.iter().find(|x| x.contains(&local_addr)) {
            if let Some(remote_alloc_info) = alloc_info.remote_allocs.get(&remote_pe) {
                let local_offset = local_addr - alloc_info.start();
                Some(unsafe { remote_alloc_info.mem_address.add(local_offset) as usize })
            } else {
                None
            }
        } else {
            None
        }
    }

    pub(crate) fn page_size(&self) -> usize {
        self.page_size
    }

    pub(crate) fn next_key(&self) -> usize {
        self.mr_next_key.fetch_add(1, Ordering::SeqCst)
    }
}

#[derive(Clone)]
enum AllocTable {
    Fabric(Arc<AllocInfoManager>),
    Runtime(BTreeAlloc, usize, Arc<AllocInfoManager>), //the usize is the offset of the rt_alloc so that we can free it properly if a sub_alloc is the last reference
}

pub(crate) trait MemoryRange {
    fn bounds(&self, len: usize) -> (usize, usize);
}

impl MemoryRange for Range<usize> {
    fn bounds(&self, _len: usize) -> (usize, usize) {
        (self.start, self.end)
    }
}

impl MemoryRange for RangeFrom<usize> {
    fn bounds(&self, len: usize) -> (usize, usize) {
        (self.start, len)
    }
}

impl MemoryRange for RangeFull {
    fn bounds(&self, len: usize) -> (usize, usize) {
        (0, len)
    }
}

impl MemoryRange for RangeTo<usize> {
    fn bounds(&self, _len: usize) -> (usize, usize) {
        (0, self.end)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RemoteMemAddressInfo {
    /// The remote PE's virtual address of this (sub-)region.
    mem_address: *const u8,
    /// The remote PE's virtual address of the start of the registered memory region this one lies in (kept through
    /// `sub_region`).
    mr_base: *const u8,
    /// `OptOfi::virt_addr`: RMA names `mem_address` itself, else the offset `mem_address - mr_base`.
    virt_addr: bool,
    len: usize,
    key: u64,
    /// LFBW-RO2: the key flag writes use: the region's strict-order alias (`OptOfi::reg_mr`), else `key`.
    strict_key: u64,
}

impl RemoteMemAddressInfo {
    pub(crate) fn mem_address(&self) -> *const u8 {
        self.mem_address
    }

    /// The target address an RMA or atomic on the start of this region passes to libfabric (add the byte offset into
    /// the region to it). With FI_MR_VIRT_ADDR (verbs) that is the remote virtual address, `mem_address`, as always.
    /// Without it (CXI; the R5/R6 fixes of C ROFI) the provider expects the offset from the start of the registered
    /// region, which is the same on every PE only as an offset: so `mem_address - mr_base`, never a local address.
    /// Not dereferenced locally.
    pub(crate) fn rma_base(&self) -> *const u8 {
        if self.virt_addr {
            self.mem_address
        } else {
            (self.mem_address as usize - self.mr_base as usize) as *const u8
        }
    }

    pub(crate) fn key(&self) -> u64 {
        self.key
    }

    /// The key for flag writes (`CommAllocRdma::put_flag_unmanaged`), see `strict_key`.
    pub(crate) fn strict_key(&self) -> u64 {
        self.strict_key
    }

    pub(crate) fn contains(&self, addr: &usize) -> bool {
        let start = self.mem_address as usize;
        let end = start + self.len;
        *addr >= start && *addr < end
    }
}

/// AM-LAT-LF1: the remote regions of an allocation, one per PE it spans. Every sub- and runtime allocation of it shares
/// the one table (an `Arc`) and records only its window into the regions (`offset`, `len`), as `UcxAlloc` does with its
/// `key_offset`. It used to copy the table with every entry shifted: a `HashMap` of one entry per PE, rebuilt (hashing
/// every key) for every runtime allocation and copied on every clone, that is several times for each active message, so
/// a cost per message that grew with the number of PEs (about 1 us per PE per round trip at 32 PEs).
#[derive(Clone)]
pub(crate) struct RemoteTable {
    /// The regions as exchanged, and the shortest of their lengths.
    infos: Arc<(HashMap<usize, RemoteMemAddressInfo>, usize)>,
    /// Bytes from the start of every region to this window.
    offset: usize,
    /// The window's length; `None` for the whole regions (each entry's own length, as exchanged).
    len: Option<usize>,
}

impl RemoteTable {
    // The entries hold remote addresses (raw pointers, never dereferenced locally), so the table is not `Send`/`Sync`
    // by itself; it is only shared through `LibfabricAlloc`, which is `Send` and `Sync` (see its `unsafe impl`s), as
    // the per-allocation `HashMap` it replaces was.
    #[allow(clippy::arc_with_non_send_sync)]
    fn new(infos: HashMap<usize, RemoteMemAddressInfo>) -> Self {
        let min_len = infos.values().map(|info| info.len).min().unwrap_or(0);
        Self {
            infos: Arc::new((infos, min_len)),
            offset: 0,
            len: None,
        }
    }

    fn window(&self, info: &RemoteMemAddressInfo) -> RemoteMemAddressInfo {
        match self.len {
            None => *info,
            Some(len) => RemoteMemAddressInfo {
                // SAFETY: only an address in the peer's registered region, never dereferenced locally; `sub_region`
                // checked that the window lies inside every region.
                mem_address: unsafe { info.mem_address.add(self.offset) },
                len,
                ..*info
            },
        }
    }

    /// `pe`'s region, narrowed to this window.
    pub(crate) fn get(&self, pe: &usize) -> Option<RemoteMemAddressInfo> {
        self.infos.0.get(pe).map(|info| self.window(info))
    }

    pub(crate) fn len(&self) -> usize {
        self.infos.0.len()
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &usize> {
        self.infos.0.keys()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&usize, RemoteMemAddressInfo)> {
        self.infos
            .0
            .iter()
            .map(|(pe, info)| (pe, self.window(info)))
    }

    /// The sub-region `range` of every region at once. The bounds and checks are those each entry's own sub-region
    /// made before, made once against the window's length (for the whole regions, the shortest one, which fails exactly
    /// when one of the regions would).
    ///
    /// # Safety
    /// The window is an address range in the peers' regions, never dereferenced locally.
    pub(crate) unsafe fn sub_region(&self, range: impl MemoryRange) -> Self {
        let cur_len = self.len.unwrap_or(self.infos.1);
        let (start, end) = range.bounds(cur_len);
        // We can create a zero-length sub-region.
        assert!(
            start <= end,
            "Invalid range for remote memory sub-region: start: {}, end: {}",
            start,
            end
        );
        // We can create a zero-length sub-region.
        assert!(
            start <= cur_len,
            "Out of bounds access to remote memory sub-region start:{}  len: {}",
            start,
            cur_len
        );
        assert!(
            end - 1 < cur_len,
            "Out of bounds access to remote memory sub-region start:{}  len: {}",
            start,
            cur_len
        );
        Self {
            infos: self.infos.clone(),
            offset: self.offset + start,
            len: Some(end - start),
        }
    }
}

pub(crate) struct LibfabricAlloc {
    pub(crate) ofi: Arc<OptOfi>,
    mem: LibfabricMem,
    #[cfg(feature = "enable-on-node-shmem")]
    same_node_bases: Arc<Vec<Option<usize>>>,
    /// AM-LAT-LF1: added to every `same_node_bases` entry (a sub-allocation shares its parent's table, see `RemoteTable`).
    #[cfg(feature = "enable-on-node-shmem")]
    node_base_offset: usize,
    #[cfg(feature = "enable-on-node-shmem")]
    same_node_segments: Arc<Vec<Option<Arc<ShmemSegment>>>>,
    mr: *mut libfabric_sys::fid_mr,
    /// LFBW-RO2: the strict-order alias of `mr` (`OptOfi::reg_mr`), or null; closed with `mr`.
    strict_mr: *mut libfabric_sys::fid_mr,
    mr_desc: *mut std::ffi::c_void,
    range: std::ops::Range<usize>,
    remote_allocs: RemoteTable,
    fabric_ref_cnt_offset: usize,
    rt_ref_cnt_offset: usize,
    id: usize,
    alloc_table: AllocTable,
    mcast_group: Option<Arc<RawMcGroup>>,
    pub(crate) print: bool,
}

unsafe impl Send for LibfabricAlloc {}
unsafe impl Sync for LibfabricAlloc {}

impl std::fmt::Debug for LibfabricAlloc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let fabric_ref_count = unsafe {
            AtomicUsize::from_ptr(
                self.mem
                    .ref_cnt_ptr(self.fabric_ref_cnt_offset, 0)
                    .cast_mut()
                    .cast::<usize>(),
            )
            .load(Ordering::SeqCst)
        };

        let mut temp = f.debug_struct("LibfabricAlloc");
        temp.field("id", &self.id);
        temp.field(
            "addr",
            &format_args!("{:x} - {:x}", self.range.start, self.range.end),
        )
        .field(
            "mem",
            &format_args!("{:?}-{:?}", self.mem.as_ptr(), unsafe {
                self.mem.as_ptr().add(self.mem.len())
            }),
        )
        .field("data_num_bytes", &self.num_bytes())
        .field("my_pe", &self.ofi.my_pe)
        .field("num_pes", &self.ofi.num_pes)
        .field(
            "fabric_ref_cnt_offset",
            &format_args!(
                "{} ({:?}): {}",
                self.fabric_ref_cnt_offset,
                self.mem
                    .ref_cnt_ptr(self.fabric_ref_cnt_offset, 0)
                    .cast::<AtomicUsize>(),
                fabric_ref_count
            ),
        );
        if let AllocTable::Runtime(_, _, _) = &self.alloc_table {
            let rt_ref_count = unsafe {
                AtomicUsize::from_ptr(
                    self.mem
                        .ref_cnt_ptr(self.rt_ref_cnt_offset, 1)
                        .cast_mut()
                        .cast::<usize>(),
                )
                .load(Ordering::SeqCst)
            };
            let padding = decode_padding(rt_ref_count);
            let rt_ref_count = decode_ref_count(rt_ref_count);
            temp.field(
                "rt_ref_cnt_offset",
                &format_args!(
                    "{} ({:?}): {}, {}",
                    self.rt_ref_cnt_offset,
                    self.mem
                        .ref_cnt_ptr(self.rt_ref_cnt_offset, 1)
                        .cast::<AtomicUsize>(),
                    rt_ref_count,
                    padding,
                ),
            );
        }
        temp.finish()
    }
}

impl Clone for LibfabricAlloc {
    fn clone(&self) -> Self {
        self.increment_fabric_ref_count();
        if let AllocTable::Runtime(_, _, _) = &self.alloc_table {
            self.increment_rt_ref_count();
        }
        get_ref_count(unsafe {
            AtomicUsize::from_ptr(
                self.mem
                    .ref_cnt_ptr(self.fabric_ref_cnt_offset, 0)
                    .cast_mut()
                    .cast::<usize>(),
            )
        });
        trace!(target: "libfabric-sys", "Cloned LibfabricAlloc: {:?}", self);
        Self {
            ofi: self.ofi.clone(),
            mem: self.mem.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.same_node_bases.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            node_base_offset: self.node_base_offset,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            mr: self.mr,
            strict_mr: self.strict_mr,
            mr_desc: unsafe { libfabric_sys::inlined_fi_mr_desc(self.mr) },
            range: self.range.clone(),
            remote_allocs: self.remote_allocs.clone(),
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: self.rt_ref_cnt_offset,
            id: self.id,
            alloc_table: self.alloc_table.clone(),
            mcast_group: self.mcast_group.clone(),
            print: self.print,
        }
    }
}

impl From<LibfabricAlloc> for CommAlloc {
    fn from(alloc: LibfabricAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::LibfabricAlloc(alloc)),
        }
    }
}

static ALLOC_ID: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "enable-on-node-shmem")]
static LIBFABRIC_SYS_SHMEM_ALLOC_ID: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "enable-on-node-shmem")]
fn build_same_node_segments(
    pes: &[usize],
    same_node_pes: &[bool],
    job_id: usize,
    size: usize,
    align: usize,
    alloc_id: usize,
    my_pe: usize,
) -> (Vec<Option<usize>>, Vec<Option<Arc<ShmemSegment>>>) {
    let mut bases = vec![None; same_node_pes.len()];
    let mut segments = vec![None; same_node_pes.len()];

    for pe in pes {
        if !same_node_pes.get(*pe).copied().unwrap_or(false) || *pe == my_pe {
            continue;
        }
        let shmem_id = format!("libfabric_basic_alloc_{}_pe_{}", alloc_id, pe);
        let segment = attach_shmem_segment(job_id, size, align, &shmem_id, alloc_id, false);
        bases[*pe] = Some(segment.base_ptr() as usize);
        segments[*pe] = Some(Arc::new(segment));
    }

    (bases, segments)
}

impl LibfabricAlloc {
    fn new(
        ofi: Arc<OptOfi>,
        mem: LibfabricMem,
        #[cfg(feature = "enable-on-node-shmem")] same_node_bases: Arc<Vec<Option<usize>>>,
        #[cfg(feature = "enable-on-node-shmem")] same_node_segments: Arc<
            Vec<Option<Arc<ShmemSegment>>>,
        >,
        mr: *mut libfabric_sys::fid_mr,
        strict_mr: *mut libfabric_sys::fid_mr,
        remote_allocs: HashMap<usize, RemoteMemAddressInfo>,
        num_bytes: usize,
        padding: usize,
        alloc_table: Arc<AllocInfoManager>,
        mcast_group: Option<Arc<RawMcGroup>>,
    ) -> Result<Self, i32> {
        let start = mem.as_ptr() as usize;
        let end = start + num_bytes;
        let id = ALLOC_ID.fetch_add(1, Ordering::SeqCst);
        let ref_cnt_offset = num_bytes + padding;
        let fabric_ref_cnt_offset = num_bytes + padding;
        let encoded = encode_ref_count_and_padding(1, padding);

        let alloc = Self {
            ofi: ofi.clone(),
            mem: mem.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases,
            #[cfg(feature = "enable-on-node-shmem")]
            node_base_offset: 0,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments,
            mr,
            strict_mr,
            mr_desc: unsafe { libfabric_sys::inlined_fi_mr_desc(mr) },
            range: std::ops::Range { start, end },
            remote_allocs: RemoteTable::new(remote_allocs),
            fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset,
            id,
            alloc_table: AllocTable::Fabric(alloc_table),
            mcast_group,
            print: false,
        };

        unsafe {
            AtomicUsize::from_ptr(
                alloc
                    .mem
                    .ref_cnt_ptr(alloc.fabric_ref_cnt_offset, 0)
                    .cast_mut()
                    .cast::<usize>(),
            )
            .store(encoded, Ordering::SeqCst);
        }
        debug!(target: "libfabric-sys", "Created Libfabric allocation: {:?}", alloc);

        Ok(alloc)
    }

    pub(crate) fn num_pes(&self) -> usize {
        self.remote_allocs.len()
    }

    /// The world PEs the allocation spans, in order (`remote_allocs` is keyed by them: all PEs for a world allocation, the
    /// members for a sub-team's). `0..num_pes()` is only those PEs for a world allocation.
    pub(crate) fn all_pes(&self) -> Vec<usize> {
        let mut pes: Vec<usize> = self.remote_allocs.keys().copied().collect();
        pes.sort_unstable();
        pes
    }

    /// This PE's team PE (its position in `all_pes`; team PEs follow ascending world PE order). libfabric's
    /// collective provider takes a collective's root as this team PE, which equals the fabric address of the PE only in the world group.
    pub(crate) fn team_pe(&self) -> usize {
        self.all_pes()
            .iter()
            .position(|pe| *pe == self.ofi.my_pe)
            .expect("this PE is in the allocation")
    }

    // we call this function to create a sub-allocation that is tracked as part of a runtime allocation
    // 'len' should already contain the approriate padding and space for the ref count
    pub(crate) fn rt_alloc(
        &self,
        alloc_table: BTreeAlloc,
        offset: usize,
        padding: usize,
        len: usize, //data size + padding + ref count size
    ) -> AllocResult<Self> {
        if offset + len > self.num_bytes() {
            return Err(AllocError::InvalidSubAlloc(offset, len));
        }
        let data_bytes = len - padding - std::mem::size_of::<AtomicUsize>();
        // SAFETY: only addresses in the peers' registered regions, never dereferenced locally; bounds checked inside.
        let remote_allocs = unsafe { self.remote_allocs.sub_region(offset..offset + len) };
        let id = ALLOC_ID.fetch_add(1, Ordering::SeqCst);
        self.increment_fabric_ref_count();
        let ref_cnt_offset = offset + data_bytes + padding;
        let encoded = encode_ref_count_and_padding(1, padding);

        let alloc_manager = match &self.alloc_table {
            AllocTable::Fabric(alloc_manager) => alloc_manager.clone(),
            AllocTable::Runtime(_, _, alloc_manager) => alloc_manager.clone(),
        };

        let alloc = Self {
            ofi: self.ofi.clone(),
            mem: self.mem.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.same_node_bases.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            node_base_offset: self.node_base_offset + offset,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            mr: self.mr,
            strict_mr: self.strict_mr,
            mr_desc: unsafe { libfabric_sys::inlined_fi_mr_desc(self.mr) },
            range: self.range.start + offset..self.range.start + offset + data_bytes,
            remote_allocs,
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset,
            id,
            alloc_table: AllocTable::Runtime(alloc_table, self.range.start + offset, alloc_manager),
            mcast_group: self.mcast_group.clone(),
            print: self.print,
        };

        unsafe {
            AtomicUsize::from_ptr(
                alloc
                    .mem
                    .ref_cnt_ptr(alloc.rt_ref_cnt_offset, 1)
                    .cast_mut()
                    .cast::<usize>(),
            )
            .store(encoded, Ordering::SeqCst);
        }

        debug!(target: "libfabric-sys", "Created Libfabric rt-allocation: {:?}", alloc);
        Ok(alloc)
    }

    // This function is used to construct an rt_alloc from a raw sub-allocation
    // typically paired with a call to leak() we dont increment the ref counts as this instance recaptures the leaked instance
    pub(crate) fn as_rt_alloc(self, alloc_table: BTreeAlloc) -> AllocResult<Self> {
        let alloc_manager = match &self.alloc_table {
            AllocTable::Fabric(alloc_manager) => alloc_manager.clone(),
            AllocTable::Runtime(_, _, alloc_manager) => alloc_manager.clone(),
        };

        //since we are recapturing a leaked alloc, the non-rt sub-allocation we are converting should contain the appropriate ref count space at the end of the allocation
        let ref_cnt_offset = ((self.start() - self.mem.as_ptr() as usize) + self.num_bytes())
            - std::mem::size_of::<AtomicUsize>();

        let encoded_ref_count = unsafe {
            AtomicUsize::from_ptr(
                self.mem
                    .ref_cnt_ptr(ref_cnt_offset, 1)
                    .cast_mut()
                    .cast::<usize>(),
            )
            .load(Ordering::SeqCst)
        };
        let (_rt_ref_cnt, padding) = decode_ref_count_and_padding(encoded_ref_count);

        let alloc = Self {
            ofi: self.ofi.clone(),
            mem: self.mem.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.same_node_bases.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            node_base_offset: self.node_base_offset,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            mr: self.mr,
            strict_mr: self.strict_mr,
            mr_desc: unsafe { libfabric_sys::inlined_fi_mr_desc(self.mr) },
            range: self.range.start..self.range.end - padding - std::mem::size_of::<AtomicUsize>(),
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset,
            remote_allocs: self.remote_allocs.clone(),
            id: self.id,
            alloc_table: AllocTable::Runtime(alloc_table, self.range.start, alloc_manager),
            mcast_group: self.mcast_group.clone(),
            print: true,
        };
        get_ref_count(unsafe {
            AtomicUsize::from_ptr(
                alloc
                    .mem
                    .ref_cnt_ptr(alloc.fabric_ref_cnt_offset, 0)
                    .cast_mut()
                    .cast::<usize>(),
            )
        });
        debug!(target: "libfabric-sys", "Converted Libfabric alloc to rt-alloc: {:?}", alloc);
        Ok(alloc)
    }

    pub(crate) fn sub_alloc(&self, offset: usize, len: usize) -> AllocResult<Self> {
        if offset + len > self.num_bytes() {
            return Err(AllocError::InvalidSubAlloc(offset, len));
        }
        // SAFETY: only addresses in the peers' registered regions, never dereferenced locally; bounds checked inside.
        let remote_allocs = unsafe { self.remote_allocs.sub_region(offset..offset + len) };
        let id = ALLOC_ID.fetch_add(1, Ordering::SeqCst);

        self.increment_fabric_ref_count();
        if let AllocTable::Runtime(_, _, _) = &self.alloc_table {
            self.increment_rt_ref_count();
        }

        let alloc = Self {
            ofi: self.ofi.clone(),
            mem: self.mem.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.same_node_bases.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            node_base_offset: self.node_base_offset + offset,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            mr: self.mr,
            strict_mr: self.strict_mr,
            mr_desc: unsafe { libfabric_sys::inlined_fi_mr_desc(self.mr) },
            range: self.range.start + offset..self.range.start + offset + len,
            remote_allocs,
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: self.rt_ref_cnt_offset, //keep the same ref count offset as the parent allocation if this is actually a rt alloc, it will be updated when converted to a rt_alloc
            id,
            alloc_table: self.alloc_table.clone(),
            mcast_group: self.mcast_group.clone(),
            print: self.print,
        };
        debug!(target: "libfabric-sys", "Created Libfabric sub-allocation: {:?}", alloc);
        Ok(alloc)
    }

    pub(crate) fn leak(self) -> Option<CommAllocAddr> {
        match self.alloc_table {
            AllocTable::Fabric(_) => None, //only rt_allocs can be leaked
            AllocTable::Runtime(_, _, _) => {
                self.increment_fabric_ref_count(); //increment the ref count to account for the leaked instance
                let _cnt = self.increment_rt_ref_count(); //increment the ref count to account for the leaked instance
                debug!(target: "libfabric-sys", "Leaking Libfabric-sys rt-allocation: {:?}", self);
                // println!("Leaking allocation {:x} {:?}", self.start(), cnt);
                Some(CommAllocAddr(self.start()))
            }
        }
    }

    pub(crate) fn increment_fabric_ref_count(&self) -> usize {
        let ref_count = unsafe {
            AtomicUsize::from_ptr(
                self.mem
                    .ref_cnt_ptr(self.fabric_ref_cnt_offset, 0)
                    .cast_mut()
                    .cast::<usize>(),
            )
        };
        increment_ref_count(ref_count)
    }

    pub(crate) fn decrement_fabric_ref_count(&self) -> usize {
        let ref_count = unsafe {
            AtomicUsize::from_ptr(
                self.mem
                    .ref_cnt_ptr(self.fabric_ref_cnt_offset, 0)
                    .cast_mut()
                    .cast::<usize>(),
            )
        };
        decrement_ref_count(ref_count)
    }

    pub(crate) fn increment_rt_ref_count(&self) -> usize {
        let ref_count = unsafe {
            AtomicUsize::from_ptr(
                self.mem
                    .ref_cnt_ptr(self.rt_ref_cnt_offset, 1)
                    .cast_mut()
                    .cast::<usize>(),
            )
        };
        increment_ref_count(ref_count)
    }
    pub(crate) fn decrement_rt_ref_count(&self) -> usize {
        let ref_count = unsafe {
            AtomicUsize::from_ptr(
                self.mem
                    .ref_cnt_ptr(self.rt_ref_cnt_offset, 1)
                    .cast_mut()
                    .cast::<usize>(),
            )
        };
        decrement_ref_count(ref_count)
    }

    /// Reads `usize` element `index` of this allocation as an atomic, for a word another PE writes through the network.
    ///
    /// A plain read of registered memory (through `as_slice` and indexing) is an ordinary Rust read:
    /// the compiler may assume nothing else changes the value and hoist it out of a loop, so a `while vec[i] <
    /// expected` wait on a remotely written word is undefined behaviour and may never exit (review finding CORE-9,
    /// same fix as `CommSlice::atomic_load_usize`).
    pub(crate) fn atomic_load_usize(
        &self,
        index: usize,
        order: std::sync::atomic::Ordering,
    ) -> usize {
        let len = self.num_bytes() / std::mem::size_of::<usize>();
        assert!(
            index < len,
            "atomic_load_usize index {index} out of range (len {len})"
        );
        assert!(
            self.start().is_multiple_of(std::mem::align_of::<usize>()),
            "atomic_load_usize on an allocation not aligned for usize"
        );
        let base = self.start() as *mut usize;
        // SAFETY: `index < len` (checked above), so the offset stays inside this allocation's live registered range.
        let slot = unsafe { base.add(index) };
        // SAFETY: `slot` is a live, `usize`-aligned (checked above) slot inside this allocation, taken from the
        // allocation's address rather than from a reference.
        let word = unsafe { std::sync::atomic::AtomicUsize::from_ptr(slot) };
        word.load(order)
    }

    pub(crate) unsafe fn as_slice<T: Copy>(&self) -> &[T] {
        unsafe {
            std::slice::from_raw_parts(
                self.start() as *const T,
                self.num_bytes() / std::mem::size_of::<T>(),
            )
        }
    }

    pub(crate) fn start(&self) -> usize {
        self.range.start
    }
    pub(crate) fn num_bytes(&self) -> usize {
        self.range.end - self.range.start
    }

    /// MR descriptor for a local buffer at `addr` used by an RMA on this allocation: this allocation's own when the
    /// buffer lies in it, else that of whichever registered memory backs it (see [`OptOfi::local_desc_for`]). Never
    /// this allocation's desc for a buffer outside it (LF-LLGB1).
    fn local_desc(&self, addr: usize) -> *mut std::ffi::c_void {
        if addr >= self.start() && addr < self.start() + self.num_bytes() {
            self.mr_desc
        } else {
            self.ofi.local_desc_for(addr)
        }
    }

    /// LI-14: a get from `pe` at `offset_bytes` is a plain CPU copy in [`Self::inner_get_ticketed`] (this PE, or a
    /// same-node peer with on-node shared memory), so it needs no staging.
    pub(crate) fn get_is_local_copy(&self, pe: usize, offset_bytes: usize) -> bool {
        if pe == self.ofi.my_pe {
            return true;
        }
        #[cfg(feature = "enable-on-node-shmem")]
        if self.same_node_addr(pe, offset_bytes).is_some() {
            return true;
        }
        let _ = offset_bytes;
        false
    }

    #[cfg(feature = "enable-on-node-shmem")]
    pub(crate) fn same_node_addr(&self, pe: usize, offset_bytes: usize) -> Option<CommAllocAddr> {
        self.same_node_bases.get(pe).and_then(|base| {
            base.map(|addr| CommAllocAddr(addr + self.node_base_offset + offset_bytes))
        })
    }

    /// `same_node_addr` for atomics: a same-node peer's word is updated directly with CPU atomics, which is only coherent with the
    /// provider's remote atomics when the provider applies them on the target CPU (`ofi_rxm` and the software providers). With a
    /// provider whose atomics run in the NIC the operation takes the provider's path instead, like every remote one.
    #[cfg(feature = "enable-on-node-shmem")]
    fn same_node_atomic_addr(&self, pe: usize, offset_bytes: usize) -> Option<CommAllocAddr> {
        if crate::lamellae::libfabric_atomic_domain().is_cpu_coherent() {
            self.same_node_addr(pe, offset_bytes)
        } else {
            None
        }
    }

    pub(crate) fn contains(&self, addr: &usize) -> bool {
        trace!(target: "libfabric-sys",
            "Checking if address {:x} is contained in allocation range {:x}-{:x}",
            addr,
            self.range.start,
            self.range.end
        );
        self.range.contains(addr)
    }

    pub(crate) fn remote_contains(&self, remote_id: &usize, addr: &usize) -> bool {
        trace!(target: "libfabric-sys",
            "Checking if remote address {:x} on PE {} is contained in remote allocation for {:?}",
            addr,
            remote_id,
            self,
        );
        match self.remote_allocs.get(remote_id) {
            Some(remote_info) => {
                trace!(target: "libfabric-sys",
                    "Remote PE {} allocation info: {:?} {:?}",
                    remote_id,
                    remote_info.mem_address,
                    unsafe{remote_info.mem_address.add(remote_info.len)}
                );
                remote_info.contains(addr)
            }
            None => {
                trace!(target: "libfabric-sys",
                    "Remote PE {} is not part of the sub allocation group",
                    remote_id
                );
                for (pe, remote_info) in self.remote_allocs.iter() {
                    trace!(target: "libfabric-sys",
                        "  PE {}: {:?} {:?}",
                        pe,
                        remote_info.mem_address,
                        remote_info.len
                    );
                }
                false
            }
        }
    }

    #[expect(dead_code)]
    pub(crate) fn remote_info(&self, remote_pe: &usize) -> Option<RemoteMemAddressInfo> {
        self.remote_allocs.get(remote_pe)
    }

    #[expect(dead_code)]
    pub(crate) fn mr(&self) -> *mut libfabric_sys::fid_mr {
        self.mr
    }

    /// # Safety
    /// `pe` must be a PE of this allocation's group, and the allocation's local memory, its registered remote
    /// mappings and the communication group's libfabric objects must be live; `src_addr` must stay valid for the transfer.
    pub(crate) unsafe fn inner_put<T: Copy>(
        &self,
        pe: usize,
        offset: usize, //T-sized offset
        src_addr: &[T],
        blocking: bool,
    ) {
        // SAFETY: this fn's contract, forwarded unchanged.
        unsafe { self.inner_put_keyed(pe, offset, src_addr, blocking, false) }
    }

    /// LFBW-RO2: [`Self::inner_put`] of a flag (`CommAllocRdma::put_flag_unmanaged`) by value: written through the
    /// target region's strict-order alias key, so it cannot pass this PE's earlier, completed writes into that memory
    /// under PCIe relaxed ordering. Blocks like `put_unmanaged` (only below the inject size is the source copied at post
    /// time).
    ///
    /// # Safety
    /// Same requirements as [`Self::inner_put`].
    pub(crate) unsafe fn inner_put_flag<T: Copy>(&self, pe: usize, offset: usize, src: &T) {
        let blocking = std::mem::size_of::<T>() >= self.ofi.inject_size();
        // SAFETY: this fn's contract, forwarded unchanged.
        unsafe { self.inner_put_keyed(pe, offset, std::slice::from_ref(src), blocking, true) }
    }

    /// # Safety
    /// Same requirements as [`Self::inner_put`]. `strict`: use the target's strict-order key (see `inner_put_flag`).
    unsafe fn inner_put_keyed<T: Copy>(
        &self,
        pe: usize,
        offset: usize, //T-sized offset
        src_addr: &[T],
        blocking: bool,
        strict: bool,
    ) {
        let offset = offset * std::mem::size_of::<T>(); //we allocate memoryregions from libfabric as u8;
        assert!(offset + std::mem::size_of_val(src_addr) <= self.num_bytes()); //we use num_bytes instead of mem.len() to allow for sub-allocations,
        if pe == self.ofi.my_pe {
            // SAFETY: `src_addr` is readable for `len * size_of::<T>()` bytes and the destination `start() + offset` lies within this PE's allocation (asserted above via `num_bytes()`); `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    src_addr.as_ptr().cast::<u8>(),
                    (self.start() + offset) as *mut u8,
                    std::mem::size_of_val(src_addr),
                );
            }
            return;
        }
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(addr) = self.same_node_addr(pe, offset) {
            // SAFETY: `same_node_addr` yields an address inside the peer's mapped on-node region, valid for `len * size_of::<T>()` bytes (offset checked against `num_bytes()` above), and the local buffer is valid for the same length; `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    src_addr.as_ptr().cast::<u8>(),
                    addr.as_ptr::<u8>().cast_mut(),
                    std::mem::size_of_val(src_addr),
                );
            }
            return;
        }
        let remote_alloc_info = self
            .remote_allocs
            .get(&pe)
            .unwrap_or_else(|| panic!("PE {} is not part of the sub allocation group", pe));

        // SAFETY: `remote_dst`-style pointer is only an address in the peer's registered region, never dereferenced locally; the assert on `offset + len <= num_bytes()` keeps the result inside that region.
        let mut remote_dst_addr = unsafe { remote_alloc_info.rma_base().add(offset) };
        debug!(
            "Inner Put: Remote destination address for PE {}: base_addr {:?} offset<T> {} size_of<T> {} len {} {:?}-{:?} {} bytes",
            pe,
            remote_alloc_info.mem_address(),
            offset,
            std::mem::size_of::<T>(),
            src_addr.len(),
            remote_dst_addr,
            // SAFETY: `remote_dst`-style pointer is only an address in the peer's registered region, never dereferenced locally; the assert on `offset + len <= num_bytes()` keeps the result inside that region.
            unsafe { remote_dst_addr.add(std::mem::size_of_val(src_addr)) },
            std::mem::size_of_val(src_addr)
        );
        let remote_key = if strict {
            remote_alloc_info.strict_key()
        } else {
            remote_alloc_info.key()
        };
        let cg = &self.ofi.comm_group;
        if std::mem::size_of_val(src_addr)
            // SAFETY: `info_entry` points to the fi_info returned by libfabric at start-up and stays valid (with non-null attr sub-structs) for the lifetime of the comm group.
            < unsafe { (*(*self.ofi.comm_group.info_entry).tx_attr).inject_size }
        {
            trace!(
                target: "libfabric-sys",
                "Injecting write to PE {} at address {:?}",
                pe,
                remote_dst_addr
            );
            cg.post_put_inject(blocking, || unsafe {
                libfabric_sys::inlined_fi_inject_write(
                    cg.ep,
                    src_addr.as_ptr().cast(),
                    std::mem::size_of_val(src_addr),
                    cg.mapped_addresses[pe],
                    remote_dst_addr as u64,
                    remote_key,
                )
            });
        } else {
            let mut curr_idx = 0;
            while curr_idx < src_addr.len() {
                let msg_len = std::cmp::min(
                    src_addr.len() - curr_idx,
                    // SAFETY: `info_entry` points to the fi_info returned by libfabric at start-up and stays valid (with non-null attr sub-structs) for the lifetime of the comm group.
                    unsafe { (*(*self.ofi.comm_group.info_entry).ep_attr).max_msg_size }
                        / std::mem::size_of::<T>(),
                );

                trace!(
                    target: "libfabric-sys",
                    "Posting write to PE {} at address {:?}",
                    pe,
                    remote_dst_addr,
                );
                let local_desc =
                    self.local_desc(src_addr[curr_idx..curr_idx + msg_len].as_ptr() as usize);
                cg.post_put(blocking, || unsafe {
                    libfabric_sys::inlined_fi_write(
                        cg.ep,
                        src_addr[curr_idx..curr_idx + msg_len].as_ptr().cast(),
                        std::mem::size_of_val(&src_addr[curr_idx..curr_idx + msg_len]),
                        local_desc,
                        cg.mapped_addresses[pe],
                        remote_dst_addr as u64,
                        remote_key,
                        std::ptr::null_mut(),
                    )
                });

                // SAFETY: `remote_dst`-style pointer is only an address in the peer's registered region, never dereferenced locally; the assert on `offset + len <= num_bytes()` keeps the result inside that region.
                remote_dst_addr =
                    unsafe { remote_dst_addr.add(msg_len * std::mem::size_of::<T>()) };
                curr_idx += msg_len;
            }
        }
    }

    /// # Safety
    /// Same requirements as [`Self::inner_put`], with `dst_addr` valid for writes for the duration of the transfer.
    pub(crate) unsafe fn inner_get<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        dst_addr: &mut [T],
        blocking: bool,
    ) {
        let offset = offset * std::mem::size_of::<T>(); //we allocate memoryregions from libfabric as u8;
        assert!(offset + std::mem::size_of_val(dst_addr) <= self.num_bytes()); //we use num_bytes instead of mem.len() to allow for sub-allocations,
        if pe == self.ofi.my_pe {
            // SAFETY: the source `start() + offset` lies within this PE's allocation (asserted above via `num_bytes()`) and `dst_addr` is writable for `len * size_of::<T>()` bytes; `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    (self.start() + offset) as *const u8,
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    std::mem::size_of_val(dst_addr),
                );
            }
            return;
        }
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(addr) = self.same_node_addr(pe, offset) {
            // SAFETY: `same_node_addr` yields an address inside the peer's mapped on-node region, valid for `len * size_of::<T>()` bytes (offset checked against `num_bytes()` above), and the local buffer is valid for the same length; `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    addr.as_ptr::<u8>(),
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    std::mem::size_of_val(dst_addr),
                );
            }
            return;
        }
        let remote_alloc_info = self
            .remote_allocs
            .get(&pe)
            .unwrap_or_else(|| panic!("PE {} is not part of the sub allocation group", pe));

        // SAFETY: `remote_src`-style pointer is only an address in the peer's registered region, never dereferenced locally; the assert on `offset + len <= num_bytes()` keeps the result inside that region.
        let mut remote_src_addr = unsafe { remote_alloc_info.rma_base().add(offset) };
        let remote_key = remote_alloc_info.key;
        // trace!(
        //     "Inner Get: Remote destination address for PE {}: base_addr {:?} offset<T> {} size_of<T> {} len {} {:?}-{:?} {} bytes",
        //     pe,
        //     remote_alloc_info.mem_address(),
        //     offset,
        //     std::mem::size_of::<T>(),
        //     dst_addr.len(),
        //     remote_src_addr,
        //     remote_src_addr.add(std::mem::size_of_val(dst_addr)),
        //     std::mem::size_of_val(dst_addr)
        // );
        let cg = &self.ofi.comm_group;
        if dst_addr.len()
            // SAFETY: `info_entry` points to the fi_info returned by libfabric at start-up and stays valid (with non-null attr sub-structs) for the lifetime of the comm group.
            < unsafe { (*(*self.ofi.comm_group.info_entry).ep_attr).max_msg_size } / std::mem::size_of::<T>()
        {
            // trace!(
            //     target: "libfabric-sys",
            //     "GET: from PE {} at addr {:?} to local addr {:?} len {} {}",
            //     pe,
            //     remote_src_addr,
            //     dst_addr.as_mut_ptr(),
            //     std::mem::size_of_val(dst_addr),
            //     dst_addr.len(),
            // );
            let local_desc = self.local_desc(dst_addr.as_ptr() as usize);
            cg.post_get(blocking, || unsafe {
                libfabric_sys::inlined_fi_read(
                    cg.ep,
                    dst_addr.as_mut_ptr().cast(),
                    std::mem::size_of_val(dst_addr),
                    local_desc,
                    cg.mapped_addresses[pe],
                    remote_src_addr as u64,
                    remote_key,
                    std::ptr::null_mut(),
                )
            });
        } else {
            let mut curr_idx = 0;

            while curr_idx < dst_addr.len() {
                let msg_len = std::cmp::min(
                    dst_addr.len() - curr_idx,
                    // SAFETY: `info_entry` points to the fi_info returned by libfabric at start-up and stays valid (with non-null attr sub-structs) for the lifetime of the comm group.
                    unsafe { (*(*self.ofi.comm_group.info_entry).ep_attr).max_msg_size }
                        / std::mem::size_of::<T>(),
                );
                let local_desc =
                    self.local_desc(dst_addr[curr_idx..curr_idx + msg_len].as_ptr() as usize);
                cg.post_get(blocking, || unsafe {
                    trace!(
                        target: "libfabric-sys",
                        "GET: from PE {} at addr {:?} to local addr {:?} len {}",
                        pe,
                        remote_src_addr,
                        &raw mut dst_addr[curr_idx..curr_idx + msg_len],
                        msg_len * std::mem::size_of::<T>()
                    );
                    libfabric_sys::inlined_fi_read(
                        cg.ep,
                        dst_addr[curr_idx..curr_idx + msg_len].as_mut_ptr().cast(),
                        std::mem::size_of_val(&dst_addr[curr_idx..curr_idx + msg_len]),
                        local_desc,
                        cg.mapped_addresses[pe],
                        remote_src_addr as u64,
                        remote_key,
                        std::ptr::null_mut(),
                    )
                });
                // SAFETY: `remote_src`-style pointer is only an address in the peer's registered region, never dereferenced locally; the assert on `offset + len <= num_bytes()` keeps the result inside that region.
                remote_src_addr =
                    unsafe { remote_src_addr.add(msg_len * std::mem::size_of::<T>()) };
                curr_idx += msg_len;
            }
        }
    }

    #[inline(never)]
    pub(crate) unsafe fn inner_get_small<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        dst_addr: &mut [T],
        blocking: bool,
    ) {
        let offset = offset * std::mem::size_of::<T>(); //we allocate memoryregions from libfabric as u8;
        assert!(offset + std::mem::size_of_val(dst_addr) <= self.num_bytes()); //we use num_bytes instead of mem.len() to allow for sub-allocations,
        if pe == self.ofi.my_pe {
            // SAFETY: the source `start() + offset` lies within this PE's allocation (asserted above via `num_bytes()`) and `dst_addr` is writable for `len * size_of::<T>()` bytes; `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    (self.start() + offset) as *const u8,
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    std::mem::size_of_val(dst_addr),
                );
            }
            return;
        }
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(addr) = self.same_node_addr(pe, offset) {
            // SAFETY: `same_node_addr` yields an address inside the peer's mapped on-node region, valid for `len * size_of::<T>()` bytes (offset checked against `num_bytes()` above), and the local buffer is valid for the same length; `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    addr.as_ptr::<u8>(),
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    std::mem::size_of_val(dst_addr),
                );
            }
            return;
        }
        let remote_alloc_info = self
            .remote_allocs
            .get(&pe)
            .unwrap_or_else(|| panic!("PE {} is not part of the sub allocation group", pe));

        // SAFETY: `remote_src`-style pointer is only an address in the peer's registered region, never dereferenced locally; the assert on `offset + len <= num_bytes()` keeps the result inside that region.
        let remote_src_addr = unsafe { remote_alloc_info.rma_base().add(offset) };
        let remote_key = remote_alloc_info.key;
        let cg = &self.ofi.comm_group;
        let local_desc = self.local_desc(dst_addr.as_ptr() as usize);
        cg.post_get(blocking, || unsafe {
            libfabric_sys::inlined_fi_read(
                cg.ep,
                dst_addr.as_mut_ptr().cast(),
                std::mem::size_of_val(dst_addr),
                local_desc,
                cg.mapped_addresses[pe],
                remote_src_addr as u64,
                remote_key,
                std::ptr::null_mut(),
            )
        });
    }

    /// Ticket-based counterpart to [`Self::inner_put`], used only by the Future-returning async
    /// `put`/`put_buffer`/`put_all`/`put_all_buffer` paths (Stage 2). Deliberately skips the
    /// inject fast path: `fi_inject_write` accepts no context and generates no completion, so
    /// there is nothing to leak a [`Ticket`] into — every remote chunk here goes through
    /// `fi_writemsg` with `FI_COMPLETION` regardless of size (single-iov batches that fit in
    /// `inject_size` also set `FI_INJECT`, see below). Stage 4: each `fi_writemsg` call
    /// batches up to `tx_attr.rma_iov_limit` `max_msg_size`-sized segments into one message
    /// (one `Ticket` per *batch*, not per segment) instead of issuing one message per segment —
    /// `src_addr`/the remote destination are both flat contiguous buffers, so a batch is just a
    /// contiguous run of segments described by several iovec/rma_iov entries in one call. Falls
    /// back to the Stage-2 one-segment-per-message shape automatically when the provider reports
    /// `rma_iov_limit <= 1` (verbs often does). Returns one `Ticket` per batch (empty for the
    /// local-copy/same-node-shmem fast paths, already satisfied synchronously).
    ///
    /// # Safety
    /// Same requirements as [`Self::inner_put`]; the returned tickets must be awaited before `src_addr` is invalidated.
    pub(crate) unsafe fn inner_put_ticketed<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        src_addr: &[T],
    ) -> Vec<Arc<Ticket>> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of_val(src_addr) <= self.num_bytes());
        if pe == self.ofi.my_pe {
            // SAFETY: `src_addr` is readable for `len * size_of::<T>()` bytes and the destination `start() + offset` lies within this PE's allocation (asserted above via `num_bytes()`); `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    src_addr.as_ptr().cast::<u8>(),
                    (self.start() + offset) as *mut u8,
                    std::mem::size_of_val(src_addr),
                );
            }
            return Vec::new();
        }
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(addr) = self.same_node_addr(pe, offset) {
            // SAFETY: `same_node_addr` yields an address inside the peer's mapped on-node region, valid for `len * size_of::<T>()` bytes (offset checked against `num_bytes()` above), and the local buffer is valid for the same length; `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    src_addr.as_ptr().cast::<u8>(),
                    addr.as_ptr::<u8>().cast_mut(),
                    std::mem::size_of_val(src_addr),
                );
            }
            return Vec::new();
        }
        let remote_alloc_info = self
            .remote_allocs
            .get(&pe)
            .unwrap_or_else(|| panic!("PE {} is not part of the sub allocation group", pe));
        // SAFETY: `remote_dst`-style pointer is only an address in the peer's registered region, never dereferenced locally; the assert on `offset + len <= num_bytes()` keeps the result inside that region.
        let remote_dst_base = unsafe { remote_alloc_info.rma_base().add(offset) };
        let remote_key = remote_alloc_info.key();
        let cg = &self.ofi.comm_group;

        let elem_size = std::mem::size_of::<T>();
        // SAFETY: `info_entry` points to the fi_info returned by libfabric at start-up and stays valid (with non-null attr sub-structs) for the lifetime of the comm group.
        let max_msg_elems = std::cmp::max(
            1,
            unsafe { (*(*cg.info_entry).ep_attr).max_msg_size } / elem_size,
        );
        // SAFETY: `info_entry` points to the fi_info returned by libfabric at start-up and stays valid (with non-null attr sub-structs) for the lifetime of the comm group.
        let rma_iov_limit = std::cmp::max(1, unsafe { (*(*cg.info_entry).tx_attr).rma_iov_limit });

        // Whole src_addr is one contiguous buffer (staged as a single pool block when
        // staged), so one lookup covers every segment in every batch below.
        let local_desc = self.local_desc(src_addr.as_ptr() as usize);

        let mut tickets = Vec::new();
        let mut curr_idx = 0;
        while curr_idx < src_addr.len() {
            let mut iovs = Vec::with_capacity(rma_iov_limit);
            let mut rma_iovs = Vec::with_capacity(rma_iov_limit);
            let mut batch_elems = 0usize;
            while iovs.len() < rma_iov_limit && curr_idx + batch_elems < src_addr.len() {
                let seg_start = curr_idx + batch_elems;
                let seg_len = std::cmp::min(max_msg_elems, src_addr.len() - seg_start);
                let byte_len = seg_len * elem_size;
                iovs.push(libfabric_sys::iovec {
                    // SAFETY: `seg_start < src_addr.len()` (loop condition), so the offset stays within the `src_addr` slice.
                    iov_base: unsafe { src_addr.as_ptr().add(seg_start) } as *mut std::ffi::c_void,
                    iov_len: byte_len,
                });
                rma_iovs.push(libfabric_sys::fi_rma_iov {
                    // SAFETY: `remote_dst`-style pointer is only an address in the peer's registered region, never dereferenced locally; the assert on `offset + len <= num_bytes()` keeps the result inside that region.
                    addr: unsafe { remote_dst_base.add(seg_start * elem_size) } as u64,
                    len: byte_len,
                    key: remote_key,
                });
                batch_elems += seg_len;
            }
            let mut desc = vec![local_desc; iovs.len()];
            // Without FI_MR_LOCAL rxm registers every source iov through the MR cache,
            // and a cache miss (unregistered heap source) mallocs under the memhooks
            // mm_lock -- which deadlocks against a concurrent free() trimming the heap
            // (arena lock -> madvise/brk hook -> mm_lock). FI_INJECT makes rxm copy
            // small payloads into its own registered tx buffer instead; FI_COMPLETION
            // still delivers a CQ entry carrying our context.
            let mut flags = libfabric_sys::FI_COMPLETION as u64;
            if iovs.len() == 1 && batch_elems * elem_size <= self.ofi.inject_size() {
                flags |= libfabric_sys::FI_INJECT as u64;
            }

            let ticket = Ticket::new();
            let ctx = TicketCtx::leak(ticket.clone());
            let msg = libfabric_sys::fi_msg_rma {
                msg_iov: iovs.as_ptr(),
                desc: desc.as_mut_ptr(),
                iov_count: iovs.len(),
                addr: cg.mapped_addresses[pe],
                rma_iov: rma_iovs.as_ptr(),
                rma_iov_count: rma_iovs.len(),
                context: ctx,
                data: 0,
            };
            cg.post_ticketed(&cg.put_cnt, || unsafe {
                libfabric_sys::inlined_fi_writemsg(cg.ep, &raw const msg, flags)
            });
            tickets.push(ticket);

            curr_idx += batch_elems;
        }
        tickets
    }

    /// Ticket-based counterpart to [`Self::inner_get`] — see [`Self::inner_put_ticketed`] for why
    /// there is no small/inject-sized fast path here either (`fi_read`'s non-msg form has no
    /// inject variant to begin with, but this keeps both sides symmetric: always `fi_readmsg`),
    /// and for the Stage 4 iov-batching shape (one `Ticket`/message per batch of up to
    /// `rma_iov_limit` `max_msg_size` segments, not one per segment).
    ///
    /// # Safety
    /// Same requirements as [`Self::inner_get`]; the returned tickets must be awaited before `dst_addr` is invalidated.
    pub(crate) unsafe fn inner_get_ticketed<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        dst_addr: &mut [T],
    ) -> Vec<Arc<Ticket>> {
        // SAFETY: the caller's contract, passed on unchanged.
        unsafe { self.inner_get_ticketed_desc(pe, offset, dst_addr, None) }
    }

    /// [`Self::inner_get_ticketed`] with the local descriptor given (LF-GET-SMALL1 round 2: a destination registered
    /// for this one operation, see [`OpMr`]); `None` looks it up as `inner_get_ticketed` does.
    ///
    /// # Safety
    /// As [`Self::inner_get_ticketed`]; a given `desc` must be the descriptor of a live registration that covers
    /// `dst_addr` until the returned tickets complete.
    pub(crate) unsafe fn inner_get_ticketed_desc<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        dst_addr: &mut [T],
        desc: Option<*mut std::ffi::c_void>,
    ) -> Vec<Arc<Ticket>> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of_val(dst_addr) <= self.num_bytes());
        if pe == self.ofi.my_pe {
            // SAFETY: the source `start() + offset` lies within this PE's allocation (asserted above via `num_bytes()`) and `dst_addr` is writable for `len * size_of::<T>()` bytes; `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    (self.start() + offset) as *const u8,
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    std::mem::size_of_val(dst_addr),
                );
            }
            return Vec::new();
        }
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(addr) = self.same_node_addr(pe, offset) {
            // SAFETY: `same_node_addr` yields an address inside the peer's mapped on-node region, valid for `len * size_of::<T>()` bytes (offset checked against `num_bytes()` above), and the local buffer is valid for the same length; `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    addr.as_ptr::<u8>(),
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    std::mem::size_of_val(dst_addr),
                );
            }
            return Vec::new();
        }
        let remote_alloc_info = self
            .remote_allocs
            .get(&pe)
            .unwrap_or_else(|| panic!("PE {} is not part of the sub allocation group", pe));
        // SAFETY: `remote_src`-style pointer is only an address in the peer's registered region, never dereferenced locally; the assert on `offset + len <= num_bytes()` keeps the result inside that region.
        let remote_src_base = unsafe { remote_alloc_info.rma_base().add(offset) };
        let remote_key = remote_alloc_info.key;
        let cg = &self.ofi.comm_group;

        let elem_size = std::mem::size_of::<T>();
        // SAFETY: `info_entry` points to the fi_info returned by libfabric at start-up and stays valid (with non-null attr sub-structs) for the lifetime of the comm group.
        let max_msg_elems = std::cmp::max(
            1,
            unsafe { (*(*cg.info_entry).ep_attr).max_msg_size } / elem_size,
        );
        // SAFETY: `info_entry` points to the fi_info returned by libfabric at start-up and stays valid (with non-null attr sub-structs) for the lifetime of the comm group.
        let rma_iov_limit = std::cmp::max(1, unsafe { (*(*cg.info_entry).tx_attr).rma_iov_limit });

        let dst_ptr = dst_addr.as_mut_ptr();
        // Whole dst_addr is one contiguous buffer (staged as a single pool block when
        // staged), so one lookup covers every segment in every batch below.
        let local_desc = desc.unwrap_or_else(|| self.local_desc(dst_ptr as usize));
        // LF-GET-SMALL1: one segment (every get up to `max_msg_size`): the iov, rma_iov and desc live on the stack
        // instead of in three `Vec`s per get. Same message as the loop below builds for one segment. An empty
        // destination posts nothing, as in the loop.
        if dst_addr.is_empty() {
            return Vec::new();
        }
        if dst_addr.len() <= max_msg_elems {
            let byte_len = std::mem::size_of_val(dst_addr);
            let iov = libfabric_sys::iovec {
                iov_base: dst_ptr.cast::<std::ffi::c_void>(),
                iov_len: byte_len,
            };
            let rma_iov = libfabric_sys::fi_rma_iov {
                addr: remote_src_base as u64,
                len: byte_len,
                key: remote_key,
            };
            let mut desc = local_desc;
            let ticket = Ticket::new();
            let ctx = TicketCtx::leak(ticket.clone());
            let msg = libfabric_sys::fi_msg_rma {
                msg_iov: &raw const iov,
                desc: &raw mut desc,
                iov_count: 1,
                addr: cg.mapped_addresses[pe],
                rma_iov: &raw const rma_iov,
                rma_iov_count: 1,
                context: ctx,
                data: 0,
            };
            // SAFETY: as for the loop below: `msg` and the iov, rma_iov and desc it points to outlive the call, `dst`
            // is registered (`local_desc`) and stays valid until the ticket completes (caller's contract).
            cg.post_ticketed(&cg.get_cnt, || unsafe {
                libfabric_sys::inlined_fi_readmsg(
                    cg.ep,
                    &raw const msg,
                    libfabric_sys::FI_COMPLETION as u64,
                )
            });
            return vec![ticket];
        }
        let mut tickets = Vec::new();
        let mut curr_idx = 0;
        while curr_idx < dst_addr.len() {
            let mut iovs = Vec::with_capacity(rma_iov_limit);
            let mut rma_iovs = Vec::with_capacity(rma_iov_limit);
            let mut batch_elems = 0usize;
            while iovs.len() < rma_iov_limit && curr_idx + batch_elems < dst_addr.len() {
                let seg_start = curr_idx + batch_elems;
                let seg_len = std::cmp::min(max_msg_elems, dst_addr.len() - seg_start);
                let byte_len = seg_len * elem_size;
                iovs.push(libfabric_sys::iovec {
                    // SAFETY: `seg_start < dst_addr.len()` (loop condition), so the offset stays within the `dst_addr` slice.
                    iov_base: unsafe { dst_ptr.add(seg_start) }.cast::<std::ffi::c_void>(),
                    iov_len: byte_len,
                });
                rma_iovs.push(libfabric_sys::fi_rma_iov {
                    // SAFETY: `remote_src`-style pointer is only an address in the peer's registered region, never dereferenced locally; the assert on `offset + len <= num_bytes()` keeps the result inside that region.
                    addr: unsafe { remote_src_base.add(seg_start * elem_size) } as u64,
                    len: byte_len,
                    key: remote_key,
                });
                batch_elems += seg_len;
            }
            let mut desc = vec![local_desc; iovs.len()];

            let ticket = Ticket::new();
            let ctx = TicketCtx::leak(ticket.clone());
            let msg = libfabric_sys::fi_msg_rma {
                msg_iov: iovs.as_ptr(),
                desc: desc.as_mut_ptr(),
                iov_count: iovs.len(),
                addr: cg.mapped_addresses[pe],
                rma_iov: rma_iovs.as_ptr(),
                rma_iov_count: rma_iovs.len(),
                context: ctx,
                data: 0,
            };
            cg.post_ticketed(&cg.get_cnt, || unsafe {
                libfabric_sys::inlined_fi_readmsg(
                    cg.ep,
                    &raw const msg,
                    libfabric_sys::FI_COMPLETION as u64,
                )
            });
            tickets.push(ticket);

            curr_idx += batch_elems;
        }
        tickets
    }

    pub(crate) fn atomic_op_inner<T: 'static>(
        &self,
        pe: usize,
        offset: usize,
        op: &AtomicOp<T>,
        // fi_inject_atomic (below) generates no CQ entry, but the put counter still counts it, so a blocking
        // atomic waits on that counter -- see post_put_inject's doc comment. LF-ATOMOP1: the counter invariant
        // (every op counted in `put_cnt` bumps the write counter exactly once, on success) holds for an injected
        // atomic on both providers we run: rxm (libfabric 2.7 and 2.8 `rxm_handle_atomic_resp`) bumps the tx counter on the
        // target's response for every atomic, injected or not; cxi counts a non-fetch AMO on the write counter
        // (`event_ct_ack`) on its IDC and DMA paths alike. The operand is copied at post (that is FI_INJECT's
        // contract), so `op` may be a stack temporary of the caller.
        blocking: bool,
    ) {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr(pe, offset_bytes) {
                crate::lamellae::comm::atomic::net_atomic_op(op, &addr);
                return;
            }
        }
        let offset = offset * std::mem::size_of::<T>(); //we allocate memoryregions from libfabric as u8;
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes()); //we use num_bytes instead of mem.len() to allow for sub-allocations, offset + 1 because atomics operate on a single element and we verifying we arent missaligned
        let remote_alloc_info = self
            .remote_allocs
            .get(&pe)
            .unwrap_or_else(|| panic!("PE {} is not part of the sub allocation group", pe));
        let remote_dst_addr = unsafe { remote_alloc_info.rma_base().add(offset) };
        let remote_key = remote_alloc_info.key();

        match op {
            AtomicOp::Sub(_) => unreachable!(
                "AUDIT-ATOMSUB1: Sub/FetchSub reach the backend as Sum/FetchSum (AtomicOp::sub_as_sum)"
            ),
            AtomicOp::FetchMin(_)
            | AtomicOp::FetchMax(_)
            | AtomicOp::FetchSum(_)
            | AtomicOp::FetchSub(_)
            | AtomicOp::FetchProd(_)
            | AtomicOp::FetchBitOr(_)
            | AtomicOp::FetchBitXor(_)
            | AtomicOp::FetchBitAnd(_) => {
                panic!("Fetch atomic ops must use the fetch path")
            }
            AtomicOp::Cas => {
                panic!("Compare atomic ops must use the compare path")
            }
            _ => {}
        };
        let src = op.src();
        let buf = unsafe { std::slice::from_raw_parts(src, 1) };
        // let buf = std::slice::from_ref(std::mem::transmute::<&T, &OFI>(&src));
        let cg = &self.ofi.comm_group;
        let data_type = rust_type_to_fi_type::<T>().expect("Unsupported type for atomic operation");
        let op = atomic_op_to_fi_atomic_op(op);
        cg.post_put_inject(blocking, || unsafe {
            libfabric_sys::inlined_fi_inject_atomic(
                cg.ep,
                buf.as_ptr().cast(),
                buf.len(),
                cg.mapped_addresses[pe],
                remote_dst_addr as u64,
                remote_key,
                data_type,
                op,
            )
        });
    }

    pub(crate) fn atomic_fetch_op_inner<T: 'static>(
        &self,
        pe: usize,
        offset: usize,
        op: &AtomicOp<T>,
        result: &mut [T],
        blocking: bool,
    ) {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr(pe, offset_bytes) {
                crate::lamellae::comm::atomic::net_atomic_fetch_op(op, &addr, result.as_mut_ptr());
                return;
            }
        }

        let offset = offset * std::mem::size_of::<T>(); //we allocate memoryregions from libfabric as u8;
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes()); //we use num_bytes instead of mem.len() to allow for sub-allocations, offset + 1 because atomics operate on a single element and we verifying we arent missaligned
        let remote_alloc_info = self
            .remote_allocs
            .get(&pe)
            .unwrap_or_else(|| panic!("PE {} is not part of the sub allocation group", pe));
        let remote_dst_addr = unsafe { remote_alloc_info.rma_base().add(offset) };
        let remote_key = remote_alloc_info.key();

        let cg = &self.ofi.comm_group;
        let data_type = rust_type_to_fi_type::<T>().expect("Unsupported type for atomic operation");
        match op {
            AtomicOp::FetchSub(_) => unreachable!(
                "AUDIT-ATOMSUB1: Sub/FetchSub reach the backend as Sum/FetchSum (AtomicOp::sub_as_sum)"
            ),
            AtomicOp::Min(_)
            | AtomicOp::Max(_)
            | AtomicOp::Sum(_)
            | AtomicOp::Sub(_)
            | AtomicOp::Prod(_)
            | AtomicOp::BitOr(_)
            | AtomicOp::BitXor(_)
            | AtomicOp::BitAnd(_) => {
                panic!("Non-fetch atomic ops must use the non-fetch path")
            }
            AtomicOp::Cas => {
                panic!("Compare atomic ops must use the compare path")
            }
            _ => {}
        };
        let src = op.src();
        let buf = unsafe { std::slice::from_raw_parts(src, 1) };
        // The operand is the `AtomicOp`'s box (heap), never inside this allocation's MR, so its descriptor is null, as for
        // the result (a stack or future-owned slot) and for every operand of the compare and ticketed paths: the domain
        // is opened without FI_MR_LOCAL, so no local descriptor is required. It used to be this allocation's `mr_desc`,
        // a descriptor whose MR does not contain the buffer. Harmless on the providers we run (rxm copies the operand into
        // its send buffer while posting and reads the desc only for its memory type; cxi ignores local descs unless
        // hybrid MR descs are enabled, which this backend does not do), but wrong for any provider that uses it (LF-LLGB1).
        cg.post_get(blocking, || unsafe {
            libfabric_sys::inlined_fi_fetch_atomic(
                cg.ep,
                buf.as_ptr().cast(),
                buf.len(),
                std::ptr::null_mut(),
                result.as_mut_ptr().cast(),
                std::ptr::null_mut(),
                cg.mapped_addresses[pe],
                remote_dst_addr as u64,
                remote_key,
                data_type,
                atomic_op_to_fi_atomic_op(op),
                std::ptr::null_mut(),
            )
        });
    }

    pub(crate) fn atomic_compare_exchange_op_inner<T: 'static + Copy>(
        &self,
        pe: usize,
        offset: usize,
        current: *const T,
        new: *const T,
        result: &mut [T],
        blocking: bool,
    ) {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr(pe, offset_bytes) {
                result[0] = match crate::lamellae::comm::atomic::net_atomic_compare_exchange(
                    unsafe { *current },
                    unsafe { *new },
                    &addr,
                ) {
                    Ok(old) | Err(old) => old,
                };
                return;
            }
        }

        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_alloc_info = self
            .remote_allocs
            .get(&pe)
            .unwrap_or_else(|| panic!("PE {} is not part of the sub allocation group", pe));
        let remote_dst_addr = unsafe { remote_alloc_info.rma_base().add(offset) };
        let remote_key = remote_alloc_info.key();

        // let new = *(&new as *const T as *const OFI);
        // let current = *(&current as *const T as *const OFI);
        // let res = &mut *(result as *mut [T] as *mut [OFI]);
        let cg = &self.ofi.comm_group;

        cg.post_get(blocking, || unsafe {
            libfabric_sys::inlined_fi_compare_atomic(
                cg.ep,
                new.cast(),
                1,
                std::ptr::null_mut(),
                current.cast(),
                std::ptr::null_mut(),
                result.as_mut_ptr().cast(),
                std::ptr::null_mut(),
                cg.mapped_addresses[pe],
                remote_dst_addr as u64,
                remote_key,
                rust_type_to_fi_type::<T>().expect("Unsupported type for atomic operation"),
                libfabric_sys::fi_op_FI_CSWAP,
                std::ptr::null_mut(),
            )
        });
    }

    /// Ticket-based counterpart to [`Self::atomic_op_inner`]. As with the put/get ticketed
    /// paths, skips `fi_inject_atomic` (no context, no completion) and always issues via
    /// `fi_atomicmsg` with `FI_COMPLETION`. Atomics operate on a single element, so exactly one
    /// `Ticket` is produced (already-done for the same-node-shmem fast path).
    ///
    /// LF-ATOMOP1: no `FI_INJECT` here, unlike the small ticketed puts. The operand need not be copied at post: it
    /// is in the `AtomicOp`'s box, which the future keeps until the ticket is done (see the comment at the top of
    /// atomic.rs). And `FI_INJECT | FI_COMPLETION` would break the ticket on rxm: libfabric 2.7's (and 2.8's)
    /// `rxm_handle_atomic_resp` writes no CQ entry for an atomic posted with `FI_INJECT`, even with `FI_COMPLETION`
    /// set (its RMA path does write one), so the ticket would never complete and `block`/`poll`/`Drop` would wait
    /// forever, although the write counter still counts the op. cxi does report it, but copies the operand into an
    /// internal buffer for `FI_INJECT` on its DMA path, and already copies it into the command on its IDC path, so
    /// it gains nothing there either. Counters: the op is counted in `put_cnt` and bumps the write counter once on
    /// completion on both providers, so `wait_all`/`quiesce` cover it as well.
    pub(crate) fn atomic_op_ticketed<T: 'static>(
        &self,
        pe: usize,
        offset: usize,
        op: &AtomicOp<T>,
    ) -> Arc<Ticket> {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr(pe, offset_bytes) {
                crate::lamellae::comm::atomic::net_atomic_op(op, &addr);
                return Ticket::new_done();
            }
        }
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_alloc_info = self
            .remote_allocs
            .get(&pe)
            .unwrap_or_else(|| panic!("PE {} is not part of the sub allocation group", pe));
        let remote_dst_addr = unsafe { remote_alloc_info.rma_base().add(offset) };
        let remote_key = remote_alloc_info.key();

        match op {
            AtomicOp::Sub(_) => unreachable!(
                "AUDIT-ATOMSUB1: Sub/FetchSub reach the backend as Sum/FetchSum (AtomicOp::sub_as_sum)"
            ),
            AtomicOp::FetchMin(_)
            | AtomicOp::FetchMax(_)
            | AtomicOp::FetchSum(_)
            | AtomicOp::FetchSub(_)
            | AtomicOp::FetchProd(_)
            | AtomicOp::FetchBitOr(_)
            | AtomicOp::FetchBitXor(_)
            | AtomicOp::FetchBitAnd(_) => {
                panic!("Fetch atomic ops must use the fetch path")
            }
            AtomicOp::Cas => {
                panic!("Compare atomic ops must use the compare path")
            }
            _ => {}
        };
        let src = op.src();
        let buf = unsafe { std::slice::from_raw_parts(src, 1) };
        let cg = &self.ofi.comm_group;
        let data_type = rust_type_to_fi_type::<T>().expect("Unsupported type for atomic operation");
        let fi_op = atomic_op_to_fi_atomic_op(op);

        let ticket = Ticket::new();
        let ctx = TicketCtx::leak(ticket.clone());
        let mut desc = [std::ptr::null_mut::<std::ffi::c_void>()];
        let ioc = libfabric_sys::fi_ioc {
            addr: buf.as_ptr().cast::<std::ffi::c_void>().cast_mut(),
            count: 1,
        };
        let rma_ioc = libfabric_sys::fi_rma_ioc {
            addr: remote_dst_addr as u64,
            count: 1,
            key: remote_key,
        };
        let msg = libfabric_sys::fi_msg_atomic {
            msg_iov: &raw const ioc,
            desc: desc.as_mut_ptr(),
            iov_count: 1,
            addr: cg.mapped_addresses[pe],
            rma_iov: &raw const rma_ioc,
            rma_iov_count: 1,
            datatype: data_type,
            op: fi_op,
            context: ctx,
            data: 0,
        };
        cg.post_ticketed(&cg.put_cnt, || unsafe {
            libfabric_sys::inlined_fi_atomicmsg(
                cg.ep,
                &raw const msg,
                libfabric_sys::FI_COMPLETION as u64,
            )
        });
        ticket
    }

    /// Ticket-based counterpart to [`Self::atomic_fetch_op_inner`]; see
    /// [`Self::atomic_op_ticketed`] for the inject-skip rationale.
    pub(crate) fn atomic_fetch_op_ticketed<T: 'static>(
        &self,
        pe: usize,
        offset: usize,
        op: &AtomicOp<T>,
        result: &mut [T],
    ) -> Arc<Ticket> {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr(pe, offset_bytes) {
                crate::lamellae::comm::atomic::net_atomic_fetch_op(op, &addr, result.as_mut_ptr());
                return Ticket::new_done();
            }
        }

        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_alloc_info = self
            .remote_allocs
            .get(&pe)
            .unwrap_or_else(|| panic!("PE {} is not part of the sub allocation group", pe));
        let remote_dst_addr = unsafe { remote_alloc_info.rma_base().add(offset) };
        let remote_key = remote_alloc_info.key();

        let cg = &self.ofi.comm_group;
        let data_type = rust_type_to_fi_type::<T>().expect("Unsupported type for atomic operation");
        match op {
            AtomicOp::FetchSub(_) => unreachable!(
                "AUDIT-ATOMSUB1: Sub/FetchSub reach the backend as Sum/FetchSum (AtomicOp::sub_as_sum)"
            ),
            AtomicOp::Min(_)
            | AtomicOp::Max(_)
            | AtomicOp::Sum(_)
            | AtomicOp::Sub(_)
            | AtomicOp::Prod(_)
            | AtomicOp::BitOr(_)
            | AtomicOp::BitXor(_)
            | AtomicOp::BitAnd(_) => {
                panic!("Non-fetch atomic ops must use the non-fetch path")
            }
            AtomicOp::Cas => {
                panic!("Compare atomic ops must use the compare path")
            }
            _ => {}
        };
        let src = op.src();
        let buf = unsafe { std::slice::from_raw_parts(src, 1) };
        let fi_op = atomic_op_to_fi_atomic_op(op);

        let ticket = Ticket::new();
        let ctx = TicketCtx::leak(ticket.clone());
        let mut desc = [std::ptr::null_mut::<std::ffi::c_void>()];
        let mut result_desc = [std::ptr::null_mut::<std::ffi::c_void>()];
        let ioc = libfabric_sys::fi_ioc {
            addr: buf.as_ptr().cast::<std::ffi::c_void>().cast_mut(),
            count: 1,
        };
        let rma_ioc = libfabric_sys::fi_rma_ioc {
            addr: remote_dst_addr as u64,
            count: 1,
            key: remote_key,
        };
        let mut result_ioc = libfabric_sys::fi_ioc {
            addr: result.as_mut_ptr().cast::<std::ffi::c_void>(),
            count: 1,
        };
        let msg = libfabric_sys::fi_msg_atomic {
            msg_iov: &raw const ioc,
            desc: desc.as_mut_ptr(),
            iov_count: 1,
            addr: cg.mapped_addresses[pe],
            rma_iov: &raw const rma_ioc,
            rma_iov_count: 1,
            datatype: data_type,
            op: fi_op,
            context: ctx,
            data: 0,
        };
        cg.post_ticketed(&cg.get_cnt, || unsafe {
            libfabric_sys::inlined_fi_fetch_atomicmsg(
                cg.ep,
                &raw const msg,
                &raw mut result_ioc,
                result_desc.as_mut_ptr(),
                1,
                libfabric_sys::FI_COMPLETION as u64,
            )
        });
        ticket
    }

    /// Ticket-based counterpart to [`Self::atomic_compare_exchange_op_inner`]; see
    /// [`Self::atomic_op_ticketed`] for the inject-skip rationale.
    pub(crate) fn atomic_compare_exchange_op_ticketed<T: 'static + Copy>(
        &self,
        pe: usize,
        offset: usize,
        current: *const T,
        new: *const T,
        result: &mut [T],
    ) -> Arc<Ticket> {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr(pe, offset_bytes) {
                result[0] = match crate::lamellae::comm::atomic::net_atomic_compare_exchange(
                    unsafe { *current },
                    unsafe { *new },
                    &addr,
                ) {
                    Ok(old) | Err(old) => old,
                };
                return Ticket::new_done();
            }
        }

        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_alloc_info = self
            .remote_allocs
            .get(&pe)
            .unwrap_or_else(|| panic!("PE {} is not part of the sub allocation group", pe));
        let remote_dst_addr = unsafe { remote_alloc_info.rma_base().add(offset) };
        let remote_key = remote_alloc_info.key();
        let cg = &self.ofi.comm_group;

        let ticket = Ticket::new();
        let ctx = TicketCtx::leak(ticket.clone());
        let mut desc = [std::ptr::null_mut::<std::ffi::c_void>()];
        let mut compare_desc = [std::ptr::null_mut::<std::ffi::c_void>()];
        let mut result_desc = [std::ptr::null_mut::<std::ffi::c_void>()];
        let ioc = libfabric_sys::fi_ioc {
            addr: new as *mut std::ffi::c_void,
            count: 1,
        };
        let compare_ioc = libfabric_sys::fi_ioc {
            addr: current as *mut std::ffi::c_void,
            count: 1,
        };
        let rma_ioc = libfabric_sys::fi_rma_ioc {
            addr: remote_dst_addr as u64,
            count: 1,
            key: remote_key,
        };
        let mut result_ioc = libfabric_sys::fi_ioc {
            addr: result.as_mut_ptr().cast::<std::ffi::c_void>(),
            count: 1,
        };
        let msg = libfabric_sys::fi_msg_atomic {
            msg_iov: &raw const ioc,
            desc: desc.as_mut_ptr(),
            iov_count: 1,
            addr: cg.mapped_addresses[pe],
            rma_iov: &raw const rma_ioc,
            rma_iov_count: 1,
            datatype: rust_type_to_fi_type::<T>().expect("Unsupported type for atomic operation"),
            op: libfabric_sys::fi_op_FI_CSWAP,
            context: ctx,
            data: 0,
        };
        cg.post_ticketed(&cg.get_cnt, || unsafe {
            libfabric_sys::inlined_fi_compare_atomicmsg(
                cg.ep,
                &raw const msg,
                &raw const compare_ioc,
                compare_desc.as_mut_ptr(),
                1,
                &raw mut result_ioc,
                result_desc.as_mut_ptr(),
                1,
                libfabric_sys::FI_COMPLETION as u64,
            )
        });
        ticket
    }

    pub(crate) fn allreduce_inplace_inner<T: 'static>(
        &self,
        op: &AllReduceOp,
        src_and_result: &mut [T],
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        // One pointer for source and destination: a second `&mut` (or a `&`) to the same buffer alongside
        // `src_and_result` would alias it.
        let len = src_and_result.len();
        let ptr = src_and_result.as_mut_ptr();
        self.allreduce_raw(op, ptr.cast_const(), len, ptr, blocking, ticket)
    }

    pub(crate) fn allreduce_inner<T: 'static>(
        &self,
        op: &AllReduceOp,
        src: &[T],
        result: &mut [T],
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        debug_assert!(result.len() >= src.len());
        self.allreduce_raw(
            op,
            src.as_ptr(),
            src.len(),
            result.as_mut_ptr(),
            blocking,
            ticket,
        )
    }

    /// [`Self::allreduce_inner`] into uninitialised storage (C2: the result of a blocking all-reduce is the spare
    /// capacity of its `Vec`, not a zero-filled copy). The provider stores `src.len()` reduced `T`s into `result`;
    /// nothing reads it before the collective completes, after which the caller may treat those elements as initialised.
    pub(crate) fn allreduce_uninit<T: 'static>(
        &self,
        op: &AllReduceOp,
        src: &[T],
        result: &mut [MaybeUninit<T>],
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        assert!(result.len() >= src.len());
        self.allreduce_raw(
            op,
            src.as_ptr(),
            src.len(),
            result.as_mut_ptr().cast::<T>(),
            blocking,
            ticket,
        )
    }

    /// `src` must be valid for `len` reads and `result` for `len` writes of `T` until the collective completes (they may
    /// be the same buffer, for the in-place form); both are only handed to the provider, never accessed here.
    fn allreduce_raw<T: 'static>(
        &self,
        op: &AllReduceOp,
        src: *const T,
        len: usize,
        result: *mut T,
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        // let res = unsafe {&mut *(result as *mut [T] as *mut [OFI])};
        // let buf = unsafe { std::mem::transmute::<&[T], &[OFI]>(src) };
        let cg = &self.ofi.comm_group;
        let mcast_group = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for allreduce");
        cg.post_collective_ctx(blocking, ticket, |ctx| unsafe {
            libfabric_sys::inlined_fi_allreduce(
                cg.ep,
                src.cast(),
                len,
                std::ptr::null_mut(),
                result.cast(),
                std::ptr::null_mut(),
                mcast_group.coll_addr,
                rust_type_to_fi_type::<T>().expect("Unsupported type for allreduce operation"),
                op.into(),
                0,
                ctx,
            )
        });
    }
    // pub(crate) fn reduce_inplace_inner<T: 'static>(
    //     &self,
    //     op: &ReduceOp,
    //     root_pe: Option<usize>,
    //     blocking: bool,
    // )  {
    //     let dst = unsafe {std::slice::from_raw_parts_mut(self.start() as *mut T, self.num_bytes()/std::mem::size_of::<T>())};
    //     // let slice_or_pe = if let Some(root) = root_pe {
    //     //     RootOrSliceMut::NotRoot(root)
    //     // }
    //     // else {
    //     //     RootOrSliceMut::Root(dst)
    //     // };

    //     self.reduce_inner(op, slice_or_pe, blocking)
    // }

    pub(crate) fn allgather_inner<T: 'static>(
        &self,
        src: &[T],
        result: &mut [T],
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        debug_assert!(result.len() >= src.len() * self.num_pes());
        self.allgather_raw(src, result.as_mut_ptr(), blocking, ticket)
    }

    /// [`Self::allgather_inner`] into uninitialised storage (C2, see [`Self::allreduce_uninit`]): the provider stores
    /// `src.len() * num_pes` gathered `T`s into `result`.
    pub(crate) fn allgather_uninit<T: 'static>(
        &self,
        src: &[T],
        result: &mut [MaybeUninit<T>],
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        assert!(result.len() >= src.len() * self.num_pes());
        self.allgather_raw(src, result.as_mut_ptr().cast::<T>(), blocking, ticket)
    }

    /// `result` must be valid for `src.len() * num_pes` writes of `T` until the collective completes; it is only handed
    /// to the provider, never read here.
    fn allgather_raw<T: 'static>(
        &self,
        src: &[T],
        result: *mut T,
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        // LF-COLL2: a small all-gather as a bitwise-OR all-reduce (see `allgather_by_or`, `allgather_algo`)
        let total = std::mem::size_of_val(src) * self.num_pes();
        // (only with the default choice: an explicit LAMELLAR_LIBFABRIC_COLL_MANUAL, `none` included, keeps the
        // provider's own algorithms for everything it does not name)
        if allgather_algo(std::mem::size_of_val(src), self.num_pes()) == AllGatherAlgo::Or
            && crate::env_var::libfabric_coll_manual() == crate::env_var::CollManual::Default
        {
            // SAFETY: forwards this function's contract: `result` is valid for `src.len() * num_pes` writes of `T`,
            // which is `total` bytes, until the collective completes, and is not `src` (which is in this allocation).
            unsafe { self.allgather_by_or(src, result.cast::<u8>(), total, blocking, ticket) };
            return;
        }
        // let res = unsafe {&mut *(result as *mut [T] as *mut [OFI])};
        // let buf = unsafe { std::mem::transmute::<&[T], &[OFI]>(src) };
        let cg = &self.ofi.comm_group;
        let mcast_group = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for allgather");
        cg.post_collective_ctx(blocking, ticket, |ctx| unsafe {
            libfabric_sys::inlined_fi_allgather(
                cg.ep,
                src.as_ptr().cast(),
                src.len(),
                std::ptr::null_mut(),
                result.cast(),
                std::ptr::null_mut(),
                mcast_group.coll_addr,
                rust_type_to_fi_type::<T>().expect("Unsupported type for allgather operation"),
                0,
                ctx,
            )
        });
    }

    /// LF-COLL2: an all-gather of `total` bytes in all (this PE's `src` and every other PE's block of the same size) as
    /// one in-place bitwise-OR all-reduce over `result`.
    ///
    /// The provider's `fi_allgather` is a ring of `P - 1` dependent steps, at every size (2 nodes x 16 PEs: 130-200 us
    /// for 8 B per PE). Its all-reduce is recursive doubling, `log2 P` steps. So `result` is zeroed, this PE's block is
    /// copied to its place (team PE order, as `fi_allgather` lays the blocks out), and the zero-padded buffer is OR-reduced:
    /// every byte is the OR of one PE's byte and zeros, so the result is the gathered bytes exactly, for any `T`. Every
    /// step carries the whole buffer, so this is used only for small all-gathers ([`allgather_algo`]); larger ones run
    /// as the runtime's put/get algorithm (memory regions and arrays on smaller teams) or the provider's ring.
    /// The words are `u64`, `u32` or `u8`, the widest the length and the alignment of `result` allow.
    ///
    /// # Safety
    /// `result` is valid for `total` byte writes until the collective completes and does not overlap `src`; `total` is
    /// `size_of_val(src) * num_pes()`.
    unsafe fn allgather_by_or<T: 'static>(
        &self,
        src: &[T],
        result: *mut u8,
        total: usize,
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        let bytes = std::mem::size_of_val(src);
        // SAFETY: the caller guarantees `total` writable bytes at `result`.
        unsafe { std::ptr::write_bytes(result, 0, total) };
        // SAFETY: this PE's block, at `team_pe() * bytes`, lies inside those `total` bytes (`team_pe() < num_pes()`).
        let dst = unsafe { result.add(self.team_pe() * bytes) };
        // SAFETY: `dst` has `bytes` writable bytes (above), and the caller guarantees `result` is disjoint from `src`.
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr().cast::<u8>(), dst, bytes) };
        let op = AllReduceOp::BitOr;
        let addr = result as usize;
        if total.is_multiple_of(8) && addr.is_multiple_of(std::mem::align_of::<u64>()) {
            #[expect(
                clippy::cast_ptr_alignment,
                reason = "the branch condition checks that `result` is aligned for u64"
            )]
            let words = result.cast::<u64>();
            self.allreduce_raw(&op, words.cast_const(), total / 8, words, blocking, ticket);
        } else if total.is_multiple_of(4) && addr.is_multiple_of(std::mem::align_of::<u32>()) {
            #[expect(
                clippy::cast_ptr_alignment,
                reason = "the branch condition checks that `result` is aligned for u32"
            )]
            let words = result.cast::<u32>();
            self.allreduce_raw(&op, words.cast_const(), total / 4, words, blocking, ticket);
        } else {
            self.allreduce_raw(&op, result.cast_const(), total, result, blocking, ticket);
        }
    }

    pub(crate) fn alltoall_inner<T: 'static>(
        &self,
        src: &[T],
        result: &mut [T],
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        // let res = unsafe {&mut *(result as *mut [T] as *mut [OFI])};
        // let buf = unsafe { std::mem::transmute::<&[T], &[OFI]>(src) };
        let cg = &self.ofi.comm_group;
        let mcast_group = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for alltoall");
        cg.post_collective_ctx(blocking, ticket, |ctx| unsafe {
            libfabric_sys::inlined_fi_alltoall(
                cg.ep,
                src.as_ptr().cast(),
                src.len(),
                std::ptr::null_mut(),
                result.as_mut_ptr().cast(),
                std::ptr::null_mut(),
                mcast_group.coll_addr,
                rust_type_to_fi_type::<T>().expect("Unsupported type for alltoall operation"),
                0,
                ctx,
            )
        });
    }

    pub(crate) fn reduce_inner<T: 'static>(
        &self,
        op: &ReduceOp,
        src: &[T],
        slice_or_pe: RootOrSliceMut<T>,
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        let cg = &self.ofi.comm_group;
        let mcast_group = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for collective reduce");
        let (result, root_pe) = match slice_or_pe {
            RootOrSliceMut::Root(result) => (Some(result), self.team_pe()),
            RootOrSliceMut::NotRoot(root_pe) => (None, root_pe),
        };

        // let buf = unsafe { std::mem::transmute::<&[T], &[OFI]>(src) };
        // A non-root PE has no result buffer; the provider ignores the destination there, so pass `src`'s address. A raw
        // pointer, not a `&mut` made from the shared `src` (that would be two live references to one buffer, one of them
        // unique).
        let res: *mut T = match result {
            Some(res) => res.as_mut_ptr(),
            None => src.as_ptr().cast_mut(),
        };
        cg.post_collective_ctx(blocking, ticket, |ctx| unsafe {
            libfabric_sys::inlined_fi_reduce(
                cg.ep,
                src.as_ptr().cast(),
                src.len(),
                std::ptr::null_mut(),
                res.cast(),
                std::ptr::null_mut(),
                mcast_group.coll_addr,
                cg.mapped_addresses[root_pe],
                rust_type_to_fi_type::<T>().expect("Unsupported type for reduce operation"),
                op.into(),
                0,
                ctx,
            )
        });
    }

    pub(crate) fn gather_inner<T: 'static>(
        &self,
        src: &[T],
        slice_or_pe: RootOrSliceMut<T>,
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        let cg = &self.ofi.comm_group;
        let mcast_group = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for collective reduce");
        let (result, root_pe) = match slice_or_pe {
            RootOrSliceMut::Root(result) => (Some(result), self.team_pe()),
            RootOrSliceMut::NotRoot(root_pe) => (None, root_pe),
        };
        // A non-root PE has no result buffer; the provider ignores the destination there, so pass `src`'s address (a raw
        // pointer, not a `&mut` made from the shared `src`).
        let res: *mut T = match result {
            Some(res) => res.as_mut_ptr(),
            None => src.as_ptr().cast_mut(),
        };
        cg.post_collective_ctx(blocking, ticket, |ctx| unsafe {
            libfabric_sys::inlined_fi_gather(
                cg.ep,
                src.as_ptr().cast(),
                src.len(),
                std::ptr::null_mut(),
                res.cast(),
                std::ptr::null_mut(),
                mcast_group.coll_addr,
                cg.mapped_addresses[root_pe],
                rust_type_to_fi_type::<T>().expect("Unsupported type for gather operation"),
                0,
                ctx,
            )
        });
    }

    pub(crate) fn broadcast_inner<T: 'static>(
        &self,
        root_src: RootSrcOrSliceMut<T>,
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        let cg = &self.ofi.comm_group;
        let mcast_group = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for collective reduce");
        let (result, root_pe, is_root) = match root_src {
            RootSrcOrSliceMut::Root(src) => (src, self.team_pe(), true),
            RootSrcOrSliceMut::NotRoot(result, root_pe) => (result, root_pe, false),
        };
        // libfabric's collective provider overruns the buffer when its length is not a multiple of the group size;
        // `broadcast_padded` goes through a padded copy in that case (see it)
        crate::lamellae::collective::broadcast_padded(
            result,
            self.num_pes(),
            is_root,
            blocking,
            |buf, blocking| {
                cg.post_collective_ctx(blocking, ticket, |ctx| unsafe {
                    libfabric_sys::inlined_fi_broadcast(
                        cg.ep,
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                        std::ptr::null_mut(),
                        mcast_group.coll_addr,
                        cg.mapped_addresses[root_pe],
                        rust_type_to_fi_type::<T>()
                            .expect("Unsupported type for broadcast operation"),
                        0,
                        ctx,
                    )
                })
            },
        );
    }

    pub(crate) fn scatter_inner<T: 'static>(
        &self,
        res: &mut [T],
        src_or_root_pe: RootSrcSliceOrNone<'_, T>,
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        let cg = &self.ofi.comm_group;
        let mcast_group = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for collective reduce");

        let (src, root_pe) = match src_or_root_pe {
            RootSrcSliceOrNone::Root(src) => (src, self.team_pe()),
            RootSrcSliceOrNone::NotRoot(root_pe) => (
                unsafe { std::slice::from_raw_parts(res.as_ptr(), res.len()) },
                root_pe,
            ),
        };

        cg.post_collective_ctx(blocking, ticket, |ctx| unsafe {
            libfabric_sys::inlined_fi_scatter(
                cg.ep,
                src.as_ptr().cast(),
                src.len(),
                std::ptr::null_mut(),
                res.as_mut_ptr().cast(),
                std::ptr::null_mut(),
                mcast_group.coll_addr,
                cg.mapped_addresses[root_pe],
                rust_type_to_fi_type::<T>().expect("Unsupported type for scatter operation"),
                0,
                ctx,
            )
        });
    }

    pub(crate) fn reduce_scatter_inner<T: 'static>(
        &self,
        op: &AllReduceOp,
        src: &[T],
        result: &mut [T],
        blocking: bool,
        ticket: Option<Arc<Ticket>>,
    ) {
        let cg = &self.ofi.comm_group;
        let mcast_group = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for allreduce");
        cg.post_collective_ctx(blocking, ticket, |ctx| unsafe {
            libfabric_sys::inlined_fi_reduce_scatter(
                cg.ep,
                src.as_ptr().cast(),
                src.len(),
                std::ptr::null_mut(),
                result.as_mut_ptr().cast(),
                std::ptr::null_mut(),
                mcast_group.coll_addr,
                rust_type_to_fi_type::<T>().expect("Unsupported type for reduce_scatter operation"),
                op.into(),
                0,
                ctx,
            )
        });
    }

    pub(crate) fn wait(&self) {
        self.ofi.comm_group.wait_all()
    }

    /// Only this PE's puts and gets on the allocation's fabric, not collectives (see `CommAllocInner::wait_rma`).
    pub(crate) fn wait_rma(&self) {
        self.ofi.comm_group.wait_rma()
    }
}

impl Drop for LibfabricAlloc {
    fn drop(&mut self) {
        let fabric_ref_count = self.decrement_fabric_ref_count();
        // if self.print {
        //     println!(
        //         "[{:?}] Dropping LibfabricAlloc: {:x} - {:x} ref_cnt(before drop) {}",
        //         std::thread::current().id(),
        //         self.range.start,
        //         self.range.end,
        //         fabric_ref_count
        //     );
        // }
        debug!(target: "libfabric-sys", "Dropping LibfabricAlloc: {:x} - {:x} ref_cnt(before drop) {}", self.range.start,self.range.end, fabric_ref_count);

        match &self.alloc_table {
            AllocTable::Fabric(alloc_table) => {
                if fabric_ref_count == 2 {
                    debug!(target: "libfabric-sys", "Dropping fabric LibfabricAlloc: {:?}", self);
                    alloc_table.remove_from_alloc(self);
                }
            }
            AllocTable::Runtime(rt_alloc_table, addr, fabric_alloc_table) => {
                let rt_ref_count = self.decrement_rt_ref_count();
                // if self.print {
                //     println!(
                //         "[{:?}, {:?}] Freeing runtime LibfabricAlloc: {:?}",
                //         std::time::Instant::now(),
                //         std::thread::current().id(),
                //         self
                //     );
                // }
                if rt_ref_count == 1 {
                    debug!(target: "libfabric-sys", "Freeing runtime LibfabricAlloc: {:?}",  self);

                    rt_alloc_table.free(*addr).unwrap_or_else(|e| {
                        panic!(
                            "[{:?}] Error removing from runtime alloc table {:x}: {e:?}",
                            std::thread::current().id(),
                            addr
                        )
                    });
                }
                if fabric_ref_count == 2 {
                    debug!(target: "libfabric-sys", "Dropping fabric LibfabricAlloc from rt LibfabricAlloc: {:?}", self);
                    fabric_alloc_table.remove_from_alloc(self);
                }
            }
        }

        if fabric_ref_count == 1 {
            // Fire-and-forget (`blocking=false`) puts/gets hold no ref on this alloc, so
            // one may still be in flight here: drain before the MR is closed and the
            // mapping released (else the NIC touches memory glibc may already reuse).
            // Skipped after teardown, when the endpoint/cntrs are already closed.
            // Only this PE's puts and gets are drained, not collectives: this drop can run as a task inside a wait for a collective
            // (a Darc's cleanup run while the PE waits in one), and waiting here for that same collective would never finish.
            if !self.ofi.teardown_done.load(Ordering::SeqCst) {
                self.ofi.comm_group.wait_rma();
            }
            // Close provider objects before the backing mmap/shared-memory
            // segment is released by field destruction.
            drop(self.mcast_group.take());
            unsafe {
                close_fid("memory region", &raw mut (*self.mr).fid);
                if !self.strict_mr.is_null() {
                    close_fid("memory region", &raw mut (*self.strict_mr).fid);
                }
            }
            // LF-TEARDOWN1: during the world teardown the memory stays mapped until the domain is closed (see
            // `OptOfi::keep_mem_for_teardown`)
            if self.ofi.keep_mem_for_teardown.load(Ordering::SeqCst)
                && !self.ofi.teardown_done.load(Ordering::SeqCst)
            {
                self.ofi.teardown_mem.lock().push(self.mem.clone());
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OneSidedLibfabricAlloc {
    pub(crate) remote_pe: usize,
    pub(crate) alloc: LibfabricAlloc,
}

unsafe impl Send for OneSidedLibfabricAlloc {}
unsafe impl Sync for OneSidedLibfabricAlloc {}

impl OneSidedLibfabricAlloc {
    pub(crate) fn num_bytes(&self) -> usize {
        self.alloc.num_bytes()
    }
    pub(crate) fn start(&self) -> usize {
        self.alloc.start()
    }
    pub(crate) fn sub_alloc(&self, offset: usize, len: usize) -> AllocResult<Self> {
        let sub_alloc = self.alloc.sub_alloc(offset, len)?;
        Ok(OneSidedLibfabricAlloc {
            remote_pe: self.remote_pe,
            alloc: sub_alloc,
        })
    }
}

impl From<OneSidedLibfabricAlloc> for CommAlloc {
    fn from(alloc: OneSidedLibfabricAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::OneSidedLibfabricAlloc(alloc)),
        }
    }
}

// Identical impl also exists in libfabric_basic_lamellae/fabric.rs -- gated out
// here when that backend is also enabled to avoid an E0119 conflicting-impl
// error when both `enable-libfabric-basic` and `enable-libfabric` are
// compiled in together (both wrap the same `libfabric_sys::fi_op` type).
#[cfg(not(feature = "enable-libfabric-basic"))]
impl From<&ReduceOp> for libfabric_sys::fi_op {
    fn from(op: &ReduceOp) -> Self {
        match op {
            ReduceOp::Min => libfabric_sys::fi_op_FI_MIN,
            ReduceOp::Max => libfabric_sys::fi_op_FI_MAX,
            ReduceOp::Sum => libfabric_sys::fi_op_FI_SUM,
            ReduceOp::Prod => libfabric_sys::fi_op_FI_PROD,
            // CollectiveReduceOp::LogicalOr => libfabric_sys::fi_op_FI_LOR,
            // CollectiveReduceOp::LogicalXor => libfabric_sys::fi_op_FI_LXOR,
            // CollectiveReduceOp::LogicalAnd => libfabric_sys::fi_op_FI_LAND,
            ReduceOp::BitOr => libfabric_sys::fi_op_FI_BOR,
            ReduceOp::BitXor => libfabric_sys::fi_op_FI_BXOR,
            ReduceOp::BitAnd => libfabric_sys::fi_op_FI_BAND,
        }
    }
}

#[cfg(not(feature = "enable-libfabric-basic"))]
impl From<&ReduceOp> for &libfabric_sys::fi_op {
    fn from(op: &ReduceOp) -> Self {
        match op {
            ReduceOp::Min => &libfabric_sys::fi_op_FI_MIN,
            ReduceOp::Max => &libfabric_sys::fi_op_FI_MAX,
            ReduceOp::Sum => &libfabric_sys::fi_op_FI_SUM,
            ReduceOp::Prod => &libfabric_sys::fi_op_FI_PROD,
            // CollectiveReduceOp::LogicalOr => &libfabric_sys::fi_op_FI_LOR,
            // CollectiveReduceOp::LogicalXor => &libfabric_sys::fi_op_FI_LXOR,
            // CollectiveReduceOp::LogicalAnd => &libfabric_sys::fi_op_FI_LAND,
            ReduceOp::BitOr => &libfabric_sys::fi_op_FI_BOR,
            ReduceOp::BitXor => &libfabric_sys::fi_op_FI_BXOR,
            ReduceOp::BitAnd => &libfabric_sys::fi_op_FI_BAND,
        }
    }
}
