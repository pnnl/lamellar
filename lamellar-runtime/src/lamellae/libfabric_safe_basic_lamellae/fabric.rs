use crate::lamellae::comm::atomic::AtomicOpType;
use libfabric::{
    av::{AddressVector, AddressVectorBuilder, AvInAddress},
    av_set::AddressVectorSetBuilder,
    cntr::{Counter, CounterBuilder, ReadCntr, WaitCntr},
    comm::{
        atomic::{AtomicCASEp, AtomicFetchEp, AtomicValidEp, AtomicWriteEp},
        collective::{CollectiveAttr, CollectiveEp},
        rma::{ReadEp, WriteEp},
    },
    connless_ep::ConnectionlessEndpoint,
    cq::{CompletionQueue, CompletionQueueBuilder, ReadCq},
    domain::{Domain, DomainBuilder},
    enums::{
        AVOptions, AddressFormat, AtomicOp, CollectiveOp, CollectiveOptions, CompareAtomicOp,
        EndpointType, FetchAtomicOp, HmemIface, JoinOptions, Mode, MrMode, Progress, ReduceOp,
        ResourceMgmt, TrafficClass, TransferOptions,
    },
    ep::{Address, BaseEndpoint, Endpoint, EndpointBuilder},
    eq::{Event, EventQueue, EventQueueBuilder, JoinCompleteEvent, ReadEq},
    fabric::{Fabric, FabricBuilder},
    info::{Info, InfoEntry, libfabric_version},
    infocapsoptions::InfoCaps,
    mcast::{MultiCastGroup, MulticastGroupBuilder},
    mr::{DisabledMemoryRegion, MaybeDisabledMemoryRegion, MemoryRegion, MemoryRegionBuilder},
    *,
};

use crate::{
    lamellae::{
        AllocationType, AtomicOp as LamellarAtomicOp, CollectiveOpKind,
        collective::{
            AllReduceOp, ReduceOp as LamellarReduceOp, RootOrSliceMut, RootSrcOrSliceMut,
            RootSrcSliceOrNone,
        },
        comm::{
            alloc::*,
            error::{AllocError, AllocResult, FabricError, FabricResult},
        },
    },
    lamellar_alloc::{BTreeAlloc, LamellarAlloc},
};

#[cfg(feature = "enable-xpmem")]
use crate::lamellae::shmem_utils::attach_xpmem_peers;
#[cfg(feature = "enable-on-node-shmem")]
use crate::lamellae::shmem_utils::{
    ShmemSegment, attach_shmem_segment, create_xpmem_segment, use_xpmem,
};

use parking_lot::{Mutex, RwLock};
use pmi::pmi::Pmi;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::Poll,
};
use tracing::{debug, trace};

type WaitableEq = libfabric::eq_caps_type!(EqCaps::WAIT);
type WaitableCq = libfabric::cq_caps_type!(CqCaps::WAIT);
type WaitableCntr = libfabric::cntr_caps_type!(CntrCaps::WAIT);
type RmaAtomicCollEp =
    libfabric::info_caps_type!(FabInfoCaps::ATOMIC, FabInfoCaps::RMA, FabInfoCaps::COLL);

enum BarrierImpl {
    Uninit,
    // Collective(MultiCastGroup),
    // Manual(LibfabricSafeBasicAlloc, AtomicUsize),
    Pmi(Arc<dyn Pmi>),
}

#[derive(Clone, Copy)]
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

pub(crate) struct CommGroup {
    mapped_addresses: Vec<MappedAddress>,
    ep: ConnectionlessEndpoint<RmaAtomicCollEp>,
    cq: CompletionQueue<WaitableCq>,
    put_cntr: Counter<WaitableCntr>,
    get_cntr: Counter<WaitableCntr>,
    av: AddressVector,
    eq: EventQueue<WaitableEq>,
    info_entry: Arc<InfoEntry<RmaAtomicCollEp>>,
    put_cnt: AtomicU64,
    get_cnt: AtomicU64,
    coll_cnt_issued: AtomicU64,
    coll_cnt_completed: AtomicU64,
    // Collective completion is matched by count (`coll_cnt_completed >= cnt`), which is only exact with one
    // collective in flight: another thread's collective completing could release a waiter early. So a collective
    // issuer holds this until its collective has been issued (non-blocking) or has completed (blocking). Separate
    // from `lock` so a blocking waiter never holds the lock that other threads need to put, get and flush: those
    // threads can be what another PE is waiting on before it joins the collective.
    coll_lock: Mutex<()>,
    // One `fi_join_collective` in flight per PE, held across issue and the wait for its FI_JOIN_COMPLETE. Separate from
    // `lock` so a join waiter never holds the CQ lock across its whole wait. Without it, concurrent joins on one PE
    // drain the shared EQ and one waiter can consume another's join completion.
    join_lock: Mutex<()>,
    lock: Mutex<()>,
    // rofi_c-style wait ticketing (mirrors rofi_c_lamellae/fabric.rs
    // wait_cnt_cur / wait_cnt_fin / wait_flag). A future takes one ticket on
    // its first poll after issue and keeps it. Whoever wins `wait_flag` runs a
    // full drain (put then get) under `lock`; every ticket <= the winner's is
    // then satisfied for free. Losers return Pending with no FFI at all.
    wait_cnt_cur: AtomicUsize,
    wait_cnt_fin: AtomicUsize,
    wait_flag: AtomicBool,
    contexts_cache: Arc<Mutex<Vec<CachedContext>>>,
    contexts_cache_size: usize,
}

pub(crate) struct CachedContext {
    context: Option<libfabric::Context>,
    cache: Arc<Mutex<Vec<CachedContext>>>,
}

impl Drop for CachedContext {
    fn drop(&mut self) {
        let mut cache = self.cache.lock();
        cache.push(CachedContext {
            context: self.context.take(),
            cache: self.cache.clone(),
        });
    }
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
pub(crate) enum LibfabricSafeBasicMem {
    Mmap(Arc<memmap2::MmapMut>),
    #[cfg(feature = "enable-on-node-shmem")]
    Shmem(Arc<ShmemSegment>),
    External(Arc<ExternalMem>),
}

impl LibfabricSafeBasicMem {
    /// Address of the allocation ref count: `idx` 0 is the fabric count, 1 the runtime count.
    /// Owned memory keeps them `offset` bytes into the allocation; external memory keeps them
    /// beside it so nothing is written outside the registered range.
    fn ref_cnt_ptr(&self, offset: usize, idx: usize) -> *const AtomicUsize {
        match self {
            LibfabricSafeBasicMem::External(ext) => &raw const ext.ref_cnts[idx],
            _ => unsafe { self.as_ptr().add(offset) as *const AtomicUsize },
        }
    }

    fn as_ptr(&self) -> *mut u8 {
        match self {
            LibfabricSafeBasicMem::External(ext) => ext.ptr as *mut u8,
            LibfabricSafeBasicMem::Mmap(mem) => mem.as_ptr().cast_mut(),
            #[cfg(feature = "enable-on-node-shmem")]
            LibfabricSafeBasicMem::Shmem(segment) => segment.base_ptr(),
        }
    }

    fn len(&self) -> usize {
        match self {
            LibfabricSafeBasicMem::External(ext) => ext.len,
            LibfabricSafeBasicMem::Mmap(mem) => mem.len(),
            #[cfg(feature = "enable-on-node-shmem")]
            LibfabricSafeBasicMem::Shmem(segment) => segment.len(),
        }
    }

    #[expect(dead_code)]
    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.as_ptr(), self.len()) }
    }
}

use crate::lamellae::comm::staging_rt::{RtStaging, RtStagingPool};
use std::sync::OnceLock;

/// A staging block for one RDMA operation.
pub(crate) type LibfabricSafeBasicStaging = RtStaging<LibfabricSafeBasicAlloc>;

pub(crate) struct Ofi {
    pub(crate) num_pes: usize,
    pub(crate) my_pe: usize,
    #[cfg(feature = "enable-on-node-shmem")]
    same_node_pes: Vec<bool>,
    #[cfg(feature = "enable-on-node-shmem")]
    disable_on_node_shmem: bool,
    #[cfg(feature = "enable-on-node-shmem")]
    job_id: usize,

    barrier_impl: RwLock<BarrierImpl>,
    /// Multicast groups used by `collective_exchange_mr_info` and by every allocation's
    /// `mcast_group`, one per distinct PE set, joined on first use and reused after. Must be
    /// cached: the coll provider (libfabric 1.22 `prov/coll`) hands out group ids from a fixed
    /// 256-entry per-endpoint mask on `fi_join_collective` and never returns them on
    /// `fi_close`, so a join per allocation exhausts the id space after ~254 allocations
    /// (later joins then all get id 256, and marking it writes one byte past the 32-byte
    /// mask).
    mc_groups: Mutex<HashMap<Vec<usize>, MultiCastGroup>>,
    info_entry: Arc<InfoEntry<RmaAtomicCollEp>>,
    domain: Domain,
    _fabric: Fabric,
    _my_pmi: Arc<dyn Pmi>,
    alloc_manager: Arc<AllocInfoManager>,
    pub(crate) comm_group: CommGroup,
    /// Runtime (rt_alloc) sub-allocation pool, shared by any `LibfabricSafeBasicAlloc`
    /// reachable via its `ofi: Arc<Ofi>` field. Lives here (rather than on
    /// LibfabricSafeBasicComm) so that `LibfabricSafeBasicAlloc`/`OneSidedLibfabricSafeBasicAlloc` --
    /// which have no other path back to LibfabricSafeBasicComm -- can still reach an
    /// already-registered scratch pool (e.g. from inside `get_buffer`).
    ///
    /// NOTE: each `LibfabricSafeBasicAlloc` stored here holds its own `Arc<Ofi>`
    /// clone pointing back at this very `Ofi`, i.e. this field creates a
    /// genuine Arc reference cycle (mirrors the existing `alloc_manager`
    /// cycle broken via `clear_allocs()`). It MUST be `.clear()`-ed during
    /// teardown (see `Drop for LibfabricSafeBasicComm`) or `Ofi` will never be freed.
    pub(crate) runtime_allocs: RwLock<Vec<(LibfabricSafeBasicAlloc, BTreeAlloc)>>,
    /// Registered scratch memory for RDMA ops whose local buffer is plain heap/stack memory, so the provider never
    /// registers such a buffer on the fly (see `comm::staging_rt`). Created on first use; released in teardown.
    staging: OnceLock<RtStagingPool<LibfabricSafeBasicAlloc>>,
    /// Guards `final_teardown` so it runs exactly once no matter who calls
    /// it: LibfabricSafeBasicComm::drop calls it explicitly (on a known-good thread),
    /// and Drop::drop below calls it too as a fallback. PMI barrier calls
    /// are not safe from an arbitrary OS thread, and Rust's implicit
    /// Arc-drop can run on any thread.
    teardown_done: AtomicBool,
}

impl CommGroup {
    fn allocate_context(&self) -> CachedContext {
        let mut cache = self.contexts_cache.lock();
        if let Some(ctx) = cache.pop() {
            ctx
        } else {
            for _ in 0..self.contexts_cache_size - 1 {
                cache.push(CachedContext {
                    context: Some(self.info_entry.allocate_context()),
                    cache: self.contexts_cache.clone(),
                });
            }
            CachedContext {
                context: Some(self.info_entry.allocate_context()),
                cache: self.contexts_cache.clone(),
            }
        }
    }

    fn wait_for_join_event(
        &self,
        ctx: &Context,
    ) -> Result<JoinCompleteEvent, libfabric::error::Error> {
        // The caller holds `join_lock`. `lock` is not held across the wait: joining completes once every PE has joined,
        // and that can depend on other threads of this PE taking `lock`. It is only taken, without blocking, to progress.
        loop {
            let eq_res = self.eq.read();

            match eq_res {
                Ok(event) => {
                    if let Event::JoinComplete(entry) = event
                        && entry.is_context_equal(ctx)
                    {
                        return Ok(entry);
                    }
                }
                Err(err) => {
                    if !matches!(err.kind, libfabric::error::ErrorKind::TryAgain) {
                        return Err(err);
                    }
                }
            }
            if let Some(_lock) = self.lock.try_lock() {
                self.progress()?;
            }
            std::thread::yield_now();
        }
    }

    fn progress(&self) -> Result<(), libfabric::error::Error> {
        let cq_res = self.cq.read(1);

        match cq_res {
            Ok(_) => {
                self.coll_cnt_completed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            Err(err) => {
                if !matches!(err.kind, libfabric::error::ErrorKind::TryAgain) {
                    Err(err)
                } else {
                    Ok(())
                }
            }
        }
    }

    // pub(crate) fn wait_for_completion(&self, ctx: &CachedContext) -> Result<(), libfabric::error::Error> {
    //     let _lock = self.lock.lock();
    //     self.wait_for_completion_inner(ctx.context.as_ref().unwrap())
    // }

    // fn wait_for_completion_inner(&self, ctx: &Context) -> Result<(), libfabric::error::Error> {
    //     loop {
    //         let cq_res = self.cq.read(1);
    //         match cq_res {
    //             Ok(completion) => match completion {
    //                 Completion::Ctx(entries) | Completion::Unspec(entries) => {
    //                     if entries[0].is_op_context_equal(ctx) {
    //                         self.coll_cnt_completed.fetch_add(1, Ordering::SeqCst);
    //                         return Ok(());
    //                     }
    //                     else {
    //                         panic!("got completion for context that does not match expected context");
    //                     }
    //                 }
    //                 Completion::Msg(entries) => {
    //                     if entries[0].is_op_context_equal(ctx) {
    //                         self.coll_cnt_completed.fetch_add(1, Ordering::SeqCst);
    //                         return Ok(());
    //                     }
    //                     else {
    //                         panic!("got completion for context that does not match expected context");
    //                     }
    //                 }
    //                 Completion::Data(entries) => {
    //                     if entries[0].is_op_context_equal(ctx) {
    //                         self.coll_cnt_completed.fetch_add(1, Ordering::SeqCst);
    //                         return Ok(());
    //                     }
    //                     else {
    //                         panic!("got completion for context that does not match expected context");
    //                     }
    //                 }
    //                 Completion::Tagged(entries) => {
    //                     if entries[0].is_op_context_equal(ctx) {
    //                         self.coll_cnt_completed.fetch_add(1, Ordering::SeqCst);
    //                         return Ok(());
    //                     }
    //                     else {
    //                         panic!("got completion for context that does not match expected context");
    //                     }
    //                 }
    //             },
    //             Err(err) => {
    //                 if !matches!(err.kind, libfabric::error::ErrorKind::TryAgain) {
    //                     return Err(err);
    //                 }
    //             }
    //         }
    //         std::thread::yield_now();
    //     }
    // }

    /// Only this PE's puts and gets (the tx and rx counters), not collectives.
    pub(crate) fn wait_rma(&self) -> Result<(), libfabric::error::Error> {
        self.wait_for_tx_cntr()?;
        trace!("wait_rma put done");
        self.wait_for_rx_cntr()?;
        trace!("wait_rma get done");
        Ok(())
    }

    pub(crate) fn wait_all(&self) -> Result<(), libfabric::error::Error> {
        trace!("wait_all");
        self.wait_for_tx_cntr()?;
        trace!("wait_all put done");
        self.wait_for_rx_cntr()?;
        trace!("wait_all get done");
        self.wait_for_collectives()?;
        trace!("wait_all collective done");
        trace!("wait_all done");
        Ok(())
    }

    fn wait_for_tx_cntr(&self) -> Result<(), libfabric::error::Error> {
        self.wait_for_cntr(&self.put_cnt, &self.put_cntr, "tx")
    }

    fn wait_for_rx_cntr(&self) -> Result<(), libfabric::error::Error> {
        self.wait_for_cntr(&self.get_cnt, &self.get_cntr, "rx")
    }

    fn wait_for_collectives(&self) -> Result<(), libfabric::error::Error> {
        // The lock is only held around each progress() call, never across the wait: a collective completes once every PE
        // has joined it, and joining can depend on another thread of this PE taking the lock (to put or flush), so
        // holding it here deadlocks with a PE that is still waiting on such a thread.
        let mut prev_expected_cnt = self.coll_cnt_issued.load(Ordering::SeqCst);
        let mut old_cnt = self.coll_cnt_completed.load(Ordering::SeqCst);
        let mut expected_cnt = self.coll_cnt_issued.load(Ordering::SeqCst);
        let mut cur_cnt = self.coll_cnt_completed.load(Ordering::SeqCst);
        // trace!(
        //         "{dir} before.  expected_cnt {expected_cnt} prev_expected_cnt {prev_expected_cnt} cur_cnt {} old_cnt {old_cnt} ",
        //         cntr.read(),
        //     );
        // let mut timer = std::time::Instant::now();
        // drop(_guard);

        while cur_cnt < expected_cnt || prev_expected_cnt < expected_cnt || cur_cnt != old_cnt {
            prev_expected_cnt = expected_cnt;
            old_cnt = cur_cnt;
            let _ = {
                let _lock = self.lock.lock();
                self.progress()
            };
            while self.coll_cnt_completed.load(Ordering::SeqCst)
                < self.coll_cnt_issued.load(Ordering::SeqCst)
            {
                let progressed = {
                    let _lock = self.lock.lock();
                    self.progress()
                };
                if let Err(err) = progressed {
                    match err.kind {
                        libfabric::error::ErrorKind::TryAgain => {}
                        _ => return Err(err),
                    }
                }
                crate::lamellae::comm::blocking_progress();
                std::thread::yield_now();
            }

            cur_cnt = self.coll_cnt_completed.load(Ordering::SeqCst);
            expected_cnt = self.coll_cnt_issued.load(Ordering::SeqCst);
            std::thread::yield_now();
        }

        Ok(())
    }

    fn wait_for_cntr(
        &self,
        pending: &AtomicU64,
        cntr: &Counter<WaitableCntr>,
        dir: &str,
    ) -> Result<(), libfabric::error::Error> {
        let _lock = self.lock.lock();
        let mut prev_expected_cnt = pending.load(Ordering::SeqCst);
        let mut old_cnt = cntr.read();
        let mut expected_cnt = pending.load(Ordering::SeqCst);
        let mut cur_cnt = old_cnt;
        trace!(
            "{dir} before.  expected_cnt {expected_cnt} prev_expected_cnt {prev_expected_cnt} cur_cnt {} old_cnt {old_cnt} ",
            cntr.read(),
        );
        // let mut timer = std::time::Instant::now();
        // drop(_guard);

        while cur_cnt < expected_cnt || prev_expected_cnt < expected_cnt || cur_cnt != old_cnt {
            prev_expected_cnt = expected_cnt;
            old_cnt = cur_cnt;
            // AUDIT-SBWAIT1: this loop dropped every error but a timeout and waited again with no timeout, holding the
            // PE-wide lock, so one failed operation hung the PE: a failed op never counts as a success, so the counter
            // never reaches `pending`. Now a CQ error entry (from `progress`), an operation counted as failed on this
            // counter, and any `fi_cntr_wait` error except a timeout end the wait with that error, which the callers
            // already report (`try_wait` panics with it). The error count is read before every wait because
            // `fi_cntr_wait` only notices errors that arrive while it waits. All of it runs only while ops are
            // outstanding; a wait that finds everything complete does not enter the loop.
            self.progress()?;
            if cntr.readerr() != 0 {
                return Err(libfabric::error::Error {
                    c_err: libc::EIO.unsigned_abs(), // FI_EIO is the errno value
                    kind: libfabric::error::ErrorKind::IoError,
                });
            }
            let wait_result = cntr.wait(prev_expected_cnt as u64, -1);

            match wait_result {
                Ok(()) => {}
                Err(err) if matches!(err.kind, libfabric::error::ErrorKind::TimedOut) => {
                    self.progress()?;
                }
                Err(err) => return Err(err),
            }

            cur_cnt = cntr.read();
            expected_cnt = pending.load(Ordering::SeqCst);
            std::thread::yield_now();
        }
        trace!(
            target: "libfabric",
            "{dir} after.   expected_cnt {expected_cnt} prev_expected_cnt {prev_expected_cnt} cur_cnt {} old_cnt {old_cnt} ",
            cntr.read(),
        );
        // }
        Ok(())
    }

    // Non-blocking, single-poll check. `cntr` is a bulk completion COUNT shared by every
    // issuer on this CommGroup, not a per-request handle, so completion order across issuers
    // is not guaranteed. Must read `cntr` (completions) first, then `pending` (issued count)
    // second, fresh every call: since `pending` only grows, sampling it strictly after the
    // cntr read guarantees the target is >= true issued-count at read time, so `completed >=
    // issued` proves every op issued as of this call (including this poll's own, since it was
    // issued before this call started) has completed — regardless of completion order. Never
    // cache/persist `pending` across polls and compare a stale target to a fresh cntr read.
    // Direct port of RofiCAlloc::try_wait. `my_cnt_val` is the caller's ticket:
    // None on first call (take one now), Some while still outstanding. On
    // return, None means satisfied. The winner's `rofi_c_wait()` equivalent is
    // the existing blocking drain (put wait_all, then get wait_all), each under
    // the single CommGroup `lock`, matching rofi_wait_internal's
    // put_wait_all -> get_wait_all under rofi->lock.
    fn try_wait(&self, my_cnt_val: &mut Option<usize>) {
        let my_cnt = match my_cnt_val {
            Some(cnt) => *cnt,
            None => self.wait_cnt_cur.fetch_add(1, Ordering::SeqCst),
        };
        if self
            .wait_flag
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            *my_cnt_val = Some(my_cnt);
        } else {
            if my_cnt > self.wait_cnt_fin.load(Ordering::SeqCst) {
                if let Err(e) = self.wait_for_tx_cntr() {
                    panic!("Error in tx wait: {:?}", e);
                }
                if let Err(e) = self.wait_for_rx_cntr() {
                    panic!("Error in rx wait: {:?}", e);
                }
                self.wait_cnt_fin.fetch_max(my_cnt, Ordering::SeqCst);
            }
            *my_cnt_val = None;
            self.wait_flag.store(false, Ordering::SeqCst);
        }
    }

    // Same fresh-read-order requirement as poll_wait_for_cntr: completed-count first,
    // issued-count second.
    fn poll_wait_for_collectives(&self) -> Poll<()> {
        if let Some(_lock) = self.lock.try_lock()
            && let Err(e) = self.progress()
        {
            panic!("Error in progress: {:?}", e);
        }
        let completed = self.coll_cnt_completed.load(Ordering::SeqCst);
        let issued = self.coll_cnt_issued.load(Ordering::SeqCst);
        if completed >= issued {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    fn post_collective(
        &self,
        blocking: bool,
        mut fun: impl FnMut() -> Result<(), libfabric::error::Error>,
    ) -> Result<(), libfabric::error::Error> {
        // `lock` is only held to post and around each progress(), never across the wait for the collective: it
        // completes once every PE has joined, and joining can depend on another thread of this PE taking `lock`.
        let mut coll_guard = Some(self.coll_lock.lock());
        let cnt = self.coll_cnt_issued.fetch_add(1, Ordering::SeqCst) + 1;
        loop {
            let posted = {
                let _lock = self.lock.lock();
                match fun() {
                    Ok(_) => true,
                    Err(error) => {
                        if matches!(error.kind, libfabric::error::ErrorKind::TryAgain) {
                            self.progress()?;
                            false
                        } else {
                            return Err(error);
                        }
                    }
                }
            };
            if posted {
                break;
            }
            std::thread::yield_now();
        }
        if !blocking {
            coll_guard.take();
        }
        if blocking {
            loop {
                if self.coll_cnt_completed.load(Ordering::SeqCst) >= cnt {
                    break;
                }
                {
                    let _lock = self.lock.lock();
                    self.progress()?;
                }
                std::thread::yield_now();
            }
        }
        Ok(())
    }

    fn post_put(
        &self,
        blocking: bool,
        mut fun: impl FnMut() -> Result<(), libfabric::error::Error>,
    ) -> Result<u64, libfabric::error::Error> {
        let _lock = self.lock.lock();
        self.put_cnt
            .fetch_max(self.put_cntr.read(), Ordering::SeqCst);
        loop {
            match fun() {
                Ok(_) => break,
                Err(error) => {
                    if matches!(error.kind, libfabric::error::ErrorKind::TryAgain) {
                        // trace!("need to progress, retrying put");
                        self.progress()?;
                    } else {
                        return Err(error);
                    }
                }
            }
        }
        trace!("done posting put");
        let cnt = self.put_cnt.fetch_add(1, Ordering::SeqCst) + 1;
        if blocking {
            self.put_cntr.wait(cnt, -1)?;
        }
        Ok(cnt)
    }

    fn post_get(
        &self,
        blocking: bool,
        mut fun: impl FnMut() -> Result<(), libfabric::error::Error>,
    ) -> Result<u64, libfabric::error::Error> {
        let _lock = self.lock.lock();
        let old_cnt = self
            .get_cnt
            .fetch_max(self.get_cntr.read(), Ordering::SeqCst);
        // let old_cnt = self.get_cnt.load(Ordering::SeqCst);
        loop {
            match fun() {
                Ok(_) => break,
                Err(error) => {
                    if matches!(error.kind, libfabric::error::ErrorKind::TryAgain) {
                        self.progress()?;
                        // std::thread::yield_now();
                    } else {
                        return Err(error);
                    }
                }
            }
        }
        let new_cnt = self.get_cnt.fetch_add(1, Ordering::SeqCst) + 1;
        trace!(target: "libfabric", "done posting get {} {}", old_cnt, new_cnt);

        if blocking {
            self.get_cntr.wait(new_cnt, -1)?;
        }

        Ok(new_cnt)
    }
}

impl std::fmt::Debug for Ofi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ofi")
            .field("num_pes", &self.num_pes)
            .field("my_pe", &self.my_pe)
            .finish()
    }
}

impl Ofi {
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
            let ranks_on_node = my_pmi.ranks_on_node(my_pmi.node());
            if !ranks_on_node.is_empty() {
                for pe in ranks_on_node {
                    if pe < same_node_pes.len() {
                        same_node_pes[pe] = true;
                    }
                }
            }
        }
        #[cfg(feature = "enable-on-node-shmem")]
        crate::lamellae::shmem_utils::set_pes_on_node(same_node_pes.iter().filter(|b| **b).count());
        #[cfg(feature = "enable-on-node-shmem")]
        let job_id = my_pmi.job_id();

        // trace!("Using PMI my_pe {} num_pes {}",my_pmi.rank(), num_pes);

        let info_tx_attr = Info::new(&libfabric_version())
            .enter_hints()
            .caps(InfoCaps::new().rma().atomic().collective())
            .mode(Mode::new().context())
            .enter_ep_attr()
            .type_(EndpointType::Rdm)
            .leave_ep_attr()
            .enter_domain_attr()
            .mr_mode(
                MrMode::new().prov_key().allocated().virt_addr(), // .local()
                                                                  // .endpoint()
                                                                  // .raw(),
            )
            .resource_mgmt(ResourceMgmt::Enabled)
            .data_progress(Progress::Manual)
            .leave_domain_attr()
            .enter_tx_attr()
            .traffic_class(TrafficClass::LowLatency);
        let info = info_tx_attr
            .op_flags(TransferOptions::new().delivery_complete())
            .leave_tx_attr()
            .enter_rx_attr()
            .leave_rx_attr()
            .addr_format(AddressFormat::Unspec)
            .leave_hints()
            .get()
            .map_err(|e| FabricError::InitError(e.c_err))?;

        // trace!("Found the following providers");
        let info_entry = info
            .into_iter()
            .find(|e| {
                if let Some(prov) = provider {
                    if let Some(dom) = domain {
                        e.fabric_attr().prov_name().split(';').any(|s| s == prov)
                            && e.domain_attr().name().split(';').any(|s| s == dom)
                    } else {
                        e.fabric_attr().prov_name().split(';').any(|s| s == prov)
                    }
                } else {
                    if let Some(dom) = domain {
                        e.domain_attr().name().split(';').any(|s| s == dom)
                    } else {
                        eprintln!("Warning: No provider/domain requested");
                        true
                    }
                }
            })
            .expect(&format!(
                "Error! No provider with name {:?} / domain {:?} was found",
                provider, domain
            ));
        crate::lamellae::record_libfabric_provider(info_entry.fabric_attr().prov_name());
        //trace!("Using provider: {:?}", info_entry);

        let fabric = FabricBuilder::new()
            .build(&info_entry)
            .map_err(|e| FabricError::InitError(e.c_err))?;

        let domain = DomainBuilder::new(&fabric, &info_entry)
            .build()
            .map_err(|e| FabricError::InitError(e.c_err))?;
        let mut coll_attr = CollectiveAttr::<()>::new();
        domain
            .query_collective::<()>(CollectiveOp::AllGather, &mut coll_attr)
            .map_err(|e| FabricError::InitError(e.c_err))?;

        let info_entry = Arc::new(info_entry);

        let eq = EventQueueBuilder::new(&fabric)
            .build()
            .map_err(|e| FabricError::InitError(e.c_err))?;

        let cq = CompletionQueueBuilder::new()
            .format(libfabric::enums::CqFormat::Context)
            .size(info_entry.rx_attr().size())
            .build(&domain)
            .map_err(|e| FabricError::InitError(e.c_err))?;

        let av = AddressVectorBuilder::new()
            .build(&domain)
            .map_err(|e| FabricError::InitError(e.c_err))?;

        let put_cntr = CounterBuilder::new()
            .build(&domain)
            .map_err(|e| FabricError::InitError(e.c_err))?;
        let get_cntr = CounterBuilder::new()
            .build(&domain)
            .map_err(|e| FabricError::InitError(e.c_err))?; //

        let ep = EndpointBuilder::new(&info_entry)
            .build_with_shared_cq(&domain, &cq, true)
            // .build_scalable(&domain)
            .map_err(|e| FabricError::InitError(e.c_err))?;
        let ep = match ep {
            Endpoint::ConnectionOriented(_) => {
                panic!("Verbs should be connectionless, I think")
            }
            Endpoint::Connectionless(ep) => ep,
        };

        ep.bind_cntr()
            .write()
            .cntr(&put_cntr)
            .map_err(|e| FabricError::InitError(e.c_err))?;

        ep.bind_cntr()
            .read()
            .cntr(&get_cntr)
            .map_err(|e| FabricError::InitError(e.c_err))?;

        ep.bind_eq(&eq)
            .map_err(|e| FabricError::InitError(e.c_err))?;

        let ep = ep
            .enable(&av)
            .map_err(|e| FabricError::InitError(e.c_err))?;

        let address = ep.getname().map_err(|e| FabricError::InitError(e.c_err))?;
        let address_bytes = address.as_bytes();

        my_pmi.put(&format!("epname"), address_bytes).unwrap();
        my_pmi.exchange().unwrap();

        let unmapped_addresses: Vec<_> = my_pmi
            .ranks()
            .iter()
            .map(|r| {
                let addr = my_pmi.get(&format!("epname"), &r).unwrap();
                unsafe { Address::from_bytes(&addr) }
            })
            .collect();

        let mapped_addresses = av
            .insert(AvInAddress::Encoded(&unmapped_addresses), AVOptions::new())
            .map_err(|e| FabricError::InitError(e.c_err))?;
        let mapped_addresses: Vec<MappedAddress> =
            mapped_addresses.into_iter().map(|a| a.unwrap()).collect();

        let contexts_cache_size = 10;
        let contexts = Arc::new(Mutex::new(Vec::with_capacity(contexts_cache_size)));
        for _ in 0..contexts_cache_size {
            contexts.lock().push(CachedContext {
                context: Some(info_entry.allocate_context()),
                cache: contexts.clone(),
            });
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
            info_entry: info_entry.clone(),
            put_cnt: AtomicU64::new(0),
            get_cnt: AtomicU64::new(0),
            lock: Mutex::new(()),
            coll_lock: Mutex::new(()),
            join_lock: Mutex::new(()),
            // Starts at 1, not 0: try_wait's elect-one-waiter check is `my_cnt > fin`. If both
            // started at 0, ticket #0 would see 0 > 0 == false and skip the real cntr wait,
            // returning as already-covered before anything had actually drained.
            wait_cnt_cur: AtomicUsize::new(1),
            wait_cnt_fin: AtomicUsize::new(0),
            wait_flag: AtomicBool::new(false),
            contexts_cache: contexts,
            contexts_cache_size,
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
            _my_pmi: my_pmi.clone(),
            info_entry,
            _fabric: fabric,
            domain,
            alloc_manager: Arc::new(alloc_manager),
            barrier_impl: RwLock::new(BarrierImpl::Pmi(my_pmi)),
            mc_groups: Mutex::new(HashMap::new()),
            comm_group,
            runtime_allocs: RwLock::new(Vec::new()),
            staging: OnceLock::new(),
            teardown_done: AtomicBool::new(false),
        });

        // ofi.init_barrier()?;

        Ok(ofi)
    }

    fn atomic_avail_inner<T: AsFiType>(&self) -> bool {
        let cg = &self.comm_group;
        unsafe {
            cg.ep.atomicvalid::<T>(AtomicOp::Sum).is_ok()
                && cg
                    .ep
                    .fetch_atomicvalid::<T>(FetchAtomicOp::AtomicRead)
                    .is_ok()
                && cg
                    .ep
                    .compare_atomicvalid::<T>(CompareAtomicOp::Cswap)
                    .is_ok()
        }
    }

    fn atomic_op_avail_inner<T: AsFiType>(&self, op: AtomicOpKind) -> bool {
        let cg = &self.comm_group;
        unsafe {
            match op {
                AtomicOpKind::Min => {
                    cg.ep.atomicvalid::<T>(AtomicOp::Min).is_ok()
                        && cg.ep.fetch_atomicvalid::<T>(FetchAtomicOp::Min).is_ok()
                }
                AtomicOpKind::Max => {
                    cg.ep.atomicvalid::<T>(AtomicOp::Max).is_ok()
                        && cg.ep.fetch_atomicvalid::<T>(FetchAtomicOp::Max).is_ok()
                }
                AtomicOpKind::Sum => {
                    cg.ep.atomicvalid::<T>(AtomicOp::Sum).is_ok()
                        && cg.ep.fetch_atomicvalid::<T>(FetchAtomicOp::Sum).is_ok()
                }
                AtomicOpKind::Prod => {
                    cg.ep.atomicvalid::<T>(AtomicOp::Prod).is_ok()
                        && cg.ep.fetch_atomicvalid::<T>(FetchAtomicOp::Prod).is_ok()
                }
                AtomicOpKind::BitOr => {
                    cg.ep.atomicvalid::<T>(AtomicOp::Bor).is_ok()
                        && cg.ep.fetch_atomicvalid::<T>(FetchAtomicOp::Bor).is_ok()
                }
                AtomicOpKind::BitXor => {
                    cg.ep.atomicvalid::<T>(AtomicOp::Bxor).is_ok()
                        && cg.ep.fetch_atomicvalid::<T>(FetchAtomicOp::Bxor).is_ok()
                }
                AtomicOpKind::BitAnd => {
                    cg.ep.atomicvalid::<T>(AtomicOp::Band).is_ok()
                        && cg.ep.fetch_atomicvalid::<T>(FetchAtomicOp::Band).is_ok()
                }
                AtomicOpKind::Read => cg
                    .ep
                    .fetch_atomicvalid::<T>(FetchAtomicOp::AtomicRead)
                    .is_ok(),
                AtomicOpKind::Write => {
                    cg.ep.atomicvalid::<T>(AtomicOp::AtomicWrite).is_ok()
                        && cg
                            .ep
                            .fetch_atomicvalid::<T>(FetchAtomicOp::AtomicWrite)
                            .is_ok()
                }
                AtomicOpKind::Cas => cg
                    .ep
                    .compare_atomicvalid::<T>(CompareAtomicOp::Cswap)
                    .is_ok(),
            }
        }
    }

    #[expect(dead_code)]
    fn allocate_context(&self) -> CachedContext {
        self.comm_group.allocate_context()
    }

    pub(crate) fn atomic_avail<T: 'static>(&self) -> bool {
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
            AtomicOpType::Min => AtomicOpKind::Min,
            AtomicOpType::Max => AtomicOpKind::Max,
            AtomicOpType::Sum => AtomicOpKind::Sum, // Sub is a Sum of the negated value
            AtomicOpType::Prod => AtomicOpKind::Prod,
            AtomicOpType::BitOr => AtomicOpKind::BitOr,
            AtomicOpType::BitXor => AtomicOpKind::BitXor,
            AtomicOpType::BitAnd => AtomicOpKind::BitAnd,
            AtomicOpType::Read => AtomicOpKind::Read,
            AtomicOpType::Write => AtomicOpKind::Write,
            AtomicOpType::Cas => AtomicOpKind::Cas,
            AtomicOpType::FetchMin => AtomicOpKind::Min,
            AtomicOpType::FetchMax => AtomicOpKind::Max,
            AtomicOpType::FetchSum => AtomicOpKind::Sum,
            AtomicOpType::FetchProd => AtomicOpKind::Prod,
            AtomicOpType::FetchBitOr => AtomicOpKind::BitOr,
            AtomicOpType::FetchBitXor => AtomicOpKind::BitXor,
            AtomicOpType::FetchBitAnd => AtomicOpKind::BitAnd,
        };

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
        match op {
            CollectiveOpKind::Barrier => self.barrier_avail(),
            CollectiveOpKind::AllToAll => {
                self.collective_data_op_avail::<T>(CollectiveOp::AllToAll, None)
            }
            CollectiveOpKind::Broadcast => {
                self.collective_data_op_avail::<T>(CollectiveOp::Broadcast, None)
            }
            CollectiveOpKind::AllGather => {
                self.collective_data_op_avail::<T>(CollectiveOp::AllGather, None)
            }
            CollectiveOpKind::Gather => {
                self.collective_data_op_avail::<T>(CollectiveOp::Gather, None)
            }
            CollectiveOpKind::AllReduce(reduce_op) => {
                self.collective_data_op_avail::<T>(CollectiveOp::AllReduce, Some(reduce_op))
            }
            CollectiveOpKind::Reduce(reduce_op) => {
                self.collective_data_op_avail::<T>(CollectiveOp::Reduce, Some(reduce_op))
            }
            CollectiveOpKind::ReduceScatter(reduce_op) => {
                self.collective_data_op_avail::<T>(CollectiveOp::ReduceScatter, Some(reduce_op))
            }
            CollectiveOpKind::Scatter => {
                self.collective_data_op_avail::<T>(CollectiveOp::Scatter, None)
            }
        }
    }

    pub(crate) fn barrier_avail(&self) -> bool {
        self.domain
            .query_collective(CollectiveOp::Barrier, &mut CollectiveAttr::<()>::new())
            .is_ok()
    }

    fn collective_data_op_avail<T: 'static>(
        &self,
        data_op: CollectiveOp,
        reduce_op: Option<LamellarReduceOp>,
    ) -> bool {
        let id = std::any::TypeId::of::<T>();
        if id == std::any::TypeId::of::<u8>() {
            let mut attr = CollectiveAttr::<u8>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<u16>() {
            let mut attr = CollectiveAttr::<u16>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<u32>() {
            let mut attr = CollectiveAttr::<u32>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<u64>() {
            let mut attr = CollectiveAttr::<u64>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<u128>() {
            let mut attr = CollectiveAttr::<u128>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<i8>() {
            let mut attr = CollectiveAttr::<i8>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<i16>() {
            let mut attr = CollectiveAttr::<i16>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<i32>() {
            let mut attr = CollectiveAttr::<i32>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<i64>() {
            let mut attr = CollectiveAttr::<i64>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<i128>() {
            let mut attr = CollectiveAttr::<i128>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<usize>() {
            let mut attr = CollectiveAttr::<usize>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<isize>() {
            let mut attr = CollectiveAttr::<isize>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<f32>() {
            let mut attr = CollectiveAttr::<f32>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else if id == std::any::TypeId::of::<f64>() {
            let mut attr = CollectiveAttr::<f64>::new();
            attr = if let Some(reduce_op) = reduce_op {
                attr.op((&reduce_op).into())
            } else {
                attr
            };
            self.domain.query_collective(data_op, &mut attr).is_ok()
        } else {
            false
        }
    }

    /// Returns the cached multicast group for `pes`, joining it on first use. Allocations must
    /// go through this rather than `create_mc_group`: see `mc_groups` (cid exhaustion).
    fn cached_mc_group(&self, pes: &[usize]) -> Result<MultiCastGroup, libfabric::error::Error> {
        let mut groups = self.mc_groups.lock();
        if let Some(mc) = groups.get(pes) {
            return Ok(mc.clone());
        }
        let mc = self.create_mc_group(pes)?;
        groups.insert(pes.to_vec(), mc.clone());
        Ok(mc)
    }

    fn create_mc_group(&self, pes: &[usize]) -> Result<MultiCastGroup, libfabric::error::Error> {
        // trace!("Creating MC group of len: {}", pes.len());
        let cg = &self.comm_group;
        let mut av_set = AddressVectorSetBuilder::new_from_range(
            &cg.av,
            &cg.mapped_addresses[pes[0]],
            &cg.mapped_addresses[pes[0]],
            1,
        )
        .count(pes.len())
        .build()
        .unwrap();

        for pe in pes.iter().skip(1) {
            av_set.insert(&cg.mapped_addresses[*pe]).unwrap();
        }

        let mut cached_ctx = cg.allocate_context();
        let ctx = cached_ctx.context.as_mut().unwrap();
        // One join in flight per PE: held across issue and the wait.
        let _join_guard = cg.join_lock.lock();
        // Keep pending-group destruction outside cg.lock, including on join failure.
        let pending;
        let mc = {
            let _lock = cg.lock.lock();
            pending = MulticastGroupBuilder::from_av_set(&av_set).build();
            pending
                .join_collective_with_context(&cg.ep, JoinOptions::new(), ctx)
                .unwrap()
        };
        drop(pending);
        let join_event = cg.wait_for_join_event(&ctx).unwrap();
        let mc = mc.join_complete(join_event);
        // trace!("Done Creating MC group");

        Ok(mc)
    }

    fn collective_exchange_mr_info(
        &self,
        pes: &[usize],
        mem: &[u8],
        mr: &MemoryRegion,
    ) -> Result<HashMap<usize, RemoteMemAddressInfo>, libfabric::error::Error> {
        let mc = self.cached_mc_group(&pes)?;
        let cg = &self.comm_group;

        let mut mem_info = MemAddressInfo::from_slice(mem, 0, &mr.key().unwrap(), &self.info_entry);

        let mut mem_info_bytes = mem_info.to_bytes_mut();
        let mut all_mem_info_bytes = vec![0u8; mem_info_bytes.len() * pes.len()];

        cg.post_collective(true, || {
            cg.ep.allgather(
                &mut mem_info_bytes,
                None,
                &mut all_mem_info_bytes,
                None,
                &mc,
                CollectiveOptions::new(),
            )
        })?;
        let all_mem_info: HashMap<_, _> = all_mem_info_bytes
            .chunks_exact(std::mem::size_of::<MemAddressInfo>())
            .enumerate()
            .map(|(pe, chunk)| {
                let mem_info = unsafe { MemAddressInfo::from_bytes(chunk) };
                let rem_mem_info = mem_info
                    .into_remote_info(&self.domain)
                    .expect("Failed to convert MemAddressInfo to RemoteMemAddressInfo");
                trace!(target: "libfabric",
                    "PE {}: RemoteMemAddressInfo: {:?} {:?} ",
                    pes[pe],
                    rem_mem_info.mem_address(),
                    rem_mem_info.mem_len()
                );

                (pes[pe], rem_mem_info)
            })
            .collect();

        Ok(all_mem_info)
    }

    /// A second, tiny allgather that hands every PE the `u64` token of every other PE (the xpmem segid; 0 = nothing).
    /// `MemAddressInfo` has a fixed layout in the libfabric crate, so the token cannot ride in that slot.  Whether this is
    /// called depends only on the `enable-xpmem` build feature and the (global) config, so all PEs call it together.
    #[cfg(feature = "enable-xpmem")]
    fn collective_exchange_tokens(
        &self,
        pes: &[usize],
        token: u64,
    ) -> Result<Vec<u64>, libfabric::error::Error> {
        let mc = self.cached_mc_group(pes)?;
        let cg = &self.comm_group;
        let mut mine_arr = token.to_ne_bytes();
        let mut mine: &mut [u8] = &mut mine_arr;
        let mut all = vec![0u8; 8 * pes.len()];
        cg.post_collective(true, || {
            cg.ep.allgather(
                &mut mine,
                None,
                &mut all,
                None,
                &mc,
                CollectiveOptions::new(),
            )
        })?;
        Ok(all
            .chunks_exact(8)
            .map(|c| u64::from_ne_bytes(c.try_into().unwrap()))
            .collect())
    }

    // #[allow(dead_code)]
    // fn init_barrier(self: &Arc<Ofi>) -> FabricResult<()> {
    //     let mut coll_attr = CollectiveAttr::<()>::new();

    //     if self
    //         .domain
    //         .query_collective::<()>(CollectiveOp::Barrier, &mut coll_attr)
    //         .is_err()
    //         || true
    //     {
    //         let all_pes: Vec<_> = (0..self.num_pes).collect();
    //         let barrier_size = all_pes.len() * std::mem::size_of::<usize>();
    //         let barrier_addr = self
    //             .sub_alloc(&all_pes, barrier_size, std::mem::align_of::<usize>())
    //             .map_err(|e| {
    //                 if let AllocError::FabricAllocationError(err_no) = e {
    //                     FabricError::BarrierError(err_no as u32)
    //                 } else {
    //                     FabricError::BarrierError(u32::MAX)
    //                 }
    //             })?;

    //         *self.barrier_impl.write() = BarrierImpl::Manual(barrier_addr, AtomicUsize::new(0));
    //         Ok(())
    //     } else {
    //         let all_pes: Vec<_> = (0..self.num_pes).collect();
    //         *self.barrier_impl.write() = BarrierImpl::Collective(
    //             self.create_mc_group(&all_pes)
    //                 .map_err(|e| FabricError::BarrierError(e.c_err))?,
    //         );
    //         Ok(())
    //     }
    // }

    pub(crate) fn clear_barrier(&self) {
        let mut barrier_impl = self.barrier_impl.write();
        *barrier_impl = BarrierImpl::Uninit;
        self.mc_groups.lock().clear();
    }

    pub(crate) fn alloc(
        self: &Arc<Ofi>,
        size: usize,
        alloc: AllocationType,
        align: usize,
    ) -> AllocResult<LibfabricSafeBasicAlloc> {
        match alloc {
            AllocationType::Sub(pes) => self.sub_alloc(&pes, size, align),
            AllocationType::Global => self.full_alloc(size, align),
            _ => return Err(AllocError::UnexpectedAllocationType(alloc)),
        }
    }

    /// Non-collective: sub-allocates from the pool of already-mmap'd,
    /// already-registered `runtime_allocs` entries (created once,
    /// collectively, at startup / via `alloc_pool()`). Safe to call from a
    /// single PE without any other PE's participation. Returns
    /// `Err(AllocError::OutOfMemoryError)` if no pool entry has room --
    /// callers must not treat this as fatal, only as "pool exhausted, fall
    /// back to some other allocation strategy."
    pub(crate) fn rt_alloc(
        self: &Arc<Ofi>,
        size: usize,
        align: usize,
    ) -> AllocResult<LibfabricSafeBasicAlloc> {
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
                    "new rt alloc (Ofi pool): 0x{:x}-0x{:x} {} {} {:?}",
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

    /// Registered scratch memory for an RDMA op whose local buffer would
    /// otherwise be plain heap/stack memory. With verbs;ofi_rxm the provider
    /// registers such buffers on the fly through the MR cache, and a cached
    /// entry can go stale when the heap range is recycled -- a GET then lands
    /// in old physical pages. A sub-range of our already-registered pool is a
    /// pure cache hit, so staging removes both the staleness and the per-op
    /// registration cost.
    ///
    /// `None` means "use the caller's own buffer" (staging disabled, empty
    /// op, or pool exhausted after letting in-flight ops drain).
    pub(crate) fn staging_alloc(
        self: &Arc<Ofi>,
        bytes: usize,
        align: usize,
    ) -> Option<LibfabricSafeBasicStaging> {
        let pool = self.staging.get_or_init(|| {
            let ofi = Arc::downgrade(self);
            RtStagingPool::new("libfabric", move |len, align| {
                let alloc = ofi.upgrade()?.rt_alloc(len, align).ok()?;
                Some((alloc.start(), alloc))
            })
        });
        pool.alloc(bytes, align, || {
            let _ = self.progress_all();
        })
    }

    pub(crate) fn staging_fallbacks(&self) -> usize {
        self.staging.get().map_or(0, |pool| pool.fallbacks())
    }

    /// Give the staging slabs back to the runtime heap. They hold references to this backend, so this has to happen
    /// before `runtime_allocs` is cleared.
    pub(crate) fn staging_release(&self) {
        if let Some(pool) = self.staging.get() {
            pool.release_all();
        }
    }

    pub(crate) fn inject_size(&self) -> usize {
        self.info_entry.tx_attr().inject_size()
    }

    /// Register `mem_slice` with the domain (read/write, local and remote) and enable the MR.
    fn register_mr(self: &Arc<Ofi>, mem_slice: &mut [u8]) -> AllocResult<MemoryRegion> {
        let mr = MemoryRegionBuilder::new(mem_slice, HmemIface::System)
            .requested_key(self.alloc_manager.next_key() as u64)
            .access_read()
            .access_write()
            .access_remote_read()
            .access_remote_write()
            .build(&self.domain)
            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;

        let mr = match mr {
            MaybeDisabledMemoryRegion::Disabled(mr) => {
                match mr {
                    DisabledMemoryRegion::EpBind(mr) => {
                        // trace!("Binding memory region to endpoint");
                        mr.enable(&self.comm_group.ep)
                            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?
                    }
                    DisabledMemoryRegion::RmaEvent(mr) => {
                        // trace!("Binding memory region to domain");
                        mr.enable()
                            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?
                        // This will bind the memory region to the domain
                    }
                }
            }
            MaybeDisabledMemoryRegion::Enabled(mr) => mr,
        };
        Ok(mr)
    }

    /// Collectively register `len` bytes at `ptr` (owned by the caller, never freed here) and
    /// exchange the per-PE base addresses and keys. Every PE must call this in the same order;
    /// `ptr` may differ between PEs. Returned offsets/addresses are relative to each PE's own `ptr`.
    pub(crate) fn register_external(
        self: &Arc<Ofi>,
        ptr: *mut u8,
        len: usize,
    ) -> AllocResult<LibfabricSafeBasicAlloc> {
        let mem_slice = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
        let mr = self.register_mr(mem_slice)?;
        let remote_alloc_infos = self
            .collective_exchange_mr_info(&(0..self.num_pes).collect::<Vec<_>>(), mem_slice, &mr)
            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;
        let mem = LibfabricSafeBasicMem::External(Arc::new(ExternalMem {
            ptr: ptr as usize,
            len,
            ref_cnts: [AtomicUsize::new(0), AtomicUsize::new(0)],
        }));
        // registration is collective over every PE, so the world group serves the collectives of this range too
        let mcast_group = self
            .cached_mc_group(&(0..self.num_pes).collect::<Vec<_>>())
            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;
        let alloc = LibfabricSafeBasicAlloc::new(
            self.clone(),
            mem,
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(vec![None; self.num_pes]),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(vec![None; self.num_pes]),
            mr,
            remote_alloc_infos,
            len,
            0, // no padding: the ref count is not stored in this memory
            self.alloc_manager.clone(),
            Some(mcast_group),
        )
        .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;
        self.alloc_manager.insert(alloc.clone());
        Ok(alloc)
    }

    fn full_alloc(
        self: &Arc<Ofi>,
        data_size: usize,
        align: usize,
    ) -> AllocResult<LibfabricSafeBasicAlloc> {
        //add space for ref count and padding to align it
        let (padding, size, _align) = calc_alloc_padding_size_align(data_size, align);

        // Align to page boundaries
        let aligned_size = if (self.alloc_manager.page_size() - 1) & size != 0 {
            (size + self.alloc_manager.page_size()) & !(self.alloc_manager.page_size() - 1)
        } else {
            size
        };

        trace!(target: "libfabric", "Full Allocating aligned size: {} aligned", aligned_size);
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let (mem, mem_base_ptr) = {
            let mmap = memmap2::MmapOptions::new()
                .len(aligned_size)
                .map_anon()
                .expect(&format!(
                    "Error in allocating aligned memory of size: {} {}",
                    aligned_size, size,
                ));
            // anonymous mmap pages are already zero-filled by the kernel
            let mem_base_ptr = mmap.as_ptr().cast::<u8>().cast_mut();
            (LibfabricSafeBasicMem::Mmap(Arc::new(mmap)), mem_base_ptr)
        };

        #[cfg(feature = "enable-on-node-shmem")]
        // the two bases are only changed after the key exchange, by the xpmem attach
        #[cfg_attr(not(feature = "enable-xpmem"), allow(unused_mut))]
        let (mem, mem_base_ptr, mut same_node_bases, mut same_node_segments, token) = if self
            .disable_on_node_shmem
        {
            let mmap = memmap2::MmapOptions::new()
                .len(aligned_size)
                .map_anon()
                .expect(&format!(
                    "Error in allocating aligned memory of size: {} {}",
                    aligned_size, size,
                ));
            // anonymous mmap pages are already zero-filled by the kernel
            let mem_base_ptr = mmap.as_ptr().cast_mut();
            (
                LibfabricSafeBasicMem::Mmap(Arc::new(mmap)),
                mem_base_ptr,
                vec![None; self.num_pes],
                vec![None; self.num_pes],
                0u64,
            )
        } else if use_xpmem() {
            // owner: anonymous 2 MiB aligned memory exported with xpmem_make BEFORE the MR exchange; the segid goes
            // out in a second allgather and same-node peers attach after it
            let (segment, token) = create_xpmem_segment(aligned_size);
            let local_segment = Arc::new(segment);
            let mem_base_ptr = local_segment.base_ptr();
            let mut same_node_bases = vec![None; self.num_pes];
            let mut same_node_segments = vec![None; self.num_pes];
            same_node_bases[self.my_pe] = Some(mem_base_ptr as usize);
            same_node_segments[self.my_pe] = Some(local_segment.clone());
            (
                LibfabricSafeBasicMem::Shmem(local_segment),
                mem_base_ptr,
                same_node_bases,
                same_node_segments,
                token,
            )
        } else {
            let alloc_id = LIBFABRIC_SHMEM_ALLOC_ID.fetch_add(1, Ordering::SeqCst);
            let shmem_id = format!("libfabric_safe_basic_alloc_{}_pe_{}", alloc_id, self.my_pe);
            let local_segment = Arc::new(attach_shmem_segment(
                self.job_id,
                aligned_size,
                align,
                &shmem_id,
                alloc_id,
                true,
            ));
            let mem_base_ptr = local_segment.base_ptr();
            let mem_slice = unsafe { std::slice::from_raw_parts_mut(mem_base_ptr, aligned_size) };
            mem_slice.fill(0);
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
                LibfabricSafeBasicMem::Shmem(local_segment),
                mem_base_ptr,
                same_node_bases,
                same_node_segments,
                0u64,
            )
        };
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let token = 0u64;
        let mem_slice = unsafe { std::slice::from_raw_parts_mut(mem_base_ptr, aligned_size) };

        let mr = self.register_mr(mem_slice)?;

        // let remote_alloc_infos = self.pmi_exchange_mr_info(&mem, &mr);
        let remote_alloc_infos = self
            .collective_exchange_mr_info(&(0..self.num_pes).collect::<Vec<_>>(), mem_slice, &mr)
            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;
        // every PE of an enable-xpmem build takes part, whichever backing it ends up using
        #[cfg(feature = "enable-xpmem")]
        if !self.disable_on_node_shmem {
            let tokens = self
                .collective_exchange_tokens(&(0..self.num_pes).collect::<Vec<_>>(), token)
                .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;
            if use_xpmem() {
                attach_xpmem_peers(
                    &mut same_node_bases,
                    &mut same_node_segments,
                    &self.same_node_pes,
                    &tokens,
                    aligned_size,
                    self.my_pe,
                );
            }
        }
        // every same-node PE attached this PE's segment before the MR exchange above: drop the name now, so a job that is
        // killed later leaves nothing in /dev/shm (a no-op for xpmem, which has no name)
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(segment) = same_node_segments[self.my_pe].as_ref() {
            segment.unlink_name();
        }
        #[cfg(not(feature = "enable-xpmem"))]
        let _ = token;

        let mcast_group = self
            .cached_mc_group(&(0..self.num_pes).collect::<Vec<_>>())
            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;
        let alloc = LibfabricSafeBasicAlloc::new(
            self.clone(),
            mem,
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_bases),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_segments),
            mr,
            remote_alloc_infos,
            data_size,
            padding,
            self.alloc_manager.clone(),
            Some(mcast_group),
        )
        .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;
        self.alloc_manager.insert(alloc.clone());
        Ok(alloc)
    }

    fn sub_alloc(
        self: &Arc<Ofi>,
        pes: &[usize],
        data_size: usize,
        align: usize,
    ) -> AllocResult<LibfabricSafeBasicAlloc> {
        //add space for ref count and padding to align it
        let (padding, size, _align) = calc_alloc_padding_size_align(data_size, align);
        // Align to page boundaries
        let aligned_size = if (self.alloc_manager.page_size() - 1) & size != 0 {
            (size + self.alloc_manager.page_size()) & !(self.alloc_manager.page_size() - 1)
        } else {
            size
        };

        trace!(target: "libfabric", "Sub Allocating aligned size: {} aligned pes: {:?}", aligned_size, pes);

        #[cfg(not(feature = "enable-on-node-shmem"))]
        let (mem, mem_base_ptr) = {
            let mmap = memmap2::MmapOptions::new()
                .len(aligned_size)
                .map_anon()
                .expect("Error in allocating aligned memory");
            // anonymous mmap pages are already zero-filled by the kernel
            let mem_base_ptr = mmap.as_ptr().cast::<u8>().cast_mut();
            (LibfabricSafeBasicMem::Mmap(Arc::new(mmap)), mem_base_ptr)
        };
        #[cfg(feature = "enable-on-node-shmem")]
        // A sub-allocation is collective over `pes` only, so PEs outside the group do not advance the
        // per-process shared-memory allocation id. Naming a segment after that id would let the ids drift
        // apart between PEs and hang the next world-wide allocation, so sub-allocations never use shared
        // memory: no same-node peers, and every access goes through the fabric.
        let (mem, mem_base_ptr, same_node_bases, same_node_segments) = {
            let mmap = memmap2::MmapOptions::new()
                .len(aligned_size)
                .map_anon()
                .expect("Error in allocating aligned memory");
            // anonymous mmap pages are already zero-filled by the kernel
            let mem_base_ptr = mmap.as_ptr().cast_mut();
            (
                LibfabricSafeBasicMem::Mmap(Arc::new(mmap)),
                mem_base_ptr,
                vec![None; self.num_pes],
                vec![None; self.num_pes],
            )
        };
        let mem_slice = unsafe { std::slice::from_raw_parts_mut(mem_base_ptr, aligned_size) };

        let mr = MemoryRegionBuilder::new(mem_slice, HmemIface::System)
            .requested_key(self.alloc_manager.next_key() as u64)
            .access_read()
            .access_write()
            .access_remote_read()
            .access_remote_write()
            .build(&self.domain)
            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;

        let mr = match mr {
            MaybeDisabledMemoryRegion::Disabled(mr) => {
                match mr {
                    DisabledMemoryRegion::EpBind(mr) => {
                        // trace!("Binding memory region to endpoint");
                        mr.enable(&self.comm_group.ep)
                            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?
                    }
                    DisabledMemoryRegion::RmaEvent(mr) => {
                        // trace!("Binding memory region to domain");
                        mr.enable()
                            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?
                        // This will bind the memory region to the domain
                    }
                }
            }
            MaybeDisabledMemoryRegion::Enabled(mr) => mr,
        };

        let remote_alloc_infos = self
            .collective_exchange_mr_info(pes, mem_slice, &mr)
            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;

        let mcast_group = self
            .cached_mc_group(pes)
            .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;

        let alloc = LibfabricSafeBasicAlloc::new(
            self.clone(),
            mem,
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_bases),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_segments),
            mr,
            remote_alloc_infos,
            data_size,
            padding,
            self.alloc_manager.clone(),
            Some(mcast_group),
        )
        .map_err(|e| AllocError::FabricAllocationError(e.c_err as i32))?;
        self.alloc_manager.insert(alloc.clone());
        Ok(alloc)
    }

    pub(crate) fn get_alloc_from_start_addr(
        &self,
        addr: CommAllocAddr,
    ) -> AllocResult<LibfabricSafeBasicAlloc> {
        self.alloc_manager.get_alloc_from_start_addr(addr)
    }

    pub(crate) fn clear_allocs(&self) -> Result<(), libfabric::error::Error> {
        self.alloc_manager.clear();
        Ok(())
    }

    pub(crate) fn barrier(&self) -> Result<(), libfabric::error::Error> {
        // trace!("Running barrier");
        match &*self.barrier_impl.read() {
            BarrierImpl::Uninit => {
                panic!("Barrier is not initialized");
            }
            // BarrierImpl::Collective(mc) => {
            //     let cg = &self.comm_group;
            //     cg.post_collective(true, || {
            //         cg.ep.barrier(mc)
            //     })?;
            //     Ok(())
            // }
            // BarrierImpl::Manual(_barrier_alloc, _barrier_id) => {
            //     Ok(())
            // }
            BarrierImpl::Pmi(pmi) => {
                pmi.barrier(true).expect("PMI Barrier failed");
                Ok(())
            }
        }
    }

    pub(crate) fn local_addr(&self, remote_pe: usize, remote_addr: usize) -> usize {
        self.alloc_manager
            .local_addr(remote_pe, remote_addr)
            .expect(&format!(
                "Local address not found from remote PE {}, remote addr: {:x}",
                remote_pe, remote_addr
            ))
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
            .expect(&format!("Remote address not found for PE {}", pe))
    }

    /// One-sided operations only (see [`CommGroup::wait_rma`]); does not wait for collectives.
    pub(crate) fn wait_all(&self) -> Result<(), libfabric::error::Error> {
        self.comm_group.wait_rma()
    }

    /// Everything outstanding: one-sided operations and collectives.
    pub(crate) fn quiesce(&self) -> Result<(), libfabric::error::Error> {
        self.comm_group.wait_all()
    }

    // pub(crate) fn wait_for_completion(&self, ctx: &CachedContext) -> Result<(), libfabric::error::Error> {
    //     self.comm_group.wait_for_completion(ctx)
    // }

    // pub(crate) fn wait_for_completion(&self, ctx: &CachedContext) -> Result<(), libfabric::error::Error> {
    //     self.comm_group.wait_for_completion(ctx)
    // }

    pub(crate) fn thread_wait(&self) -> Result<(), libfabric::error::Error> {
        self.comm_group.wait_rma()
    }
    pub(crate) fn try_wait(&self, my_cnt_val: &mut Option<usize>) {
        self.comm_group.try_wait(my_cnt_val)
    }
    pub(crate) fn poll_wait_for_collectives(&self) -> Poll<()> {
        self.comm_group.poll_wait_for_collectives()
    }
    pub(crate) fn progress_all(&self) -> Result<(), libfabric::error::Error> {
        let _lock = self.comm_group.lock.lock();
        self.comm_group.progress()
    }

    pub(crate) fn thread_progress(&self) -> Result<(), libfabric::error::Error> {
        let _lock = self.comm_group.lock.lock();
        self.comm_group.progress()
    }

    /// Explicit, idempotent teardown -- called directly from
    /// LibfabricSafeBasicComm::drop on its own (known-good) thread rather than left
    /// to fire implicitly whenever the last Arc<Ofi> clone happens to drop.
    /// PMI barrier calls are not safe from an arbitrary OS thread; see
    /// libfabric_lamellae for the confirmed hang this caused there.
    /// Drop::drop below calls this too as a fallback.
    pub(crate) fn final_teardown(&self) {
        if self.teardown_done.swap(true, Ordering::SeqCst) {
            return;
        }
        trace!(target: "drop", "drop Ofi");
        let _ = self.comm_group.wait_all();

        self._my_pmi
            .barrier(false)
            .expect("PMI Barrier failed during OFI drop");
        trace!(target: "drop", "end drop Ofi");
    }
}

impl Drop for Ofi {
    fn drop(&mut self) {
        self.final_teardown();
    }
}

pub(crate) struct AllocInfoManager {
    pub(crate) mr_info_table: Arc<RwLock<Vec<LibfabricSafeBasicAlloc>>>,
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

    pub(crate) fn insert(&self, alloc: LibfabricSafeBasicAlloc) {
        self.mr_info_table.write().push(alloc);
    }

    pub(crate) fn clear(&self) {
        let mut table = self.mr_info_table.write();
        let allocs = table.drain(..).collect::<Vec<_>>();
        drop(table); // we do this because when the allocs are dropped, they may call back into the AllocInfoManager to remove themselves thus deadlocking
        for alloc in allocs {
            trace!(target: "libfabric", "Clearing alloc: {:?}", alloc);
        }
    }

    pub(crate) fn remove_from_alloc(&self, mem_addr: &LibfabricSafeBasicAlloc) {
        let mut table = self.mr_info_table.write();
        if !table.is_empty() {
            let idx = table
                .iter()
                .position(|e| e.mem.as_ptr() == mem_addr.mem.as_ptr())
                .expect("Error! Invalid memory address");
            table.remove(idx);
        }
    }

    pub(crate) fn get_alloc_from_start_addr(
        &self,
        mem_addr: CommAllocAddr,
    ) -> AllocResult<LibfabricSafeBasicAlloc> {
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
        let remote_offset = remote_addr - remote_alloc_info.mem_address().as_ptr() as usize;
        Some(alloc_info.start() + remote_offset)
    }

    pub(crate) fn one_sided_alloc_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
        num_bytes: usize,
    ) -> CommAlloc {
        trace!(target: "libfabric",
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
        let remote_offset = remote_addr - remote_alloc_info.mem_address().as_ptr() as usize;
        let alloc = alloc_info
            .sub_alloc(remote_offset, num_bytes)
            .expect("Failed to create one-sided allocation from remote PE and address");
        OneSidedLibfabricSafeBasicAlloc { alloc, remote_pe }.into()
    }

    pub(crate) fn local_alloc_and_offset_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
    ) -> Option<(CommAlloc, usize)> {
        trace!(
            target: "libfabric",
            "looking for remote_addr: {:x} on pr {:x}",
            remote_pe,
            remote_addr
        );
        let table = self.mr_info_table.read();
        let alloc_info = table
            .iter()
            .find(|x| x.remote_contains(&remote_pe, &remote_addr))?;
        let remote_alloc_info = alloc_info.remote_allocs.get(&remote_pe)?;
        let remote_offset = remote_addr - remote_alloc_info.mem_address().as_ptr() as usize;
        Some((alloc_info.clone().into(), remote_offset))
    }

    pub(crate) fn remote_addr(&self, remote_pe: usize, local_addr: usize) -> Option<usize> {
        let table = self.mr_info_table.read();
        if let Some(alloc_info) = table.iter().find(|x| x.contains(&local_addr)) {
            if let Some(remote_alloc_info) = alloc_info.remote_allocs.get(&remote_pe) {
                let local_offset = local_addr - alloc_info.start();
                Some(unsafe { remote_alloc_info.mem_address().add(local_offset).as_ptr() as usize })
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

pub(crate) struct LibfabricSafeBasicAlloc {
    pub(crate) ofi: Arc<Ofi>,
    mem: LibfabricSafeBasicMem,
    #[cfg(feature = "enable-on-node-shmem")]
    same_node_bases: Arc<Vec<Option<usize>>>,
    #[cfg(feature = "enable-on-node-shmem")]
    same_node_segments: Arc<Vec<Option<Arc<ShmemSegment>>>>,
    mr: MemoryRegion,
    range: std::ops::Range<usize>,
    remote_allocs: Arc<HashMap<usize, RemoteMemAddressInfo>>,
    fabric_ref_cnt_offset: usize,
    rt_ref_cnt_offset: usize,
    id: usize,
    alloc_table: AllocTable,
    mcast_group: Option<MultiCastGroup>,
}

impl std::fmt::Debug for LibfabricSafeBasicAlloc {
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

        let mut temp = f.debug_struct("LibfabricSafeBasicAlloc");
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

impl Clone for LibfabricSafeBasicAlloc {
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
        trace!(target: "libfabric", "Cloned LibfabricSafeBasicAlloc: {:?}", self);
        Self {
            ofi: self.ofi.clone(),
            mem: self.mem.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.same_node_bases.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            mr: self.mr.clone(),
            range: self.range.clone(),
            remote_allocs: self.remote_allocs.clone(),
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: self.rt_ref_cnt_offset,
            id: self.id,
            alloc_table: self.alloc_table.clone(),
            mcast_group: self.mcast_group.clone(),
        }
    }
}

impl From<LibfabricSafeBasicAlloc> for CommAlloc {
    fn from(alloc: LibfabricSafeBasicAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::LibfabricSafeBasicAlloc(alloc)),
            // alloc_type: CommAllocType::Fabric,
        }
    }
}

static ALLOC_ID: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "enable-on-node-shmem")]
static LIBFABRIC_SHMEM_ALLOC_ID: AtomicUsize = AtomicUsize::new(0);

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
        if !same_node_pes.get(*pe).copied().unwrap_or(false) {
            continue;
        }
        if *pe == my_pe {
            continue;
        }
        let shmem_id = format!("libfabric_safe_basic_alloc_{}_pe_{}", alloc_id, pe);
        let segment = attach_shmem_segment(job_id, size, align, &shmem_id, alloc_id, false);
        bases[*pe] = Some(segment.base_ptr() as usize);
        segments[*pe] = Some(Arc::new(segment));
    }

    (bases, segments)
}
impl LibfabricSafeBasicAlloc {
    pub(crate) fn new(
        ofi: Arc<Ofi>,
        mem: LibfabricSafeBasicMem,
        #[cfg(feature = "enable-on-node-shmem")] same_node_bases: Arc<Vec<Option<usize>>>,
        #[cfg(feature = "enable-on-node-shmem")] same_node_segments: Arc<
            Vec<Option<Arc<ShmemSegment>>>,
        >,
        mr: MemoryRegion,
        remote_allocs: HashMap<usize, RemoteMemAddressInfo>,
        num_bytes: usize,
        padding: usize,
        alloc_table: Arc<AllocInfoManager>,
        mcast_group: Option<MultiCastGroup>,
    ) -> Result<Self, libfabric::error::Error> {
        let start = mem.as_ptr() as usize;
        let end = start + num_bytes; //mem.len();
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
            same_node_segments,
            mr: mr.clone(),
            range: std::ops::Range { start, end },
            remote_allocs: Arc::new(remote_allocs),
            fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset,
            id,
            alloc_table: AllocTable::Fabric(alloc_table),
            mcast_group: mcast_group,
        };
        //initialize ref count to 1
        // let encoded = encode_ref_count_and_padding(1, padding);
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
        debug!(target: "libfabric", "Created LibfabricSafeBasic allocation: {:?}", alloc);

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
    pub(crate) fn sub_alloc(&self, offset: usize, len: usize) -> AllocResult<Self> {
        if offset + len > self.num_bytes() {
            return Err(AllocError::InvalidSubAlloc(offset, len));
        }
        let mut remote_allocs = HashMap::new();
        for (pe, remote_info) in self.remote_allocs.iter() {
            let new_remote_info = unsafe { remote_info.sub_region(offset..offset + len) };
            remote_allocs.insert(*pe, new_remote_info);
        }
        let id = ALLOC_ID.fetch_add(1, Ordering::SeqCst);

        self.increment_fabric_ref_count();
        if let AllocTable::Runtime(_, _, _) = &self.alloc_table {
            self.increment_rt_ref_count();
        }

        let alloc = Self {
            ofi: self.ofi.clone(),
            mem: self.mem.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.shifted_same_node_bases(offset),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            mr: self.mr.clone(),
            range: self.range.start + offset..self.range.start + offset + len,
            remote_allocs: Arc::new(remote_allocs),
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: self.rt_ref_cnt_offset, //keep the same ref count offset as the parent allocation if this is actually a rt alloc, it will be updated when converted to a rt_alloc
            id,
            alloc_table: self.alloc_table.clone(),
            mcast_group: self.mcast_group.clone(),
        };
        debug!(target: "libfabric", "Created LibfabricSafeBasic sub-allocation: {:?}", alloc);
        Ok(alloc)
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
        let mut remote_allocs = HashMap::new();
        for (pe, remote_info) in self.remote_allocs.iter() {
            let new_remote_info = unsafe { remote_info.sub_region(offset..offset + len) };
            remote_allocs.insert(*pe, new_remote_info);
        }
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
            same_node_bases: self.shifted_same_node_bases(offset),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            mr: self.mr.clone(),
            range: self.range.start + offset..self.range.start + offset + data_bytes,
            remote_allocs: Arc::new(remote_allocs),
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset,
            id,
            alloc_table: AllocTable::Runtime(alloc_table, self.range.start + offset, alloc_manager),
            mcast_group: self.mcast_group.clone(),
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

        debug!(target: "libfabric", "Created LibfabricSafeBasic rt-allocation: {:?}", alloc);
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
            AtomicUsize::from_ptr(self.mem.as_ptr().add(ref_cnt_offset).cast::<usize>())
                .load(Ordering::SeqCst)
        };
        let (_rt_ref_cnt, padding) = decode_ref_count_and_padding(encoded_ref_count);

        let alloc = Self {
            ofi: self.ofi.clone(),
            mem: self.mem.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.same_node_bases.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            mr: self.mr.clone(),
            range: self.range.start..self.range.end - padding - std::mem::size_of::<AtomicUsize>(),
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset,
            remote_allocs: self.remote_allocs.clone(),
            id: self.id,
            alloc_table: AllocTable::Runtime(alloc_table, self.range.start, alloc_manager),
            mcast_group: self.mcast_group.clone(),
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
        debug!(target: "libfabric", "Converted LibfabricSafeBasic alloc to rt-alloc: {:?}", alloc);
        Ok(alloc)
    }

    pub(crate) fn leak(self) -> Option<CommAllocAddr> {
        match self.alloc_table {
            AllocTable::Fabric(_) => None, //only rt_allocs can be leaked
            AllocTable::Runtime(_, _, _) => {
                self.increment_fabric_ref_count(); //increment the ref count to account for the leaked instance
                let _cnt = self.increment_rt_ref_count(); //increment the ref count to account for the leaked instance
                debug!(target: "libfabric", "Leaking LibfabricSafeBasic rt-allocation: {:?}", self);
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

    /// Views this whole allocation as `&mut [T]`.
    ///
    /// # Safety
    ///
    /// The `&mut` comes from `&self` because the memory belongs to the network registration rather than to this
    /// handle, so the borrow checker cannot enforce exclusivity; the caller must. For the lifetime of the returned
    /// slice no other reference into the allocation may be live, and nothing else may write to it: no other local
    /// thread and no remote PE (puts and atomics from other PEs land in this memory). The start of the allocation must
    /// be aligned for `T`, and every bit pattern in it must be a valid `T`.
    #[expect(
        clippy::mut_from_ref,
        reason = "registered memory is shared with the network; exclusivity is the caller's obligation, see # Safety"
    )]
    pub(crate) unsafe fn as_mut_slice<T: Copy>(&self) -> &mut [T] {
        // SAFETY: `start()..start() + num_bytes()` is this allocation's live registered range and the length is rounded
        // down to whole `T`s; alignment, validity and exclusivity are the caller's obligation per this fn's contract.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.start() as *mut T,
                self.num_bytes() / std::mem::size_of::<T>(),
            )
        }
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

    /// AUDIT-SBDESC1: the local descriptor for an RMA buffer: this allocation's, when the buffer lies inside it, and
    /// none otherwise. The RMA paths passed this allocation's descriptor for every local buffer, but that buffer is
    /// usually somewhere else (user memory, a staging block from another registration), so the descriptor did not
    /// describe it. This backend does not ask for FI_MR_LOCAL, so libfabric registers a buffer given without a
    /// descriptor itself; verbs;ofi_rxm does that and ignores the descriptor anyway, so nothing changes there, but a
    /// provider that uses a supplied descriptor would get the wrong key (the C ROFI fixed the same thing as ROFI-H2).
    /// Two compares on the fast path, no lookup.
    fn local_desc_for(
        &self,
        addr: usize,
        bytes: usize,
    ) -> Option<libfabric::mr::MemoryRegionDesc<'_>> {
        let inside = addr >= self.start() && addr + bytes <= self.start() + self.num_bytes();
        inside.then(|| self.mr.descriptor())
    }

    #[cfg(feature = "enable-on-node-shmem")]
    fn shifted_same_node_bases(&self, offset: usize) -> Arc<Vec<Option<usize>>> {
        Arc::new(
            self.same_node_bases
                .iter()
                .map(|base| base.map(|addr| addr + offset))
                .collect(),
        )
    }

    #[cfg(feature = "enable-on-node-shmem")]
    fn same_node_addr(&self, pe: usize, offset_bytes: usize) -> Option<CommAllocAddr> {
        self.same_node_bases
            .get(pe)
            .and_then(|base| base.map(|addr| CommAllocAddr(addr + offset_bytes)))
    }

    /// `same_node_addr` for atomics: a same-node peer's word is updated directly with CPU atomics, which is only coherent with the
    /// provider's remote atomics when the provider applies them on the target CPU (`ofi_rxm` and the software providers). With a
    /// provider whose atomics run in the NIC the operation takes the provider's path instead, like every remote one. Only the
    /// integer types the CPU atomics cover take the shortcut (the provider additionally offers 128-bit and float atomics).
    #[cfg(feature = "enable-on-node-shmem")]
    fn same_node_atomic_addr<T: 'static>(
        &self,
        pe: usize,
        offset_bytes: usize,
    ) -> Option<CommAllocAddr> {
        use std::any::TypeId;
        let id = TypeId::of::<T>();
        let cpu_type = id == TypeId::of::<u8>()
            || id == TypeId::of::<u16>()
            || id == TypeId::of::<u32>()
            || id == TypeId::of::<u64>()
            || id == TypeId::of::<usize>()
            || id == TypeId::of::<i8>()
            || id == TypeId::of::<i16>()
            || id == TypeId::of::<i32>()
            || id == TypeId::of::<i64>()
            || id == TypeId::of::<isize>();
        if cpu_type && crate::lamellae::libfabric_atomic_domain().is_cpu_coherent() {
            self.same_node_addr(pe, offset_bytes)
        } else {
            None
        }
    }

    pub(crate) fn contains(&self, addr: &usize) -> bool {
        trace!(target: "libfabric",
            "Checking if address {:x} is contained in allocation range {:x}-{:x}",
            addr,
            self.range.start,
            self.range.end
        );
        self.range.contains(addr)
    }

    pub(crate) fn remote_contains(&self, remote_id: &usize, addr: &usize) -> bool {
        trace!(target: "libfabric",
            "Checking if remote address {:x} on PE {} is contained in remote allocation for {:?}",
            addr,
            remote_id,
            self,
        );
        match self.remote_allocs.get(remote_id) {
            Some(remote_info) => {
                trace!(target: "libfabric",
                    "Remote PE {} allocation info: {:?} {:?}",
                    remote_id,
                    remote_info.mem_address(),
                    unsafe{remote_info.mem_address().add(remote_info.mem_len())}
                );
                remote_info.contains(&addr)
            }
            None => {
                trace!(target: "libfabric",
                    "Remote PE {} is not part of the sub allocation group",
                    remote_id
                );
                for (pe, remote_info) in self.remote_allocs.iter() {
                    trace!(target: "libfabric",
                        "  PE {}: {:?} {:?}",
                        pe,
                        remote_info.mem_address(),
                        remote_info.mem_len()
                    );
                }
                false
            }
        }
    }

    // #[allow(dead_code)]
    // pub(crate) fn remote_info(&self, remote_pe: &usize) -> Option<RemoteMemAddressInfo> {
    //     self.remote_allocs.get(remote_pe).cloned()
    // }

    // #[allow(dead_code)]
    // pub(crate) fn mr(&self) -> MemoryRegion {
    //     self.mr.clone()
    // }

    /// # Safety
    /// `src_addr` must stay valid and unmodified until the put completes (immediately if `blocking`, otherwise
    /// until the caller waits for completion); the destination range `offset..offset+len` (in `T` units) must be
    /// memory this allocation owns, free of conflicting concurrent access. The code assumes `T` is plain data.
    pub(crate) unsafe fn inner_put<T: Copy>(
        &self,
        pe: usize,
        offset: usize, //T-sized offset
        src_addr: &[T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let offset = offset * std::mem::size_of::<T>(); //we allocate memoryregions from libfabric as u8;
        assert!(offset + src_addr.len() * std::mem::size_of::<T>() <= self.num_bytes()); //we use num_bytes instead of mem.len() to allow for sub-allocations,
        if pe == self.ofi.my_pe {
            // SAFETY: the assert above keeps `offset + len * size_of::<T>()` within `num_bytes()`, so the destination lies inside this PE's own allocation; the source slice is valid for its full byte length.
            unsafe {
                std::ptr::copy(
                    src_addr.as_ptr().cast::<u8>(),
                    (self.start() + offset) as *mut u8,
                    src_addr.len() * std::mem::size_of::<T>(),
                );
            }
            return Ok(());
        }
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(addr) = self.same_node_addr(pe, offset) {
            // SAFETY: `same_node_addr` is this PE's mapping of the remote PE's shmem segment for this allocation, and the assert above keeps the range within `num_bytes()`; the source slice is valid for its full byte length.
            unsafe {
                std::ptr::copy(
                    src_addr.as_ptr().cast::<u8>(),
                    addr.as_ptr::<u8>().cast_mut(),
                    src_addr.len() * std::mem::size_of::<T>(),
                );
            }
            return Ok(());
        }
        let remote_alloc_info = self.remote_allocs.get(&pe).expect(&format!(
            "PE {} is not part of the sub allocation group",
            pe
        ));

        // SAFETY: the assert above bounds `offset + len * size_of::<T>()` by `num_bytes()`, so the address stays inside the remote allocation's registered range.
        let mut remote_dst_addr = unsafe { remote_alloc_info.mem_address().add(offset) };
        debug!(
            "Inner Put: Remote destination address for PE {}: base_addr {:?} offset<T> {} size_of<T> {} len {} {:?}-{:?} {} bytes",
            pe,
            remote_alloc_info.mem_address(),
            offset,
            std::mem::size_of::<T>(),
            src_addr.len(),
            remote_dst_addr,
            // SAFETY: this is at most one past the end of the remote range checked by the assert above, and it is only formatted for logging, never dereferenced.
            unsafe { remote_dst_addr.add(std::mem::size_of_val(src_addr)) },
            std::mem::size_of_val(src_addr)
        );
        let remote_key = remote_alloc_info.key();
        let cg = &self.ofi.comm_group;
        if std::mem::size_of_val(src_addr) < self.ofi.info_entry.tx_attr().inject_size() {
            trace!(
                target: "libfabric",
                "Injecting write to PE {} at address {:?}",
                pe,
                remote_dst_addr.as_ptr()
            );
            cg.post_put(blocking, || unsafe {
                cg.ep.inject_write_to(
                    src_addr,
                    &cg.mapped_addresses[pe],
                    remote_dst_addr,
                    &remote_key,
                )
            })?;
        } else {
            trace!(
                target: "libfabric",
                "Posting write to PE {} at address {:?}",
                pe,
                remote_dst_addr.as_ptr(),
            );
            let mut curr_idx = 0;
            while curr_idx < src_addr.len() {
                let msg_len = std::cmp::min(
                    src_addr.len() - curr_idx,
                    self.ofi.info_entry.ep_attr().max_msg_size() / std::mem::size_of::<T>(),
                );

                cg.post_put(blocking, || unsafe {
                    cg.ep.write_to(
                        &src_addr[curr_idx..curr_idx + msg_len],
                        // AUDIT-SBDESC1
                        self.local_desc_for(
                            src_addr[curr_idx..].as_ptr() as usize,
                            msg_len * std::mem::size_of::<T>(),
                        ),
                        &cg.mapped_addresses[pe],
                        remote_dst_addr,
                        &remote_key,
                    )
                })
                .expect("Error posting put");

                // SAFETY: the chunks advance by at most `src_addr.len() * size_of::<T>()` bytes in total, which the assert above bounds by `num_bytes()`, so the address stays within (at most one past the end of) the remote allocation.
                remote_dst_addr =
                    unsafe { remote_dst_addr.add(msg_len * std::mem::size_of::<T>()) };
                curr_idx += msg_len;
            }
        }

        Ok(())
    }

    /// # Safety
    /// `dst_addr` must stay valid and exclusively accessible until the get completes (immediately if `blocking`,
    /// otherwise until the caller waits for completion); the source range `offset..offset+len` (in `T` units) must be
    /// memory this allocation owns. The code assumes `T` is plain data and `dst_addr` is covered by `self.mr`'s descriptor.
    pub(crate) unsafe fn inner_get<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        dst_addr: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let offset = offset * std::mem::size_of::<T>(); //we allocate memoryregions from libfabric as u8;
        assert!(offset + dst_addr.len() * std::mem::size_of::<T>() <= self.num_bytes()); //we use num_bytes instead of mem.len() to allow for sub-allocations,
        if pe == self.ofi.my_pe {
            // SAFETY: the assert above keeps `offset + len * size_of::<T>()` within `num_bytes()`, so the source lies inside this PE's own allocation; `dst_addr` is a live exclusive slice valid for its full byte length.
            unsafe {
                std::ptr::copy(
                    (self.start() + offset) as *const u8,
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    dst_addr.len() * std::mem::size_of::<T>(),
                );
            }
            return Ok(());
        }
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(addr) = self.same_node_addr(pe, offset) {
            // SAFETY: `same_node_addr` is this PE's mapping of the remote PE's shmem segment for this allocation, and the assert above keeps the range within `num_bytes()`; `dst_addr` is a live exclusive slice valid for its full byte length.
            unsafe {
                std::ptr::copy(
                    addr.as_ptr::<u8>(),
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    dst_addr.len() * std::mem::size_of::<T>(),
                );
            }
            return Ok(());
        }
        let remote_alloc_info = self.remote_allocs.get(&pe).expect(&format!(
            "PE {} is not part of the sub allocation group",
            pe
        ));

        // SAFETY: the assert above bounds `offset + len * size_of::<T>()` by `num_bytes()`, so the address stays inside the remote allocation's registered range.
        let mut remote_src_addr = unsafe { remote_alloc_info.mem_address().add(offset) };
        let remote_key = remote_alloc_info.key();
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
        if dst_addr.len() < self.ofi.info_entry.ep_attr().max_msg_size() / std::mem::size_of::<T>()
        {
            // trace!(
            //     target: "libfabric",
            //     "GET: from PE {} at addr {:?} to local addr {:?} len {} {}",
            //     pe,
            //     remote_src_addr,
            //     dst_addr.as_mut_ptr(),
            //     std::mem::size_of_val(dst_addr),
            //     dst_addr.len(),
            // );
            // AUDIT-SBDESC1
            let (dst_start, dst_bytes) =
                (dst_addr.as_ptr() as usize, std::mem::size_of_val(dst_addr));
            cg.post_get(blocking, || unsafe {
                cg.ep.read_from(
                    dst_addr,
                    self.local_desc_for(dst_start, dst_bytes),
                    &cg.mapped_addresses[pe],
                    remote_src_addr,
                    &remote_key,
                )
            })?;
        } else {
            let mut curr_idx = 0;

            while curr_idx < dst_addr.len() {
                let msg_len = std::cmp::min(
                    dst_addr.len() - curr_idx,
                    self.ofi.info_entry.ep_attr().max_msg_size() / std::mem::size_of::<T>(),
                );
                cg.post_get(blocking, || unsafe {
                    trace!(
                        target: "libfabric",
                        "GET: from PE {} at addr {:?} to local addr {:?} len {}",
                        pe,
                        remote_src_addr,
                        &raw mut dst_addr[curr_idx..curr_idx + msg_len],
                        msg_len * std::mem::size_of::<T>()
                    );
                    // AUDIT-SBDESC1
                    let desc = self.local_desc_for(
                        dst_addr[curr_idx..].as_ptr() as usize,
                        msg_len * std::mem::size_of::<T>(),
                    );
                    cg.ep.read_from(
                        &mut dst_addr[curr_idx..curr_idx + msg_len],
                        desc,
                        &cg.mapped_addresses[pe],
                        remote_src_addr,
                        &remote_key,
                    )
                })
                .expect("Error posting get");
                // SAFETY: the chunks advance by at most `dst_addr.len() * size_of::<T>()` bytes in total, which the assert above bounds by `num_bytes()`, so the address stays within (at most one past the end of) the remote allocation.
                remote_src_addr =
                    unsafe { remote_src_addr.add(msg_len * std::mem::size_of::<T>()) };
                curr_idx += msg_len;
            }
        }

        Ok(())
    }

    #[inline(never)]
    /// # Safety
    /// Same contract as `inner_get`: `dst_addr` must stay valid and exclusively accessible until the get completes.
    pub(crate) unsafe fn inner_get_small<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        dst_addr: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let offset = offset * std::mem::size_of::<T>(); //we allocate memoryregions from libfabric as u8;
        assert!(offset + dst_addr.len() * std::mem::size_of::<T>() <= self.num_bytes()); //we use num_bytes instead of mem.len() to allow for sub-allocations,
        if pe == self.ofi.my_pe {
            // SAFETY: the assert above keeps `offset + len * size_of::<T>()` within `num_bytes()`, so the source lies inside this PE's own allocation; `dst_addr` is a live exclusive slice valid for its full byte length.
            unsafe {
                std::ptr::copy(
                    (self.start() + offset) as *const u8,
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    dst_addr.len() * std::mem::size_of::<T>(),
                );
            }
            return Ok(());
        }
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(addr) = self.same_node_addr(pe, offset) {
            // SAFETY: `same_node_addr` is this PE's mapping of the remote PE's shmem segment for this allocation, and the assert above keeps the range within `num_bytes()`; `dst_addr` is a live exclusive slice valid for its full byte length.
            unsafe {
                std::ptr::copy(
                    addr.as_ptr::<u8>(),
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    dst_addr.len() * std::mem::size_of::<T>(),
                );
            }
            return Ok(());
        }
        let remote_alloc_info = self.remote_allocs.get(&pe).expect(&format!(
            "PE {} is not part of the sub allocation group",
            pe
        ));

        // SAFETY: the assert above bounds `offset + len * size_of::<T>()` by `num_bytes()`, so the address stays inside the remote allocation's registered range.
        let remote_src_addr = unsafe { remote_alloc_info.mem_address().add(offset) };
        let remote_key = remote_alloc_info.key();
        let cg = &self.ofi.comm_group;
        // AUDIT-SBDESC1
        let (dst_start, dst_bytes) = (dst_addr.as_ptr() as usize, std::mem::size_of_val(dst_addr));
        cg.post_get(blocking, || unsafe {
            cg.ep.read_from(
                dst_addr,
                self.local_desc_for(dst_start, dst_bytes),
                &cg.mapped_addresses[pe],
                remote_src_addr,
                &remote_key,
            )
        })?;

        Ok(())
    }

    pub(crate) fn atomic_op_inner<T: 'static>(
        &self,
        pe: usize,
        offset: usize,
        op: &LamellarAtomicOp<T>,
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr::<T>(pe, offset_bytes) {
                crate::lamellae::comm::atomic::net_atomic_op(op, &addr);
                return Ok(());
            }
        }
        unsafe {
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
                self.typed_atomic_op::<T, u8>(pe, offset, op, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
                self.typed_atomic_op::<T, u16>(pe, offset, op, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
                self.typed_atomic_op::<T, u32>(pe, offset, op, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
                self.typed_atomic_op::<T, u64>(pe, offset, op, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
                self.typed_atomic_op::<T, usize>(pe, offset, op, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
                self.typed_atomic_op::<T, i8>(pe, offset, op, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
                self.typed_atomic_op::<T, i16>(pe, offset, op, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
                self.typed_atomic_op::<T, i32>(pe, offset, op, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
                self.typed_atomic_op::<T, i64>(pe, offset, op, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
                self.typed_atomic_op::<T, isize>(pe, offset, op, blocking)
            } else {
                panic!("Unsupported atomic operation type");
            }
        }
    }

    /// # Safety
    /// `OFI` must be the libfabric type with the same size and layout as `T` (the caller dispatches on `TypeId`), `op` must hold a valid
    /// source value, and `offset` (in `T` units) must address an element inside this allocation.
    unsafe fn typed_atomic_op<T, OFI: AsFiType>(
        &self,
        pe: usize,
        offset: usize,
        op: &LamellarAtomicOp<T>,
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let offset = offset * std::mem::size_of::<T>(); //we allocate memoryregions from libfabric as u8;
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes()); //we use num_bytes instead of mem.len() to allow for sub-allocations, offset + 1 because atomics operate on a single element and we verifying we arent missaligned
        let remote_alloc_info = self.remote_allocs.get(&pe).expect(&format!(
            "PE {} is not part of the sub allocation group",
            pe
        ));
        let remote_dst_addr = unsafe { remote_alloc_info.mem_address().add(offset) };
        let remote_key = remote_alloc_info.key();

        match op {
            LamellarAtomicOp::Sub(_) => unreachable!(
                "AUDIT-ATOMSUB1: Sub/FetchSub reach the backend as Sum/FetchSum (AtomicOp::sub_as_sum)"
            ),
            LamellarAtomicOp::FetchMin(_)
            | LamellarAtomicOp::FetchMax(_)
            | LamellarAtomicOp::FetchSum(_)
            | LamellarAtomicOp::FetchSub(_)
            | LamellarAtomicOp::FetchProd(_)
            | LamellarAtomicOp::FetchBitOr(_)
            | LamellarAtomicOp::FetchBitXor(_)
            | LamellarAtomicOp::FetchBitAnd(_) => {
                panic!("Fetch atomic ops must use the fetch path")
            }
            LamellarAtomicOp::Cas => {
                panic!("Compare atomic ops must use the compare path")
            }
            _ => {}
        };
        let src = op.src().cast::<OFI>();
        // SAFETY: `op.src()` points at the op's single operand, a valid `T` with the same size and layout as `OFI` (fn contract), so a one-element `OFI` slice is in bounds.
        let buf = unsafe { std::slice::from_raw_parts(src, 1) };
        let cg = &self.ofi.comm_group;
        cg.post_put(blocking, || {
            // SAFETY: inject-size atomic: `buf` is copied by the provider at post time, `remote_dst_addr`/`remote_key` come from this allocation's remote info with `offset` bounds-checked by the assert above, and `OFI` matches the operation's datatype.
            unsafe {
                cg.ep.atomic_inject_to(
                    buf,
                    &cg.mapped_addresses[pe],
                    remote_dst_addr,
                    &remote_key,
                    op.into(),
                )
            }
        })?;
        Ok(())
    }

    pub(crate) fn atomic_fetch_op_inner<T: 'static>(
        &self,
        pe: usize,
        offset: usize,
        op: &LamellarAtomicOp<T>,
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr::<T>(pe, offset_bytes) {
                crate::lamellae::comm::atomic::net_atomic_fetch_op(op, &addr, result.as_mut_ptr());
                return Ok(());
            }
        }
        unsafe {
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
                self.typed_atomic_fetch_op::<T, u8>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
                self.typed_atomic_fetch_op::<T, u16>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
                self.typed_atomic_fetch_op::<T, u32>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
                self.typed_atomic_fetch_op::<T, u64>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u128>() {
                self.typed_atomic_fetch_op::<T, u128>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
                self.typed_atomic_fetch_op::<T, usize>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
                self.typed_atomic_fetch_op::<T, i8>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
                self.typed_atomic_fetch_op::<T, i16>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
                self.typed_atomic_fetch_op::<T, i32>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
                self.typed_atomic_fetch_op::<T, i64>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i128>() {
                self.typed_atomic_fetch_op::<T, i128>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
                self.typed_atomic_fetch_op::<T, isize>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
                self.typed_atomic_fetch_op::<T, f32>(pe, offset, op, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f64>() {
                self.typed_atomic_fetch_op::<T, f64>(pe, offset, op, result, blocking)
            } else {
                panic!("Unsupported atomic operation type");
            }
        }
    }

    /// # Safety
    /// `OFI` must be the libfabric type with the same size and layout as `T`, `op` must hold a valid source value,
    /// `result` must be valid and exclusively accessible until the fetch completes, and `offset` (in `T` units) must address an element inside this allocation.
    unsafe fn typed_atomic_fetch_op<T, OFI: AsFiType>(
        &self,
        pe: usize,
        offset: usize,
        op: &LamellarAtomicOp<T>,
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let offset = offset * std::mem::size_of::<T>(); //we allocate memoryregions from libfabric as u8;
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes()); //we use num_bytes instead of mem.len() to allow for sub-allocations, offset + 1 because atomics operate on a single element and we verifying we arent missaligned
        let remote_alloc_info = self.remote_allocs.get(&pe).expect(&format!(
            "PE {} is not part of the sub allocation group",
            pe
        ));
        let remote_dst_addr = unsafe { remote_alloc_info.mem_address().add(offset) };
        let remote_key = remote_alloc_info.key();

        // let res = std::mem::transmute::<&mut [T], &mut [OFI]>(result);
        // SAFETY: `T` and `OFI` have the same size and layout (fn contract), so reinterpreting the `result` slice as `[OFI]` keeps the same length and bounds; the exclusive borrow of `result` is carried over.
        let res = unsafe { &mut *(std::ptr::from_mut::<[T]>(result) as *mut [OFI]) };
        let cg = &self.ofi.comm_group;

        match op {
            LamellarAtomicOp::FetchSub(_) => unreachable!(
                "AUDIT-ATOMSUB1: Sub/FetchSub reach the backend as Sum/FetchSum (AtomicOp::sub_as_sum)"
            ),
            LamellarAtomicOp::Min(_)
            | LamellarAtomicOp::Max(_)
            | LamellarAtomicOp::Sum(_)
            | LamellarAtomicOp::Sub(_)
            | LamellarAtomicOp::Prod(_)
            | LamellarAtomicOp::BitOr(_)
            | LamellarAtomicOp::BitXor(_)
            | LamellarAtomicOp::BitAnd(_) => {
                panic!("Non-fetch atomic ops must use the non-fetch path")
            }
            LamellarAtomicOp::Cas => {
                panic!("Compare atomic ops must use the compare path")
            }
            _ => {}
        };
        let src = op.src().cast::<OFI>();
        // SAFETY: `op.src()` points at the op's single operand, a valid `T` with the same size and layout as `OFI` (fn contract), so a one-element `OFI` slice is in bounds.
        let buf = unsafe { std::slice::from_raw_parts(src, 1) };
        cg.post_get(blocking, || {
            // SAFETY: `buf` is a valid operand, `res` is exclusive result storage of matching type, and `remote_dst_addr`/`remote_key` come from this allocation's remote info with `offset` bounds-checked by the assert above; the caller keeps `result` alive until the fetch completes.
            unsafe {
                cg.ep.fetch_atomic_from(
                    buf,
                    None,
                    res,
                    None,
                    &cg.mapped_addresses[pe],
                    remote_dst_addr,
                    &remote_key,
                    op.into(),
                )
            }
        })?;

        Ok(())
    }

    pub(crate) fn atomic_compare_exchange_op_inner<T: 'static + Copy>(
        &self,
        pe: usize,
        offset: usize,
        current: *const T,
        new: *const T,
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr::<T>(pe, offset_bytes) {
                // SAFETY: `current` and `new` point to valid values of `T` (fn contract of the typed paths).
                let (current, new) = unsafe { (*current, *new) };
                result[0] = match crate::lamellae::comm::atomic::net_atomic_compare_exchange(
                    current, new, &addr,
                ) {
                    Ok(old) | Err(old) => old,
                };
                return Ok(());
            }
        }
        unsafe {
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
                self.typed_atomic_compare_exchange_op::<T, u8>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
                self.typed_atomic_compare_exchange_op::<T, u16>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
                self.typed_atomic_compare_exchange_op::<T, u32>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
                self.typed_atomic_compare_exchange_op::<T, u64>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u128>() {
                self.typed_atomic_compare_exchange_op::<T, u128>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
                self.typed_atomic_compare_exchange_op::<T, usize>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
                self.typed_atomic_compare_exchange_op::<T, i8>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
                self.typed_atomic_compare_exchange_op::<T, i16>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
                self.typed_atomic_compare_exchange_op::<T, i32>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
                self.typed_atomic_compare_exchange_op::<T, i64>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i128>() {
                self.typed_atomic_compare_exchange_op::<T, i128>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
                self.typed_atomic_compare_exchange_op::<T, isize>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
                self.typed_atomic_compare_exchange_op::<T, f32>(
                    pe, offset, current, new, result, blocking,
                )
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f64>() {
                self.typed_atomic_compare_exchange_op::<T, f64>(
                    pe, offset, current, new, result, blocking,
                )
            } else {
                panic!("Unsupported atomic operation type");
            }
        }
    }

    /// # Safety
    /// `OFI` must be the libfabric type with the same size and layout as `T`, `current` and `new` must point to valid `T` values,
    /// `result` must be valid and exclusively accessible until the operation completes, and `offset` (in `T` units) must address an element inside this allocation.
    unsafe fn typed_atomic_compare_exchange_op<T, OFI: AsFiType>(
        &self,
        pe: usize,
        offset: usize,
        current: *const T,
        new: *const T,
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let remote_alloc_info = self.remote_allocs.get(&pe).expect(&format!(
            "PE {} is not part of the sub allocation group",
            pe
        ));
        // SAFETY: the assert above bounds `offset + size_of::<T>()` by `num_bytes()`, so the address stays inside the remote allocation's registered range.
        let remote_dst_addr = unsafe { remote_alloc_info.mem_address().add(offset) };
        let remote_key = remote_alloc_info.key();

        // SAFETY: `new` and `current` point to valid values of `T`, which has the same size and layout as `OFI` (fn contract), so one-element `OFI` slices are in bounds.
        let new_slice = unsafe { std::slice::from_raw_parts(new.cast::<OFI>(), 1) };
        // SAFETY: see `new_slice` above: `current` points to a valid `T`, which has the same size and layout as `OFI`.
        let current_slice = unsafe { std::slice::from_raw_parts(current.cast::<OFI>(), 1) };
        // SAFETY: `T` and `OFI` have the same size and layout (fn contract), so reinterpreting the `result` slice as `[OFI]` keeps the same length and bounds; the exclusive borrow of `result` is carried over.
        let res = unsafe { &mut *(std::ptr::from_mut::<[T]>(result) as *mut [OFI]) };
        let cg = &self.ofi.comm_group;
        cg.post_get(blocking, || {
            // SAFETY: `new_slice`, `current_slice` and `res` are valid, correctly typed single-element buffers, and `remote_dst_addr`/`remote_key` come from this allocation's remote info with `offset` bounds-checked by the assert above; the caller keeps `result` alive until completion.
            unsafe {
                cg.ep.compare_atomic_swap_to(
                    new_slice,
                    None,
                    current_slice,
                    None,
                    res,
                    None,
                    &cg.mapped_addresses[pe],
                    remote_dst_addr,
                    &remote_key,
                )
            }
        })?;

        Ok(())
    }

    pub(crate) fn allreduce_inplace_inner<T: 'static>(
        &self,
        op: &AllReduceOp,
        src_and_result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let dst = unsafe {
            std::slice::from_raw_parts_mut(src_and_result.as_mut_ptr(), src_and_result.len())
        };
        self.allreduce_inner(op, src_and_result, dst, blocking)
    }

    pub(crate) fn allreduce_inner<T: 'static>(
        &self,
        op: &AllReduceOp,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        unsafe {
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
                self.typed_allreduce::<T, u8>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
                self.typed_allreduce::<T, u16>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
                self.typed_allreduce::<T, u32>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
                self.typed_allreduce::<T, u64>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u128>() {
                self.typed_allreduce::<T, u128>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
                self.typed_allreduce::<T, usize>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
                self.typed_allreduce::<T, i8>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
                self.typed_allreduce::<T, i16>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
                self.typed_allreduce::<T, i32>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
                self.typed_allreduce::<T, i64>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i128>() {
                self.typed_allreduce::<T, i128>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
                self.typed_allreduce::<T, isize>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
                self.typed_allreduce::<T, f32>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f64>() {
                self.typed_allreduce::<T, f64>(op, src, result, blocking)
            } else {
                panic!("Unsupported allreduce operation type");
            }
        }
    }

    unsafe fn typed_allreduce<T, OFI: AsFiType>(
        &self,
        op: &AllReduceOp,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let res = unsafe { &mut *(std::ptr::from_mut::<[T]>(result) as *mut [OFI]) };
        let buf = unsafe { std::mem::transmute::<&[T], &[OFI]>(src) };
        let cg = &self.ofi.comm_group;
        let mc = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for allreduce");
        cg.post_collective(blocking, || {
            cg.ep.allreduce(
                buf,
                None,
                res,
                None,
                mc,
                op.into(),
                CollectiveOptions::default(),
            )
        })?;

        Ok(())
    }
    // pub(crate) fn reduce_inplace_inner<T: 'static>(
    //     &self,
    //     op: &LamellarReduceOp,
    //     root_pe: Option<usize>,
    //     blocking: bool,
    // ) -> Result<(), libfabric::error::Error> {
    //     let dst = unsafe {std::slice::from_raw_parts_mut(self.start() as *mut T, self.num_bytes()/std::mem::size_of::<T>())};
    //     let slice_or_pe = if let Some(root) = root_pe {
    //         RootOrSliceMut::NotRoot(root)
    //     }
    //     else {
    //         RootOrSliceMut::Root(dst)
    //     };

    //     self.reduce_inner(op, slice_or_pe, blocking)
    // }

    pub(crate) fn allgather_inner<T: 'static>(
        &self,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        unsafe {
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
                self.typed_allgather::<T, u8>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
                self.typed_allgather::<T, u16>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
                self.typed_allgather::<T, u32>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
                self.typed_allgather::<T, u64>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u128>() {
                self.typed_allgather::<T, u128>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
                self.typed_allgather::<T, usize>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
                self.typed_allgather::<T, i8>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
                self.typed_allgather::<T, i16>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
                self.typed_allgather::<T, i32>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
                self.typed_allgather::<T, i64>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i128>() {
                self.typed_allgather::<T, i128>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
                self.typed_allgather::<T, isize>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
                self.typed_allgather::<T, f32>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f64>() {
                self.typed_allgather::<T, f64>(src, result, blocking)
            } else {
                panic!("Unsupported allgather operation type");
            }
        }
    }

    unsafe fn typed_allgather<T, OFI: AsFiType>(
        &self,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let res = unsafe { &mut *(std::ptr::from_mut::<[T]>(result) as *mut [OFI]) };
        let buf = unsafe { std::mem::transmute::<&[T], &[OFI]>(src) };
        let cg = &self.ofi.comm_group;
        let mc = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for allgather");
        cg.post_collective(blocking, || {
            cg.ep
                .allgather(buf, None, res, None, mc, CollectiveOptions::default())
        })?;

        Ok(())
    }

    pub(crate) fn alltoall_inner<T: 'static>(
        &self,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        unsafe {
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
                self.typed_alltoall::<T, u8>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
                self.typed_alltoall::<T, u16>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
                self.typed_alltoall::<T, u32>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
                self.typed_alltoall::<T, u64>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u128>() {
                self.typed_alltoall::<T, u128>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
                self.typed_alltoall::<T, usize>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
                self.typed_alltoall::<T, i8>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
                self.typed_alltoall::<T, i16>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
                self.typed_alltoall::<T, i32>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
                self.typed_alltoall::<T, i64>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i128>() {
                self.typed_alltoall::<T, i128>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
                self.typed_alltoall::<T, isize>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
                self.typed_alltoall::<T, f32>(src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f64>() {
                self.typed_alltoall::<T, f64>(src, result, blocking)
            } else {
                panic!("Unsupported alltoall operation type");
            }
        }
    }

    unsafe fn typed_alltoall<T, OFI: AsFiType>(
        &self,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let res = unsafe { &mut *(std::ptr::from_mut::<[T]>(result) as *mut [OFI]) };
        let buf = unsafe { std::mem::transmute::<&[T], &[OFI]>(src) };
        let cg = &self.ofi.comm_group;
        let mc = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for alltoall");
        cg.post_collective(blocking, || {
            cg.ep
                .alltoall(buf, None, res, None, mc, CollectiveOptions::default())
        })?;

        Ok(())
    }

    pub(crate) fn reduce_inner<T: 'static>(
        &self,
        op: &LamellarReduceOp,
        src: &[T],
        slice_or_pe: RootOrSliceMut<T>,
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        unsafe {
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
                self.typed_reduce::<T, u8>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
                self.typed_reduce::<T, u16>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
                self.typed_reduce::<T, u32>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
                self.typed_reduce::<T, u64>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u128>() {
                self.typed_reduce::<T, u128>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
                self.typed_reduce::<T, usize>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
                self.typed_reduce::<T, i8>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
                self.typed_reduce::<T, i16>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
                self.typed_reduce::<T, i32>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
                self.typed_reduce::<T, i64>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i128>() {
                self.typed_reduce::<T, i128>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
                self.typed_reduce::<T, isize>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
                self.typed_reduce::<T, f32>(op, src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f64>() {
                self.typed_reduce::<T, f64>(op, src, slice_or_pe, blocking)
            } else {
                panic!("Unsupported allreduce operation type");
            }
        }
    }

    unsafe fn typed_reduce<T, OFI: AsFiType>(
        &self,
        op: &LamellarReduceOp,
        src: &[T],
        slice_or_pe: RootOrSliceMut<'_, T>,
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let cg = &self.ofi.comm_group;
        let mc = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for collective reduce");
        let (result, root_pe) = match slice_or_pe {
            RootOrSliceMut::Root(result) => (Some(result), self.team_pe()),
            RootOrSliceMut::NotRoot(root_pe) => (None, root_pe),
        };

        let buf = unsafe { std::mem::transmute::<&[T], &[OFI]>(src) };
        let res = match result {
            Some(res) => unsafe { std::mem::transmute::<&mut [T], &mut [OFI]>(res) },
            None => {
                let res_buf =
                    unsafe { std::slice::from_raw_parts_mut(src.as_ptr().cast_mut(), src.len()) }; // if result is None, we are doing an in-place reduce or we reduce on a non-root PE, so we can reuse the source buffer as the destination buffer since it is either the destination or will be ignored by non-root PEs
                unsafe { std::mem::transmute::<&mut [T], &mut [OFI]>(res_buf) }
            }
        };
        cg.post_collective(blocking, || {
            cg.ep.reduce(
                buf,
                None,
                res,
                None,
                mc,
                &cg.mapped_addresses[root_pe],
                op.into(),
                CollectiveOptions::default(),
            )
        })?;

        Ok(())
    }

    pub(crate) fn gather_inner<T: 'static>(
        &self,
        src: &[T],
        slice_or_pe: RootOrSliceMut<T>,
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        unsafe {
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
                self.typed_gather::<T, u8>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
                self.typed_gather::<T, u16>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
                self.typed_gather::<T, u32>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
                self.typed_gather::<T, u64>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
                self.typed_gather::<T, usize>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
                self.typed_gather::<T, i8>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
                self.typed_gather::<T, i16>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
                self.typed_gather::<T, i32>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
                self.typed_gather::<T, i64>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
                self.typed_gather::<T, isize>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u128>() {
                self.typed_gather::<T, u128>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i128>() {
                self.typed_gather::<T, i128>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
                self.typed_gather::<T, f32>(src, slice_or_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f64>() {
                self.typed_gather::<T, f64>(src, slice_or_pe, blocking)
            } else {
                panic!("Unsupported allreduce operation type");
            }
        }
    }

    unsafe fn typed_gather<T, OFI: AsFiType>(
        &self,
        src: &[T],
        slice_or_pe: RootOrSliceMut<'_, T>,
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let cg = &self.ofi.comm_group;
        let mc = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for collective reduce");
        let (result, root_pe) = match slice_or_pe {
            RootOrSliceMut::Root(result) => (Some(result), self.team_pe()),
            RootOrSliceMut::NotRoot(root_pe) => (None, root_pe),
        };
        let res = match result {
            Some(res) => unsafe { std::mem::transmute::<&mut [T], &mut [OFI]>(res) },
            None => {
                let res_buf =
                    unsafe { std::slice::from_raw_parts_mut(src.as_ptr().cast_mut(), src.len()) }; // if result is None, we are a non-root PE, so we can reuse the source buffer as the destination buffer since it will be ignored.
                unsafe { std::mem::transmute::<&mut [T], &mut [OFI]>(res_buf) }
            }
        };
        let buf = unsafe { std::mem::transmute::<&[T], &[OFI]>(src) };
        cg.post_collective(blocking, || {
            cg.ep.gather(
                buf,
                None,
                res,
                None,
                mc,
                &cg.mapped_addresses[root_pe],
                CollectiveOptions::default(),
            )
        })?;

        Ok(())
    }

    pub(crate) fn broadcast_inner<T: 'static>(
        &self,
        root_src: RootSrcOrSliceMut<T>,
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        unsafe {
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
                self.typed_broadcast::<T, u8>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
                self.typed_broadcast::<T, u16>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
                self.typed_broadcast::<T, u32>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
                self.typed_broadcast::<T, u64>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
                self.typed_broadcast::<T, usize>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
                self.typed_broadcast::<T, i8>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
                self.typed_broadcast::<T, i16>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
                self.typed_broadcast::<T, i32>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
                self.typed_broadcast::<T, i64>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
                self.typed_broadcast::<T, isize>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u128>() {
                self.typed_broadcast::<T, u128>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i128>() {
                self.typed_broadcast::<T, i128>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
                self.typed_broadcast::<T, f32>(root_src, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f64>() {
                self.typed_broadcast::<T, f64>(root_src, blocking)
            } else {
                panic!("Unsupported broadcast operation type");
            }
        }
    }

    unsafe fn typed_broadcast<T, OFI: AsFiType>(
        &self,
        slice_or_pe: RootSrcOrSliceMut<'_, T>,
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let cg = &self.ofi.comm_group;
        let mc = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for collective reduce");
        let (result, root_pe, is_root) = match slice_or_pe {
            RootSrcOrSliceMut::Root(src) => (src, self.team_pe(), true),
            RootSrcOrSliceMut::NotRoot(result, root_pe) => (result, root_pe, false),
        };
        let res = unsafe { std::mem::transmute::<&mut [T], &mut [OFI]>(result) };
        // libfabric's collective provider overruns the buffer when its length is not a multiple of the group size;
        // `broadcast_padded` goes through a padded copy in that case (see it)
        crate::lamellae::collective::broadcast_padded(
            res,
            self.num_pes(),
            is_root,
            blocking,
            |buf, blocking| {
                cg.post_collective(blocking, || {
                    cg.ep.broadcast(
                        buf,
                        None,
                        mc,
                        &cg.mapped_addresses[root_pe],
                        CollectiveOptions::default(),
                    )
                })
            },
        )?;

        Ok(())
    }

    pub(crate) fn scatter_inner<T: 'static>(
        &self,
        res: &mut [T],
        src_or_root_pe: RootSrcSliceOrNone<'_, T>,
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        unsafe {
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
                self.typed_scatter::<T, u8>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
                self.typed_scatter::<T, u16>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
                self.typed_scatter::<T, u32>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
                self.typed_scatter::<T, u64>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
                self.typed_scatter::<T, usize>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
                self.typed_scatter::<T, i8>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
                self.typed_scatter::<T, i16>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
                self.typed_scatter::<T, i32>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
                self.typed_scatter::<T, i64>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
                self.typed_scatter::<T, isize>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u128>() {
                self.typed_scatter::<T, u128>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i128>() {
                self.typed_scatter::<T, i128>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
                self.typed_scatter::<T, f32>(res, src_or_root_pe, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f64>() {
                self.typed_scatter::<T, f64>(res, src_or_root_pe, blocking)
            } else {
                panic!("Unsupported scatter operation type");
            }
        }
    }

    unsafe fn typed_scatter<T, OFI: AsFiType>(
        &self,
        res: &mut [T],
        src_or_root_pe: RootSrcSliceOrNone<'_, T>,
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let cg = &self.ofi.comm_group;
        let mc = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for collective reduce");

        let res = unsafe { std::mem::transmute::<&mut [T], &mut [OFI]>(res) };

        let (src, root_pe) = match src_or_root_pe {
            RootSrcSliceOrNone::Root(src) => (
                unsafe { std::mem::transmute::<&[T], &[OFI]>(src) },
                self.team_pe(),
            ),
            RootSrcSliceOrNone::NotRoot(root_pe) => (
                unsafe { std::slice::from_raw_parts(res.as_ptr(), res.len()) },
                root_pe,
            ),
        };

        cg.post_collective(blocking, || {
            cg.ep.scatter(
                src,
                None,
                res,
                None,
                mc,
                &cg.mapped_addresses[root_pe],
                CollectiveOptions::default(),
            )
        })?;

        Ok(())
    }

    pub(crate) fn reduce_scatter_inner<T: 'static>(
        &self,
        op: &AllReduceOp,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        unsafe {
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
                self.typed_reduce_scatter::<T, u8>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
                self.typed_reduce_scatter::<T, u16>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
                self.typed_reduce_scatter::<T, u32>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
                self.typed_reduce_scatter::<T, u64>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
                self.typed_reduce_scatter::<T, usize>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
                self.typed_reduce_scatter::<T, i8>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
                self.typed_reduce_scatter::<T, i16>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
                self.typed_reduce_scatter::<T, i32>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
                self.typed_reduce_scatter::<T, i64>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
                self.typed_reduce_scatter::<T, isize>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u128>() {
                self.typed_reduce_scatter::<T, u128>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i128>() {
                self.typed_reduce_scatter::<T, i128>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
                self.typed_reduce_scatter::<T, f32>(op, src, result, blocking)
            } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f64>() {
                self.typed_reduce_scatter::<T, f64>(op, src, result, blocking)
            } else {
                panic!("Unsupported reduce operation type");
            }
        }
    }

    unsafe fn typed_reduce_scatter<T, OFI: AsFiType>(
        &self,
        op: &AllReduceOp,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<(), libfabric::error::Error> {
        let res = unsafe { &mut *(std::ptr::from_mut::<[T]>(result) as *mut [OFI]) };
        let buf = unsafe { std::mem::transmute::<&[T], &[OFI]>(src) };
        let cg = &self.ofi.comm_group;
        let mc = self
            .mcast_group
            .as_ref()
            .expect("No multicast group for allreduce");
        cg.post_collective(blocking, || {
            cg.ep.reduce_scatter(
                buf,
                None,
                res,
                None,
                mc,
                op.into(),
                CollectiveOptions::default(),
            )
        })?;

        Ok(())
    }

    pub(crate) fn wait(&self) -> Result<(), libfabric::error::Error> {
        self.ofi.comm_group.wait_all()
    }

    /// Only this PE's puts and gets on the allocation's fabric, not collectives (see `CommAllocInner::wait_rma`).
    pub(crate) fn wait_rma(&self) -> Result<(), libfabric::error::Error> {
        self.ofi.comm_group.wait_rma()
    }
}

impl Drop for LibfabricSafeBasicAlloc {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop LibfabricSafeBasicAlloc");
        let fabric_ref_count = self.decrement_fabric_ref_count();
        debug!(target: "libfabric", "Dropping LibfabricSafeBasicAlloc: {:x} - {:x} ref_cnt(before drop) {}", self.range.start,self.range.end, fabric_ref_count);

        match &self.alloc_table {
            AllocTable::Fabric(alloc_table) => {
                if fabric_ref_count == 2 {
                    debug!(target: "libfabric", "Dropping fabric LibfabricSafeBasicAlloc: {:?}", self);
                    alloc_table.remove_from_alloc(self);
                }
            }
            AllocTable::Runtime(rt_alloc_table, addr, fabric_alloc_table) => {
                let rt_ref_count = self.decrement_rt_ref_count();
                if rt_ref_count == 1 {
                    debug!(target: "libfabric", "Freeing runtime LibfabricSafeBasicAlloc: {:?}",  self);

                    rt_alloc_table.free(*addr).expect(&format!(
                        "[{:?}] Error removing from runtime alloc table {:x}",
                        std::thread::current().id(),
                        addr
                    ));
                }
                if fabric_ref_count == 2 {
                    debug!(target: "libfabric", "Dropping fabric LibfabricSafeBasicAlloc from rt LibfabricSafeBasicAlloc: {:?}", self);
                    fabric_alloc_table.remove_from_alloc(self);
                }
            }
        }
        trace!(target: "drop", "end drop LibfabricSafeBasicAlloc");
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OneSidedLibfabricSafeBasicAlloc {
    pub(crate) remote_pe: usize,
    pub(crate) alloc: LibfabricSafeBasicAlloc,
}

impl OneSidedLibfabricSafeBasicAlloc {
    pub(crate) fn num_bytes(&self) -> usize {
        self.alloc.num_bytes()
    }
    pub(crate) fn start(&self) -> usize {
        self.alloc.start()
    }
    pub(crate) fn sub_alloc(&self, offset: usize, len: usize) -> AllocResult<Self> {
        let sub_alloc = self.alloc.sub_alloc(offset, len)?;
        Ok(OneSidedLibfabricSafeBasicAlloc {
            remote_pe: self.remote_pe,
            alloc: sub_alloc,
        })
    }
}

impl From<OneSidedLibfabricSafeBasicAlloc> for CommAlloc {
    fn from(alloc: OneSidedLibfabricSafeBasicAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::OneSidedLibfabricSafeBasicAlloc(alloc)),
            // alloc_type: CommAllocType::Remote,
        }
    }
}

impl<T> From<&LamellarAtomicOp<T>> for AtomicOp {
    fn from(op: &LamellarAtomicOp<T>) -> Self {
        match op {
            LamellarAtomicOp::Min(_) => AtomicOp::Min,
            LamellarAtomicOp::Max(_) => AtomicOp::Max,
            LamellarAtomicOp::Sum(_) => AtomicOp::Sum,
            LamellarAtomicOp::Sub(_) => AtomicOp::Sum, // Sub can be implemented as Add with negative value
            LamellarAtomicOp::Prod(_) => AtomicOp::Prod,
            LamellarAtomicOp::BitOr(_) => AtomicOp::Bor,
            LamellarAtomicOp::BitXor(_) => AtomicOp::Bxor,
            LamellarAtomicOp::BitAnd(_) => AtomicOp::Band,
            LamellarAtomicOp::Write(_) => AtomicOp::AtomicWrite,
            _ => panic!("unexpected atomic op"),
        }
    }
}

impl<T> From<&mut LamellarAtomicOp<T>> for AtomicOp {
    fn from(op: &mut LamellarAtomicOp<T>) -> Self {
        match op {
            LamellarAtomicOp::Min(_) => AtomicOp::Min,
            LamellarAtomicOp::Max(_) => AtomicOp::Max,
            LamellarAtomicOp::Sum(_) => AtomicOp::Sum,
            LamellarAtomicOp::Sub(_) => AtomicOp::Sum, // Sub can be implemented as Add with negative value
            LamellarAtomicOp::Prod(_) => AtomicOp::Prod,
            // LamellarAtomicOp::LogicalOr(_) => AtomicOp::Lor,
            // LamellarAtomicOp::LogicalXor(_) => AtomicOp::Lxor,
            // LamellarAtomicOp::LogicalAnd(_) => AtomicOp::Land,
            LamellarAtomicOp::BitOr(_) => AtomicOp::Bor,
            LamellarAtomicOp::BitXor(_) => AtomicOp::Bxor,
            LamellarAtomicOp::BitAnd(_) => AtomicOp::Band,
            LamellarAtomicOp::Write(_) => AtomicOp::AtomicWrite,
            _ => panic!("unexpected atomic op"),
        }
    }
}

impl<T> From<&LamellarAtomicOp<T>> for FetchAtomicOp {
    fn from(op: &LamellarAtomicOp<T>) -> Self {
        match op {
            LamellarAtomicOp::FetchMin(_) => FetchAtomicOp::Min,
            LamellarAtomicOp::FetchMax(_) => FetchAtomicOp::Max,
            LamellarAtomicOp::FetchSum(_) | LamellarAtomicOp::FetchSub(_) => FetchAtomicOp::Sum,
            LamellarAtomicOp::FetchProd(_) => FetchAtomicOp::Prod,
            LamellarAtomicOp::FetchBitOr(_) => FetchAtomicOp::Bor,
            LamellarAtomicOp::FetchBitXor(_) => FetchAtomicOp::Bxor,
            LamellarAtomicOp::FetchBitAnd(_) => FetchAtomicOp::Band,
            LamellarAtomicOp::Write(_) => FetchAtomicOp::AtomicWrite,
            LamellarAtomicOp::Read(_) => FetchAtomicOp::AtomicRead,
            LamellarAtomicOp::Cas => panic!("Cas conversion to FetchAtomicOp not supported"),
            _ => panic!("Non-fetch atomic ops must use non-fetch path"),
        }
    }
}

impl<T> From<&mut LamellarAtomicOp<T>> for FetchAtomicOp {
    fn from(op: &mut LamellarAtomicOp<T>) -> Self {
        match op {
            LamellarAtomicOp::FetchMin(_) => FetchAtomicOp::Min,
            LamellarAtomicOp::FetchMax(_) => FetchAtomicOp::Max,
            LamellarAtomicOp::FetchSum(_) => FetchAtomicOp::Sum,
            LamellarAtomicOp::FetchSub(_) => FetchAtomicOp::Sum,
            LamellarAtomicOp::FetchProd(_) => FetchAtomicOp::Prod,
            LamellarAtomicOp::FetchBitOr(_) => FetchAtomicOp::Bor,
            LamellarAtomicOp::FetchBitXor(_) => FetchAtomicOp::Bxor,
            LamellarAtomicOp::FetchBitAnd(_) => FetchAtomicOp::Band,
            LamellarAtomicOp::Write(_) => FetchAtomicOp::AtomicWrite,
            LamellarAtomicOp::Read(_) => FetchAtomicOp::AtomicRead,
            _ => panic!("Non-fetch atomic ops must use non-fetch path"),
        }
    }
}

impl<T> From<LamellarAtomicOp<T>> for AtomicOp {
    fn from(op: LamellarAtomicOp<T>) -> Self {
        match op {
            LamellarAtomicOp::Min(_) => AtomicOp::Min,
            LamellarAtomicOp::Max(_) => AtomicOp::Max,
            LamellarAtomicOp::Sum(_) => AtomicOp::Sum,
            LamellarAtomicOp::Prod(_) => AtomicOp::Prod,
            LamellarAtomicOp::BitOr(_) => AtomicOp::Bor,
            LamellarAtomicOp::BitXor(_) => AtomicOp::Bxor,
            LamellarAtomicOp::BitAnd(_) => AtomicOp::Band,
            LamellarAtomicOp::Write(_) => AtomicOp::AtomicWrite,
            _ => panic!("unexpected atomic op"),
        }
    }
}

impl<T> From<LamellarAtomicOp<T>> for FetchAtomicOp {
    fn from(op: LamellarAtomicOp<T>) -> Self {
        match op {
            LamellarAtomicOp::FetchMin(_) => FetchAtomicOp::Min,
            LamellarAtomicOp::FetchMax(_) => FetchAtomicOp::Max,
            LamellarAtomicOp::FetchSum(_) | LamellarAtomicOp::FetchSub(_) => FetchAtomicOp::Sum,
            LamellarAtomicOp::FetchProd(_) => FetchAtomicOp::Prod,
            LamellarAtomicOp::FetchBitOr(_) => FetchAtomicOp::Bor,
            LamellarAtomicOp::FetchBitXor(_) => FetchAtomicOp::Bxor,
            LamellarAtomicOp::FetchBitAnd(_) => FetchAtomicOp::Band,
            LamellarAtomicOp::Write(_) => FetchAtomicOp::AtomicWrite,
            LamellarAtomicOp::Read(_) => FetchAtomicOp::AtomicRead,
            LamellarAtomicOp::Cas => panic!("Cas conversion to FetchAtomicOp not supported"),
            _ => panic!("Non-fetch atomic ops must use non-fetch path"),
        }
    }
}

impl From<LamellarReduceOp> for ReduceOp {
    fn from(op: LamellarReduceOp) -> Self {
        match op {
            LamellarReduceOp::Min => ReduceOp::Min,
            LamellarReduceOp::Max => ReduceOp::Max,
            LamellarReduceOp::Sum => ReduceOp::Sum,
            LamellarReduceOp::Prod => ReduceOp::Prod,
            // CollectiveReduceOp::LogicalOr => ReduceOp::Lor,
            // CollectiveReduceOp::LogicalXor => ReduceOp::Lxor,
            // CollectiveReduceOp::LogicalAnd => ReduceOp::Land,
            LamellarReduceOp::BitOr => ReduceOp::Bor,
            LamellarReduceOp::BitXor => ReduceOp::Bxor,
            LamellarReduceOp::BitAnd => ReduceOp::Band,
        }
    }
}

impl From<&LamellarReduceOp> for ReduceOp {
    fn from(op: &LamellarReduceOp) -> Self {
        match op {
            LamellarReduceOp::Min => ReduceOp::Min,
            LamellarReduceOp::Max => ReduceOp::Max,
            LamellarReduceOp::Sum => ReduceOp::Sum,
            LamellarReduceOp::Prod => ReduceOp::Prod,
            // CollectiveReduceOp::LogicalOr => ReduceOp::Lor,
            // CollectiveReduceOp::LogicalXor => ReduceOp::Lxor,
            // CollectiveReduceOp::LogicalAnd => ReduceOp::Land,
            LamellarReduceOp::BitOr => ReduceOp::Bor,
            LamellarReduceOp::BitXor => ReduceOp::Bxor,
            LamellarReduceOp::BitAnd => ReduceOp::Band,
        }
    }
}

impl From<&LamellarReduceOp> for &ReduceOp {
    fn from(op: &LamellarReduceOp) -> Self {
        match op {
            LamellarReduceOp::Min => &ReduceOp::Min,
            LamellarReduceOp::Max => &ReduceOp::Max,
            LamellarReduceOp::Sum => &ReduceOp::Sum,
            LamellarReduceOp::Prod => &ReduceOp::Prod,
            // CollectiveReduceOp::LogicalOr => &ReduceOp::Lor,
            // CollectiveReduceOp::LogicalXor => &ReduceOp::Lxor,
            // CollectiveReduceOp::LogicalAnd => &ReduceOp::Land,
            LamellarReduceOp::BitOr => &ReduceOp::Bor,
            LamellarReduceOp::BitXor => &ReduceOp::Bxor,
            LamellarReduceOp::BitAnd => &ReduceOp::Band,
        }
    }
}
