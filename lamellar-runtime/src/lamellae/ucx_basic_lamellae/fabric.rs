use crate::lamellae::comm::atomic::AtomicOpType;
mod context;
mod endpoint;
mod memory_region;
mod worker;
// The UCX error type is shared with the other UCX backend.
use crate::lamellae::ucx_common::error;

use super::ucc::UccLib;
use crate::config;
use crate::lamellae::CollectiveOpKind;
use crate::lamellae::comm::staging::Try as StagingTry;
pub(crate) use crate::lamellae::comm::ucx_staging::{
    GetWait, StagedGet, UcxSlabBacking, UcxStagingWait,
};
use crate::lamellae::ucx_common::SLOT_TOKEN_BYTES;
use context::Context;
use endpoint::ATOMIC_PUT_TMP;
use endpoint::Endpoint;
pub(crate) use endpoint::UcxBasicRequest;
use memory_region::{MemoryHandle, MemoryHandleInner, RemoteAddressInfo};
use worker::{FlushState, Worker};

use crate::{
    lamellae::{
        AllocError, AllocResult, AllocationType, AtomicOp, CommAlloc, CommAllocAddr,
        CommAllocInner, FabricError,
        collective::{AllReduceOp, RootOrSliceMut, RootSrcOrSliceMut, RootSrcSliceOrNone},
        comm::alloc::*,
        ucx_basic_lamellae::ucc::{self, Error, UccContext, UccRequest, UccTeam},
    },
    lamellar_alloc::{BTreeAlloc, LamellarAlloc},
};

#[cfg(feature = "enable-on-node-shmem")]
use crate::lamellae::shmem_utils::{
    ShmemSegment, attach_shmem_segment, attach_xpmem_peers, create_xpmem_segment, use_xpmem,
};

use pmi::pmi::Pmi;
#[cfg(feature = "enable-on-node-shmem")]
use std::ffi::c_void;

use lamellar_ucx_sys::ucp_atomic_op_t;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    task::Poll,
};
use tracing::{debug, trace};

/// The world's registry of sub-allocation UCC teams (`ucc_sub_teams`), shared with those allocations so that the last
/// handle of one can remove its team.
type UccSubTeams = Arc<Mutex<Vec<Arc<UccTeam>>>>;

pub(crate) struct UcxBasicBarrier {
    counter: AtomicUsize,
    sub_counter: AtomicU32,
    num_pes: usize,
    my_pe: usize,
    buffer: UcxBasicAlloc,
    sub_buffer: UcxBasicAlloc,
    sub_last_seen: Mutex<Vec<u32>>,
}

/// Sets every local byte of the UCC bootstrap buffer to `u8::MAX` (the "not yet written" flag value), through a raw
/// pointer: peers write this buffer by RDMA during the bootstrap, so no `&mut` over it.
fn fill_oob_flags(alloc: &UcxBasicAlloc) {
    let (ptr, len) = alloc.local_range_ptr();
    // SAFETY: `ptr..ptr + len` is this PE's live registered range. Callers fill it between two world barriers, when
    // no peer is writing it and no reference to it is held.
    unsafe { std::ptr::write_bytes(ptr, u8::MAX, len) };
}

impl UcxBasicBarrier {
    fn new(num_pes: usize, my_pe: usize, buffer: UcxBasicAlloc) -> Self {
        trace!(target: "ucx", "PE {} creating barrier with num_pes: {}", my_pe, num_pes);
        let sub_buffer_size = std::mem::size_of::<u32>() * num_pes * 2;

        let full_buffer_size = buffer.data_num_bytes - sub_buffer_size;
        trace!(target: "ucx", "PE {} barrier buffer size: {} sub_buffer_size: {} full_buffer_size: {}", my_pe, buffer.data_num_bytes, sub_buffer_size, full_buffer_size);
        let full_buffer = buffer
            .sub_alloc(0, full_buffer_size)
            .expect("Failed to create full buffer for barrier");
        let sub_buffer = buffer
            .sub_alloc(full_buffer_size, sub_buffer_size)
            .expect("Failed to create sub buffer for barrier");
        UcxBasicBarrier {
            counter: AtomicUsize::new(1),
            sub_counter: AtomicU32::new(1),
            num_pes,
            my_pe,
            buffer: full_buffer,
            sub_buffer: sub_buffer,
            sub_last_seen: Mutex::new(vec![0u32; num_pes * 2]),
        }
    }

    fn sub_barrier(&self, pes: &[usize]) {
        let group_size = pes.len();
        let num_rounds = (group_size as f64).log2().ceil() as usize;
        let my_group_pe = pes.iter().position(|p| *p == self.my_pe).unwrap();
        let my_barrier = self.sub_counter.fetch_add(1, Ordering::SeqCst);
        let phase_offset = (my_barrier as usize & 1) * self.num_pes;
        let barrier_alloc = &self.sub_buffer;
        // The slots are written by peers' puts while this PE polls them, so no `&mut` (or `&`) over them: each poll is
        // an atomic load through a bounds-checked pointer.
        let slots_ptr = barrier_alloc.start() as *mut u32;
        let num_slots = barrier_alloc.local_range_ptr().1 / std::mem::size_of::<u32>();
        assert!(
            slots_ptr.is_aligned() && num_slots >= 2 * self.num_pes,
            "sub barrier buffer misaligned or smaller than its {} slots",
            2 * self.num_pes
        );
        let load_slot = |idx: usize| -> u32 {
            assert!(
                idx < num_slots,
                "sub barrier slot {idx} out of range ({num_slots})"
            );
            // SAFETY: `idx < num_slots` and the base is `u32`-aligned (checked above), so this is a live slot of the
            // registered buffer; peers write it only by RDMA and no reference to it exists.
            unsafe { std::sync::atomic::AtomicU32::from_ptr(slots_ptr.add(idx)) }
                .load(Ordering::Acquire)
        };
        let mut last_seen_guard = self.sub_last_seen.lock().unwrap();
        let last_seen_vec = last_seen_guard.as_mut_slice();
        trace!(target: "ucx", "PE {} entering sub barrier id: {my_barrier} with pes: {:?} ", self.my_pe, pes);

        //just do dissemination instead of 2-way dissemination, as its simpler to implement and sub_barrier is a place holder until we get UCC up and working
        for round in 0..num_rounds as usize {
            let send_pe = pes[(my_group_pe + (1 << round)) % group_size];
            let recv_pe = pes
                [(my_group_pe as i64 - (1 << round) as i64).rem_euclid(group_size as i64) as usize];
            trace!(target: "ucx", "PE {} sending sub barrier to PE {} in round {} with barrier value {} {:?}", self.my_pe, send_pe, round, my_barrier, last_seen_vec);
            unsafe {
                barrier_alloc.put_inner(
                    send_pe,
                    phase_offset + self.my_pe,
                    std::slice::from_ref(&my_barrier),
                    false,
                    false,
                );
            };
            trace!(target: "ucx", "PE {} waiting for sub barrier from PE {} in round {} with barrier value {} {:?}", self.my_pe, recv_pe, round, my_barrier, last_seen_vec);
            let recv_idx_0 = recv_pe;
            let recv_idx_1 = self.num_pes + recv_pe;
            loop {
                let cur_0 = load_slot(recv_idx_0);
                let cur_1 = load_slot(recv_idx_1);

                let ready_0 = cur_0 > last_seen_vec[recv_idx_0];
                let ready_1 = cur_1 > last_seen_vec[recv_idx_1];

                if ready_0 || ready_1 {
                    if ready_1 && (!ready_0 || cur_1 >= cur_0) {
                        last_seen_vec[recv_idx_1] = cur_1;
                    } else {
                        last_seen_vec[recv_idx_0] = cur_0;
                    }
                    break;
                }

                barrier_alloc.worker.progress();
                std::thread::yield_now();
            }
        }
        barrier_alloc.wait_rma();
        trace!(target: "ucx", "PE {} exiting sub barrier id: {my_barrier}  with pes: {:?}", self.my_pe, pes);
    }

    //n-way dissemnation barrier
    fn barrier(&self) {
        trace!(target: "ucx", "PE {} entering barrier", self.my_pe);
        let num_pes = self.num_pes;
        if num_pes <= 1 {
            return;
        }
        let (n, num_rounds) = if num_pes == 2 {
            (1usize, 1usize)
        } else {
            (
                2usize,
                ((num_pes as f64).log2() / (2 as f64).log2()).ceil() as usize,
            )
        };
        let my_pe = self.my_pe;
        let my_barrier = self.counter.fetch_add(1, Ordering::SeqCst);

        let barrier_alloc = &self.buffer;

        for round in 0..num_rounds as usize {
            trace!(target: "ucx", "PE {} starting round {}/{} of barrier", self.my_pe, round, num_rounds);
            for i in 1..=n {
                let send_pe = (my_pe + i * (n + 1).pow(round as u32)) % num_pes;
                unsafe {
                    barrier_alloc.put_inner(
                        send_pe,
                        round * n + i - 1,
                        std::slice::from_ref(&my_barrier),
                        false,
                        false,
                    );
                };
            }

            for i in 1..=n {
                // let _recv_pe = (my_pe as i64
                //     - i as i64 * (n as i64 + 1).pow(round as u32))
                // .rem_euclid(num_pes as i64);
                while my_barrier
                    > barrier_alloc.atomic_load_usize(round * n + i - 1, Ordering::SeqCst)
                {
                    barrier_alloc.worker.progress();
                    std::thread::yield_now();
                }
            }

            trace!(target: "ucx", "PE {} completed round {}/{} of barrier", self.my_pe, round, num_rounds);
        }
        barrier_alloc.wait_rma();
        trace!(target: "ucx","PE {} exiting barrier", self.my_pe);
    }
}

pub(crate) struct UcxBasicWorld {
    pmi: Arc<dyn Pmi>,
    pub(crate) my_pe: usize,
    pub(crate) num_pes: usize,
    #[cfg(feature = "enable-on-node-shmem")]
    same_node_pes: Vec<bool>,
    #[cfg(feature = "enable-on-node-shmem")]
    disable_on_node_shmem: bool,
    #[cfg(feature = "enable-on-node-shmem")]
    job_id: usize,
    context: Arc<Context>,
    worker: Arc<Worker>,
    endpoints: Vec<Arc<Endpoint>>,
    mem_handles: Arc<Mutex<Vec<UcxBasicAlloc>>>,
    remote_keys: Arc<Mutex<Vec<(UcxBasicAlloc, HashMap<usize, RemoteAddressInfo>)>>>,
    ucc_context: Option<Arc<UccContext>>,
    ucc_world_team: Option<Arc<UccTeam>>,
    /// The owner of every sub-allocation's UCC team. Allocation handles hold only `Weak` references, so `final_teardown`
    /// destroys every team, and then the UCC context, while the endpoints are still open, even when a handle outlives the
    /// world (UCX-LFBW-TD1).
    ucc_sub_teams: UccSubTeams,
    exchange_buffer: Option<UcxBasicAlloc>,
    barrier: Option<Arc<Mutex<UcxBasicBarrier>>>,
    ucc_world_buffer: Option<Arc<UcxBasicAlloc>>,
    /// Guards `final_teardown` so it runs exactly once no matter who calls
    /// it: UcxBasicComm::drop calls it explicitly (on a known-good thread), and
    /// Drop::drop below calls it too as a fallback. PMI barrier calls are
    /// not safe from an arbitrary OS thread, and Rust's implicit Arc-drop
    /// can run on any thread.
    teardown_done: AtomicBool,
}

#[cfg(feature = "enable-on-node-shmem")]
static UCX_SHMEM_ALLOC_ID: AtomicUsize = AtomicUsize::new(0);

impl std::fmt::Debug for UcxBasicWorld {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("UcxBasicWorld")
            .field("my_pe", &self.my_pe)
            .field("num_pes", &self.num_pes)
            .finish()
    }
}

#[lamellar_prof::prof]
impl UcxBasicWorld {
    pub(crate) fn new() -> Self {
        let my_pmi = crate::pmi_session::get()
            .map_err(|e| {
                eprintln!("Error initializing PMI: {:?}", e);
                FabricError::InitError(1)
            })
            .unwrap();
        let context = Context::new(my_pmi.clone()).unwrap();
        let worker = context.create_worker().unwrap();

        let addresses = worker.exchange_address(my_pmi.clone()).unwrap();

        // UCX-TLS1: name the unreachable peer, the status and the UCX settings instead of unwrapping a bare error.
        let my_rank = my_pmi.rank();
        let endpoints = addresses
            .iter()
            .enumerate()
            .map(|(pe, a)| {
                Endpoint::new(worker.clone(), a).unwrap_or_else(|e| {
                    panic!(
                        "{}",
                        crate::lamellae::comm::ucx_setup::endpoint_error_message_from_env(
                            "ucx-basic",
                            my_rank,
                            pe,
                            0,
                            &e,
                            &format!("{e:?}"),
                            e == error::Error::Unreachable,
                        )
                    )
                })
            })
            .collect::<Vec<_>>();

        let my_pe = my_pmi.rank();
        let num_pes = my_pmi.ranks().len();
        #[cfg(feature = "enable-on-node-shmem")]
        let disable_on_node_shmem = crate::env_var::on_node_shmem_disabled();
        #[cfg(feature = "enable-on-node-shmem")]
        let mut same_node_pes = vec![false; num_pes];
        #[cfg(feature = "enable-on-node-shmem")]
        if !disable_on_node_shmem {
            let pes_on_node = my_pmi.ranks_on_node(my_pmi.node());
            if !pes_on_node.is_empty() {
                for pe in pes_on_node {
                    if pe < num_pes {
                        same_node_pes[pe] = true;
                    }
                }
            }
        }
        #[cfg(feature = "enable-on-node-shmem")]
        crate::lamellae::shmem_utils::set_pes_on_node(same_node_pes.iter().filter(|b| **b).count());
        #[cfg(feature = "enable-on-node-shmem")]
        let job_id = my_pmi.job_id();
        let mem_handles = Arc::new(Mutex::new(Vec::new()));
        let remote_keys = Arc::new(Mutex::new(Vec::new()));
        let exchange_buffer = Self::initial_alloc(
            true,
            &context,
            &endpoints,
            &worker,
            my_pmi.clone(),
            num_pes,
            my_pe,
            #[cfg(feature = "enable-on-node-shmem")]
            &same_node_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            disable_on_node_shmem,
            #[cfg(feature = "enable-on-node-shmem")]
            job_id,
            mem_handles.clone(),
            remote_keys.clone(),
        )
        .unwrap();

        Self::warmup_peer_puts(&worker, &exchange_buffer, my_pe, num_pes);
        // UCX-BASIC-PROG1: with AM-emulated RMA (UD between nodes, e.g. RC+UD above RC's endpoint cap) a peer's warm-up
        // flush completes only once this PE has run the AM handlers for its puts. The next step (`initial_alloc`) blocks
        // in a PMI exchange without progressing, so first wait here, progressing, until every PE has finished its
        // warm-up (as the `ucx` backend does after its warm-up).
        Self::progress_through_barrier(&worker, &my_pmi);

        let barrier_buffer = Self::initial_alloc(
            false,
            &context,
            &endpoints,
            &worker,
            my_pmi.clone(),
            num_pes,
            my_pe,
            #[cfg(feature = "enable-on-node-shmem")]
            &same_node_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            disable_on_node_shmem,
            #[cfg(feature = "enable-on-node-shmem")]
            job_id,
            mem_handles.clone(),
            remote_keys.clone(),
        )
        .unwrap();

        // Self::warmup_peer_puts( &worker, &barrier_buffer, my_pe, num_pes);

        let mut world = UcxBasicWorld {
            pmi: my_pmi.clone(),
            my_pe,
            num_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            disable_on_node_shmem,
            #[cfg(feature = "enable-on-node-shmem")]
            job_id,
            context,
            worker,
            endpoints,
            mem_handles,
            remote_keys,
            ucc_context: None,
            ucc_world_team: None,
            ucc_sub_teams: Arc::new(Mutex::new(Vec::new())),
            exchange_buffer: Some(exchange_buffer),
            barrier: Some(Arc::new(Mutex::new(UcxBasicBarrier::new(
                num_pes,
                my_pe,
                barrier_buffer,
            )))),
            ucc_world_buffer: None,
            teardown_done: AtomicBool::new(false),
        };
        Self::progress_through_barrier(&world.worker, &my_pmi);

        let alloc = Arc::new(world.alloc(
            ucc::oob_buffer_bytes(config().ucc_oob_init_buffer_size, world.num_pes),
            8,
            AllocationType::Global,
        ));
        world.ucc_world_buffer = Some(alloc.clone());

        fill_oob_flags(&alloc);
        world.barrier();
        // my_pmi.barrier(false);
        let ucc_lib = Arc::new(UccLib::new());
        let ucc_context = Arc::new(UccContext::new(ucc_lib.clone(), alloc.clone()).unwrap());
        world.barrier();
        // my_pmi.barrier(false);
        fill_oob_flags(&alloc);
        world.barrier();
        // my_pmi.barrier(false);
        let ucc_world_team = UccTeam::new(
            my_pe,
            &(0..num_pes).collect::<Vec<_>>(),
            ucc_context.clone(),
            alloc.clone(),
        )
        .unwrap();

        ucc::log_oob_stats(my_pe);
        world.ucc_context = Some(ucc_context);
        world.ucc_world_team = Some(Arc::new(ucc_world_team));
        world
    }

    // Found this was necessary in the offchance that the first call to a intranode PE
    // happened simultaneously (in a MT environment) with other operations like progress or flush
    // if this becomes a bottleneck it may be sufficient to just do a put to each node instead of each PE, but for now we will do it to each PE to be safe
    fn warmup_peer_puts(
        worker: &Arc<Worker>,
        buffer: &UcxBasicAlloc,
        my_pe: usize,
        num_pes: usize,
    ) {
        for pe in 0..num_pes {
            if pe == my_pe {
                continue;
            }
            unsafe {
                buffer.put_inner(pe, 0, std::slice::from_ref(&my_pe), false, false);
            }
        }

        worker
            .wait_all()
            .expect("Failed final worker flush after UCX warm-up puts");
    }

    pub(crate) fn atomic_avail<T: 'static>(&self) -> bool {
        let id = std::any::TypeId::of::<T>();

        if id == std::any::TypeId::of::<u8>() {
            false
        } else if id == std::any::TypeId::of::<u16>() {
            false
        } else if id == std::any::TypeId::of::<u32>() {
            true
        } else if id == std::any::TypeId::of::<u64>() {
            true
        } else if id == std::any::TypeId::of::<i8>() {
            false
        } else if id == std::any::TypeId::of::<i16>() {
            false
        } else if id == std::any::TypeId::of::<i32>() {
            true
        } else if id == std::any::TypeId::of::<i64>() {
            true
        } else if id == std::any::TypeId::of::<usize>() {
            true
        } else if id == std::any::TypeId::of::<isize>() {
            true
        } else {
            false
        }
    }

    pub(crate) fn atomic_op_avail<T: 'static>(&self, op: AtomicOpType) -> bool {
        if !self.atomic_avail::<T>() {
            return false;
        }
        matches!(
            op,
            AtomicOpType::Read
                | AtomicOpType::Write
                | AtomicOpType::Cas
                | AtomicOpType::Sum
                | AtomicOpType::BitOr
                | AtomicOpType::BitXor
                | AtomicOpType::BitAnd
                | AtomicOpType::FetchSum
                | AtomicOpType::FetchBitOr
                | AtomicOpType::FetchBitXor
                | AtomicOpType::FetchBitAnd
        )
    }

    pub(crate) fn collective_avail<T: 'static>(&self, op: CollectiveOpKind) -> bool {
        if self.ucc_context.is_none() {
            print!("UCC context not initialized, collective operations are not available");
            return false;
        }
        if std::any::TypeId::of::<T>() == std::any::TypeId::of::<()>() {
            assert!(matches!(op, CollectiveOpKind::Barrier));
            return true;
        }
        let id = std::any::TypeId::of::<T>();

        let is_int = id == std::any::TypeId::of::<u8>()
            || id == std::any::TypeId::of::<u16>()
            || id == std::any::TypeId::of::<u32>()
            || id == std::any::TypeId::of::<u64>()
            || id == std::any::TypeId::of::<u128>()
            || id == std::any::TypeId::of::<i8>()
            || id == std::any::TypeId::of::<i16>()
            || id == std::any::TypeId::of::<i32>()
            || id == std::any::TypeId::of::<i64>()
            || id == std::any::TypeId::of::<i128>()
            || id == std::any::TypeId::of::<usize>()
            || id == std::any::TypeId::of::<isize>();
        // ucc.rs's rust_type_to_ucc_dtype maps f32/f64 to UCC_DT_FLOAT32/64, so the UCC binding
        // layer already supports them; only bitwise reduce ops are semantically invalid on floats.
        let is_float = id == std::any::TypeId::of::<f32>() || id == std::any::TypeId::of::<f64>();

        if !is_int && !is_float {
            return false;
        }

        let is_bitwise_reduce = matches!(
            op,
            CollectiveOpKind::AllReduce(AllReduceOp::BitOr)
                | CollectiveOpKind::AllReduce(AllReduceOp::BitXor)
                | CollectiveOpKind::AllReduce(AllReduceOp::BitAnd)
                | CollectiveOpKind::ReduceScatter(AllReduceOp::BitOr)
                | CollectiveOpKind::ReduceScatter(AllReduceOp::BitXor)
                | CollectiveOpKind::ReduceScatter(AllReduceOp::BitAnd)
                | CollectiveOpKind::Reduce(AllReduceOp::BitOr)
                | CollectiveOpKind::Reduce(AllReduceOp::BitXor)
                | CollectiveOpKind::Reduce(AllReduceOp::BitAnd)
        );

        // UCC's 128-bit reductions return wrong results (or/prod/and failed on every u128 case run), while
        // 128-bit data movement (gather, broadcast, alltoall) is correct. Reductions on 128-bit types
        // take the manual fallback instead.
        let is_128 = id == std::any::TypeId::of::<u128>() || id == std::any::TypeId::of::<i128>();
        let is_reduction = matches!(
            op,
            CollectiveOpKind::AllReduce(_)
                | CollectiveOpKind::Reduce(_)
                | CollectiveOpKind::ReduceScatter(_)
        );
        if is_128 && is_reduction {
            return false;
        }

        if is_bitwise_reduce { is_int } else { true }
    }
    fn initial_alloc(
        exchange_buffer: bool,
        context: &Arc<Context>,
        endpoints: &Vec<Arc<Endpoint>>,
        worker: &Arc<Worker>,
        pmi: Arc<dyn Pmi>,
        num_pes: usize,
        my_pe: usize,
        #[cfg(feature = "enable-on-node-shmem")] same_node_pes: &Vec<bool>,
        #[cfg(feature = "enable-on-node-shmem")] disable_on_node_shmem: bool,
        #[cfg(feature = "enable-on-node-shmem")] job_id: usize,
        mem_handles: Arc<Mutex<Vec<UcxBasicAlloc>>>,
        remote_keys: Arc<Mutex<Vec<(UcxBasicAlloc, HashMap<usize, RemoteAddressInfo>)>>>,
    ) -> AllocResult<UcxBasicAlloc> {
        let data_size = if exchange_buffer {
            let mem_handle = MemoryHandleInner::alloc(context, 1024); //dummy allocation to get the size of the exchange buffer
            let mut data_size = mem_handle.addr.to_ne_bytes().len();
            data_size += mem_handle.pack().as_ref().len();
            // every slot also carries the on-node token (0 bytes without enable-on-node-shmem)
            data_size += SLOT_TOKEN_BYTES;
            data_size * num_pes
        } else {
            //we are the barrier buffer
            let mut n = 2;
            let num_rounds = if n > 1 && num_pes > 2 {
                ((num_pes as f64).log2() / (2 as f64).log2()).ceil() as usize
            } else {
                n = 1;
                1
            };
            let full_barrier_size = std::mem::size_of::<usize>() * num_rounds * n;
            let sub_barrier_size = std::mem::size_of::<u32>() * num_pes * 2;
            trace!(target: "ucx", "PE {}: Calculated barrier buffer size: full_barrier_size: {} sub_barrier_size: {} num_rounds: {} n: {}", my_pe, full_barrier_size, sub_barrier_size, num_rounds, n);
            full_barrier_size + sub_barrier_size
        };
        let (padding, size, _align) = calc_alloc_padding_size_align(data_size, 8);
        // debug!("Initial alloc size: {}", size);
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let mem_handle = MemoryHandleInner::alloc(context, size);
        #[cfg(feature = "enable-on-node-shmem")]
        let (mem_handle, mut same_node_bases, mut same_node_segments, token) =
            if disable_on_node_shmem {
                (
                    MemoryHandleInner::alloc(context, size * num_pes),
                    vec![None; num_pes],
                    vec![None; num_pes],
                    0u64,
                )
            } else if use_xpmem() {
                // owner: ordinary anonymous memory, exported with xpmem_make; the segid travels in the key exchange
                let (local_segment, token) = create_xpmem_segment(size * num_pes);
                let mem_handle = MemoryHandleInner::map_existing(
                    context,
                    local_segment.base_ptr().cast::<c_void>(),
                    size * num_pes,
                );
                let mut same_node_bases = vec![None; num_pes];
                let mut same_node_segments = vec![None; num_pes];
                same_node_bases[my_pe] = Some(local_segment.base_ptr() as usize);
                same_node_segments[my_pe] = Some(Arc::new(local_segment));
                (mem_handle, same_node_bases, same_node_segments, token)
            } else {
                let alloc_id = UCX_SHMEM_ALLOC_ID.fetch_add(1, Ordering::SeqCst);
                let shmem_id = format!("ucx_alloc_{}_pe_{}", alloc_id, my_pe);
                let local_segment =
                    attach_shmem_segment(job_id, size * num_pes, 8, &shmem_id, alloc_id, true);
                let mem_handle = MemoryHandleInner::map_existing(
                    context,
                    local_segment.base_ptr().cast::<c_void>(),
                    size * num_pes,
                );
                let (mut same_node_bases, same_node_segments) = build_same_node_segments(
                    same_node_pes,
                    job_id,
                    size * num_pes,
                    8,
                    alloc_id,
                    my_pe,
                );
                let mut same_node_segments = same_node_segments;
                same_node_bases[my_pe] = Some(local_segment.base_ptr() as usize);
                same_node_segments[my_pe] = Some(Arc::new(local_segment));
                (mem_handle, same_node_bases, same_node_segments, 0u64)
            };
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let token = 0u64;
        let (buffer_keys, tokens) = mem_handle.exchange_key_pmi(endpoints, &pmi, token).unwrap();
        #[cfg(feature = "enable-on-node-shmem")]
        if !disable_on_node_shmem && use_xpmem() {
            attach_xpmem_peers(
                &mut same_node_bases,
                &mut same_node_segments,
                same_node_pes,
                &tokens,
                size * num_pes,
                my_pe,
            );
        }
        // every same-node PE attached this PE's segment before it entered the exchange: drop the name now, so a job that
        // is killed later leaves nothing in /dev/shm (a no-op for xpmem, which has no name)
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(segment) = same_node_segments[my_pe].as_ref() {
            segment.unlink_name();
        }
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let _ = tokens;

        let mem = MemoryHandle {
            addr: mem_handle.addr,
            size: size,
            inner: mem_handle.clone(),
        };
        // SAFETY: `mem.addr..mem.addr + mem.size` is the segment registered just above and is live; byte writes need
        // no alignment, and no Rust reference into it exists yet. Zeroed through the pointer rather than a `&mut`
        // slice because peers already hold this segment's key.
        unsafe { std::ptr::write_bytes(mem.addr as *mut u8, 0, mem.size) };

        let alloc = UcxBasicAlloc::new(
            mem,
            data_size,
            padding,
            my_pe,
            num_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_pes.clone()),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_bases),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_segments),
            context.clone(),
            worker.clone(),
            endpoints.clone(),
            buffer_keys.clone(),
            mem_handles.clone(),
            remote_keys.clone(),
            None,
            None,
        )?;
        mem_handles.lock().unwrap().push(alloc.clone());
        remote_keys
            .lock()
            .unwrap()
            .push((alloc.clone(), buffer_keys));
        Ok(alloc)
    }

    pub(crate) fn alloc(
        &self,
        data_size: usize,
        align: usize,
        alloc_type: AllocationType,
    ) -> UcxBasicAlloc {
        match alloc_type {
            AllocationType::Sub(pes) => self.sub_alloc(&pes, data_size, align),
            AllocationType::Global => self.full_alloc(data_size, align),
            _ => panic!("Unexpected allocation type: {:?}", alloc_type),
        }
    }

    pub(crate) fn full_alloc(&self, data_size: usize, align: usize) -> UcxBasicAlloc {
        //add space for ref count and padding to align it
        let (padding, size, _align) = calc_alloc_padding_size_align(data_size, align);
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let mem_handle = MemoryHandleInner::alloc(&self.context, size);

        #[cfg(feature = "enable-on-node-shmem")]
        let (mem_handle, mut same_node_bases, mut same_node_segments, token) =
            if self.disable_on_node_shmem {
                (
                    MemoryHandleInner::alloc(&self.context, size),
                    vec![None; self.num_pes],
                    vec![None; self.num_pes],
                    0u64,
                )
            } else if use_xpmem() {
                // owner: anonymous memory exported with xpmem_make BEFORE the exchange; peers attach after it
                let (local_segment, token) = create_xpmem_segment(size);
                let mem_handle = MemoryHandleInner::map_existing(
                    &self.context,
                    local_segment.base_ptr().cast::<c_void>(),
                    size,
                );
                let mut same_node_bases = vec![None; self.num_pes];
                let mut same_node_segments = vec![None; self.num_pes];
                same_node_bases[self.my_pe] = Some(local_segment.base_ptr() as usize);
                same_node_segments[self.my_pe] = Some(Arc::new(local_segment));
                (mem_handle, same_node_bases, same_node_segments, token)
            } else {
                let alloc_id = UCX_SHMEM_ALLOC_ID.fetch_add(1, Ordering::SeqCst);
                let shmem_id = format!("ucx_alloc_{}_pe_{}", alloc_id, self.my_pe);
                let local_segment =
                    attach_shmem_segment(self.job_id, size, align, &shmem_id, alloc_id, true);
                let mem_handle = MemoryHandleInner::map_existing(
                    &self.context,
                    local_segment.base_ptr().cast::<c_void>(),
                    size,
                );
                let (mut same_node_bases, same_node_segments) = build_same_node_segments(
                    &self.same_node_pes,
                    self.job_id,
                    size,
                    align,
                    alloc_id,
                    self.my_pe,
                );
                let mut same_node_segments = same_node_segments;
                same_node_bases[self.my_pe] = Some(local_segment.base_ptr() as usize);
                same_node_segments[self.my_pe] = Some(Arc::new(local_segment));
                (mem_handle, same_node_bases, same_node_segments, 0u64)
            };
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let token = 0u64;
        let (buffer_keys, tokens) = mem_handle
            .exchange_key_alloc(
                &self.endpoints,
                // &self.pmi,
                &self.barrier.as_ref().unwrap().lock().unwrap(),
                &self.exchange_buffer.as_ref().unwrap(),
                token,
            )
            .unwrap();
        #[cfg(feature = "enable-on-node-shmem")]
        if !self.disable_on_node_shmem && use_xpmem() {
            attach_xpmem_peers(
                &mut same_node_bases,
                &mut same_node_segments,
                &self.same_node_pes,
                &tokens,
                size,
                self.my_pe,
            );
        }
        // every same-node PE attached this PE's segment before it entered the exchange: drop the name now, so a job that
        // is killed later leaves nothing in /dev/shm (a no-op for xpmem, which has no name)
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(segment) = same_node_segments[self.my_pe].as_ref() {
            segment.unlink_name();
        }
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let _ = tokens;

        let mem = MemoryHandle {
            addr: mem_handle.addr,
            size: size,
            inner: mem_handle.clone(),
        };

        let alloc = UcxBasicAlloc::new(
            mem,
            data_size,
            padding,
            self.my_pe,
            self.num_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(self.same_node_pes.clone()),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_bases),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_segments),
            self.context.clone(),
            self.worker.clone(),
            self.endpoints.clone(),
            buffer_keys.clone(),
            self.mem_handles.clone(),
            self.remote_keys.clone(),
            self.ucc_world_team.as_ref().map(Arc::downgrade),
            None,
        )
        .expect("UcxBasicAlloc::new failed");
        self.mem_handles.lock().unwrap().push(alloc.clone());
        self.remote_keys
            .lock()
            .unwrap()
            .push((alloc.clone(), buffer_keys));
        alloc
    }

    /// Collectively register `len` bytes at `ptr` (owned by the caller, never freed here) and
    /// exchange the per-PE base addresses and rkeys. Every PE must call this in the same order;
    /// `ptr` may differ between PEs. Offsets into the returned allocation are relative to each PE's
    /// own `ptr`.
    ///
    /// The packed rkey of an external range must fit the slot size of the key-exchange buffer, which
    /// was sized at startup from the key of a `ucp_mem_map`-allocated region. Every PE computes the
    /// same key size for the same kind of memory, so all PEs take the error path together.
    pub(crate) fn register_external(&self, ptr: *mut u8, len: usize) -> AllocResult<UcxBasicAlloc> {
        let mem_handle = MemoryHandleInner::register_external(
            &self.context,
            ptr.cast::<std::ffi::c_void>(),
            len,
        );
        let exchange_buffer = self.exchange_buffer.as_ref().unwrap();
        let needed =
            (std::mem::size_of::<usize>() + mem_handle.pack().as_ref().len() + SLOT_TOKEN_BYTES)
                * self.num_pes;
        if needed > exchange_buffer.num_bytes() {
            return Err(AllocError::Unsupported(
                "packed rkey of external memory is larger than the key-exchange buffer",
            ));
        }
        let buffer_keys = mem_handle
            .exchange_key_alloc(
                &self.endpoints,
                &self.barrier.as_ref().unwrap().lock().unwrap(),
                exchange_buffer,
                0, // external memory is not exported to same-node peers
            )
            .map_err(|_| AllocError::Unsupported("rkey exchange for external memory failed"))?
            .0;

        let mem = MemoryHandle {
            addr: ptr as usize,
            size: len,
            inner: mem_handle.clone(),
        };
        let alloc = UcxBasicAlloc::new(
            mem,
            len,
            0, // no padding: the ref count is not stored in this memory
            self.my_pe,
            self.num_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(self.same_node_pes.clone()),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(vec![None; self.num_pes]),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(vec![None; self.num_pes]),
            self.context.clone(),
            self.worker.clone(),
            self.endpoints.clone(),
            buffer_keys.clone(),
            self.mem_handles.clone(),
            self.remote_keys.clone(),
            self.ucc_world_team.as_ref().map(Arc::downgrade),
            None, // registration is collective over every PE, so the world team serves its collectives too
        )?;
        self.mem_handles.lock().unwrap().push(alloc.clone());
        self.remote_keys
            .lock()
            .unwrap()
            .push((alloc.clone(), buffer_keys));
        Ok(alloc)
    }

    pub(crate) fn sub_alloc(&self, pes: &[usize], data_size: usize, align: usize) -> UcxBasicAlloc {
        //add space for ref count and padding to align it
        let (padding, size, _align) = calc_alloc_padding_size_align(data_size, align);
        let mem_handle = MemoryHandleInner::alloc(&self.context, size);
        let buffer_keys_map = mem_handle
            .exchange_key_sub_alloc(
                &self.endpoints,
                pes,
                &self.barrier.as_ref().unwrap().lock().unwrap(),
                &self.exchange_buffer.as_ref().unwrap(),
            )
            .unwrap();

        let mem = MemoryHandle {
            addr: mem_handle.addr,
            size: size,
            inner: mem_handle.clone(),
        };

        #[cfg(feature = "enable-on-node-shmem")]
        let (same_node_bases, same_node_segments) = if self.disable_on_node_shmem {
            (vec![None; pes.len()], vec![None; pes.len()])
        } else {
            // For sub_alloc we don't create new shared segments here; use placeholders sized to `pes`.
            (vec![None; pes.len()], vec![None; pes.len()])
        };
        let ucc_team = self.ucc_context.as_ref().and_then(|ctx| {
            UccTeam::new_sub_team(self.my_pe, pes, ctx.clone())
                .map_err(|e| {
                    eprintln!(
                        "Failed to create UCC sub-team, falling back to manual collectives: {:?}",
                        e
                    )
                })
                .ok()
        });
        let alloc = UcxBasicAlloc::new(
            mem,
            data_size,
            padding,
            self.my_pe,
            pes.len(),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(self.same_node_pes.clone()),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_bases),
            #[cfg(feature = "enable-on-node-shmem")]
            Arc::new(same_node_segments),
            self.context.clone(),
            self.worker.clone(),
            self.endpoints.clone(),
            buffer_keys_map.clone(),
            self.mem_handles.clone(),
            self.remote_keys.clone(),
            ucc_team.map(|team| {
                let team = Arc::new(team);
                let weak = Arc::downgrade(&team);
                self.ucc_sub_teams
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(team);
                weak
            }),
            Some(self.ucc_sub_teams.clone()),
        )
        .expect("UcxBasicAlloc::new failed");
        self.mem_handles.lock().unwrap().push(alloc.clone());
        self.remote_keys
            .lock()
            .unwrap()
            .push((alloc.clone(), buffer_keys_map));
        alloc
    }

    pub(crate) fn wait_all(&self) {
        self.worker
            .wait_all()
            .expect("UcxBasicWorld::wait_all failed waiting on UCX requests");
    }

    pub(crate) fn progress(&self) {
        self.worker.progress();

        if let Some(ucc_team) = &self.ucc_world_team {
            ucc_team
                .context
                .progress()
                .expect("Failed to progress UCC context");
        }
    }

    /// A PMI barrier that keeps this PE's worker progressing until it completes (UCX-BASIC-PROG1, the `ucx_basic` twin of
    /// UCX-TEARDOWN2). The barrier blocks, so it runs on a helper thread while this one progresses the worker: with
    /// AM-emulated RMA a peer's put or flush aimed at this PE completes only when this PE runs the AM handler, so a bare
    /// PMI fence here can leave a peer flushing forever while this PE waits for it in the fence. The helper thread makes
    /// no UCX call; this thread's `progress()` may run alongside the runtime's threads, which the worker's
    /// UCS_THREAD_MODE_MULTI makes safe (`Worker::progress`).
    fn progress_through_barrier(worker: &Arc<Worker>, pmi: &Arc<dyn Pmi>) {
        std::thread::scope(|scope| {
            let barrier = scope.spawn(|| pmi.barrier(false));
            while !barrier.is_finished() {
                worker.progress();
                std::thread::yield_now();
            }
            barrier
                .join()
                .expect("PMI barrier thread panicked")
                .expect("PMI barrier failed");
        });
    }

    /// The world barrier (UcxBasicComm::new/barrier/drop, team destroy, world drop). Every PMI barrier that can follow
    /// one-sided traffic progresses the worker while it waits; see `progress_through_barrier`.
    pub(crate) fn barrier(&self) {
        Self::progress_through_barrier(&self.worker, &self.pmi);
    }

    /// Same as `barrier` (kept as a separate name for the teardown call sites).
    pub(crate) fn pmi_barrier(&self) {
        Self::progress_through_barrier(&self.worker, &self.pmi);
    }

    pub(crate) fn local_addr(&self, remote_pe: usize, remote_addr: usize) -> Option<usize> {
        let allocs = self.remote_keys.lock().unwrap();
        for (alloc, remote_addrs) in allocs.iter() {
            if let Some(remote_info) = remote_addrs.get(&remote_pe) {
                let remote_pe_addr = remote_info.addr;
                if remote_pe_addr <= remote_addr
                    && remote_addr < remote_pe_addr + alloc.data_num_bytes
                {
                    let offset = remote_addr - remote_pe_addr;
                    return Some(alloc.mem.inner.addr + offset);
                }
            }
        }
        None
    }

    pub(crate) fn one_sided_alloc_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
        num_bytes: usize,
    ) -> CommAlloc {
        let allocs = self.remote_keys.lock().unwrap();
        for (alloc, remote_addrs) in allocs.iter() {
            if let Some(remote_info) = remote_addrs.get(&remote_pe) {
                let remote_pe_addr = remote_info.addr;
                if remote_pe_addr <= remote_addr
                    && remote_addr + num_bytes <= remote_pe_addr + alloc.data_num_bytes
                {
                    let offset = remote_addr - remote_pe_addr;
                    return OneSidedUcxBasicAlloc {
                        alloc: alloc
                            .sub_alloc(offset, num_bytes)
                            .expect("one_sided_alloc_from_remote_pe_and_addr failed"),
                        remote_pe,
                    }
                    .into();
                }
            }
        }
        panic!(
            "unable to find allocation for remote pe: {} addr: {:x} num_bytes: {}",
            remote_pe, remote_addr, num_bytes
        );
    }

    pub(crate) fn local_alloc_and_offset_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
    ) -> Option<(CommAlloc, usize)> {
        let allocs = self.remote_keys.lock().unwrap();
        for (alloc, remote_addrs) in allocs.iter() {
            if let Some(remote_info) = remote_addrs.get(&remote_pe) {
                let remote_pe_addr = remote_info.addr;
                if remote_pe_addr <= remote_addr
                    && remote_addr < remote_pe_addr + alloc.data_num_bytes
                {
                    let offset = remote_addr - remote_pe_addr;
                    return Some((alloc.clone().into(), offset));
                }
            }
        }
        None
    }

    pub(crate) fn remote_addr(&self, pe: usize, local_addr: usize) -> Option<usize> {
        let allocs = self.remote_keys.lock().unwrap();
        for (alloc, remote_addrs) in allocs.iter() {
            if alloc.mem.inner.addr <= local_addr
                && local_addr < alloc.mem.inner.addr + alloc.data_num_bytes
            {
                let offset = local_addr - alloc.mem.inner.addr;
                if let Some(remote_info) = remote_addrs.get(&pe) {
                    let remote_pe_addr = remote_info.addr;
                    return Some(remote_pe_addr + offset);
                }
            }
        }
        None
    }

    pub(crate) fn get_alloc_from_start_addr(
        &self,
        addr: CommAllocAddr,
    ) -> Result<UcxBasicAlloc, String> {
        let allocs = self.mem_handles.lock().unwrap();
        for alloc in allocs.iter() {
            if alloc.mem.inner.addr == *addr {
                return Ok(alloc.clone());
            }
        }
        Err(format!("No allocation found for address {:x}", addr))
    }

    pub(crate) fn clear_allocs(&self) {
        let mut mem_handles = self.mem_handles.lock().unwrap();
        let temp_handles = mem_handles.drain(..).collect::<Vec<_>>();
        drop(mem_handles);
        let mut remote_keys = self.remote_keys.lock().unwrap();
        let temp_keys = remote_keys.drain(..).collect::<Vec<_>>();
        drop(remote_keys);
        for (_alloc, rkeys) in temp_keys.into_iter() {
            for remote_info in rkeys.values() {
                let ref_cnt = Arc::strong_count(&remote_info.rkey);
                debug!(
                    "Clearing rkey for addr {:x}, ref count: {}",
                    remote_info.addr, ref_cnt
                );
            }
        }
        debug!("Cleared {} allocations", temp_handles.len());
    }
}

#[cfg(feature = "enable-on-node-shmem")]
fn build_same_node_segments(
    same_node_pes: &Vec<bool>,
    job_id: usize,
    size: usize,
    align: usize,
    alloc_id: usize,
    my_pe: usize,
) -> (Vec<Option<usize>>, Vec<Option<Arc<ShmemSegment>>>) {
    let mut bases = vec![None; same_node_pes.len()];
    let mut segments = vec![None; same_node_pes.len()];
    if same_node_pes.is_empty() {
        return (bases, segments);
    }

    for (pe, is_same_node) in same_node_pes.iter().enumerate() {
        trace!("PE {} same node with PE {}: {}", my_pe, pe, is_same_node);
        if !*is_same_node {
            continue;
        }
        if pe == my_pe {
            continue;
        }
        let shmem_id = format!("ucx_alloc_{}_pe_{}", alloc_id, pe);
        let segment = attach_shmem_segment(job_id, size, align, &shmem_id, alloc_id, false);
        bases[pe] = Some(segment.base_ptr() as usize);
        segments[pe] = Some(Arc::new(segment));
    }

    (bases, segments)
}

impl UcxBasicWorld {
    /// Explicit, idempotent teardown -- called directly from UcxBasicComm::drop
    /// on its own (known-good) thread rather than left to fire implicitly
    /// whenever the last Arc<UcxBasicWorld> clone happens to drop. PMI barrier
    /// calls are not safe from an arbitrary OS thread; see
    /// libfabric_lamellae for the confirmed hang this caused there.
    /// Drop::drop below calls this too as a fallback.
    ///
    /// Takes `&mut self`: the `ucc_*`/`exchange_buffer`/`barrier` fields are
    /// plain `Option<T>` (no interior mutability), so the caller must obtain
    /// exclusive access via `Arc::get_mut` (comm.rs spin-waits for
    /// `strong_count == 1` before calling this, same as `Drop::drop` itself
    /// naturally gets once the last `Arc<UcxBasicWorld>` clone is gone).
    pub(crate) fn final_teardown(&mut self) {
        if self.teardown_done.swap(true, Ordering::SeqCst) {
            return;
        }
        trace!(target: "drop", "begin drop UcxBasicWorld");
        debug!("dropping ucx world");
        self.pmi_barrier();

        // Tear down UCC objects first so they release any UCX-side resources
        // before we clear allocations and drop UCX context state.
        self.ucc_world_team.take();
        self.ucc_sub_teams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.ucc_context.take();
        self.ucc_world_buffer.take();

        self.exchange_buffer.take();
        self.barrier.take();
        self.clear_allocs();
        let mem_handles_cnt = Arc::strong_count(&self.mem_handles);
        let remote_keys_cnt = Arc::strong_count(&self.remote_keys);
        debug!(
            "mem handle count: {} remote keys cnt: {}",
            mem_handles_cnt, remote_keys_cnt
        );
        // Every allocation handle holds a clone of the handle table, so a count above one is a handle still alive at the
        // teardown (UCX-LFBW-TD1).
        if mem_handles_cnt > 1 {
            crate::warnings::RuntimeWarning::LiveAllocsAtUcxTeardown(
                self.my_pe,
                mem_handles_cnt - 1,
            )
            .print();
        }
        // self.remote_keys.lock().unwrap().clear();
        // self.mem_handles.lock().unwrap().clear();
        self.pmi_barrier();
        debug!("dropped ucx world");
        trace!(target: "drop", "end drop UcxBasicWorld");
    }
}

impl Drop for UcxBasicWorld {
    fn drop(&mut self) {
        self.final_teardown();
    }
}

#[derive(Clone)]
enum AllocTable {
    Fabric(
        Arc<Mutex<Vec<UcxBasicAlloc>>>,
        Arc<Mutex<Vec<(UcxBasicAlloc, HashMap<usize, RemoteAddressInfo>)>>>,
    ),
    Runtime(
        BTreeAlloc,
        usize,
        Arc<Mutex<Vec<UcxBasicAlloc>>>,
        Arc<Mutex<Vec<(UcxBasicAlloc, HashMap<usize, RemoteAddressInfo>)>>>,
    ), //the usize is the offset of the rt_alloc so that we can free it properly if a sub_alloc is the last reference
}

/// The flush a one-sided future waits on (`UcxBasicAlloc::poll_wait_rma`). Not `Clone`/`Copy`: it may own a pending UCX
/// flush request, which its drop releases.
#[derive(Debug, Default)]
pub(crate) struct AllocFlushState {
    worker: FlushState,
}

impl Drop for AllocFlushState {
    fn drop(&mut self) {
        // UCX-HARD2 (the `ucx` backend's F9): `Worker::poll_wait_all` frees a request when it sees it complete and moves
        // the state on to `Done`, so only a flush still pending here (the waiting future was dropped) is left to release.
        // `ucp_request_free` on a request that is still in progress is allowed: the flush keeps running inside UCX and its
        // request goes back to the worker's pool when it completes; no callback was set for it.
        if let FlushState::Pending(request) = std::mem::take(&mut self.worker) {
            // SAFETY: `request` is a live UCX flush request (a real pointer, `UCS_PTR_IS_PTR`) that nothing else frees:
            // `poll_wait_all` replaces `Pending` once it has freed it, and `take` above leaves `NotIssued`.
            unsafe { lamellar_ucx_sys::ucp_request_free(request.cast()) };
        }
    }
}

pub(crate) struct UcxBasicAlloc {
    mem: MemoryHandle,
    data_num_bytes: usize,
    pub(crate) my_pe: usize,
    pub(crate) num_pes: usize,
    #[cfg(feature = "enable-on-node-shmem")]
    same_node_pes: Arc<Vec<bool>>,
    #[cfg(feature = "enable-on-node-shmem")]
    same_node_bases: Arc<Vec<Option<usize>>>,
    #[cfg(feature = "enable-on-node-shmem")]
    same_node_segments: Arc<Vec<Option<Arc<ShmemSegment>>>>,
    fabric_ref_cnt_offset: usize,
    rt_ref_cnt_offset: usize,
    // Declared, and so dropped, before `context`, `worker` and `endpoints`: `ucp_rkey_destroy` returns each rkey to the
    // memory pool of the worker it was unpacked on, so when a handle is the last owner of both, its rkeys must be
    // released first (UCX-LFBW-TD1).
    remote_keys: Arc<HashMap<usize, RemoteAddressInfo>>,
    context: Arc<Context>,
    worker: Arc<Worker>,
    endpoints: Arc<Vec<Arc<Endpoint>>>,
    alloc_table: AllocTable,
    /// Weak: the world owns the team (`ucc_world_team`, `ucc_sub_teams`), so a handle that outlives the world cannot keep
    /// the UCC team and context alive past the UCX teardown (UCX-LFBW-TD1). See [`Self::ucc`].
    ucc_team: Option<Weak<UccTeam>>,
    /// The world's registry, for a sub-allocation's own team (`None` for the world team): the last handle removes the team
    /// from it, so the team is destroyed when the allocation is freed, as before the registry existed.
    ucc_sub_teams: Option<UccSubTeams>,
}

#[lamellar_prof::prof]
impl Clone for UcxBasicAlloc {
    fn clone(&self) -> Self {
        self.increment_fabric_ref_count();
        if let AllocTable::Runtime(_, _, _, _) = &self.alloc_table {
            self.increment_rt_ref_count();
        }
        Self {
            mem: self.mem.clone(),
            data_num_bytes: self.data_num_bytes,
            my_pe: self.my_pe,
            num_pes: self.num_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_pes: self.same_node_pes.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.same_node_bases.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: self.rt_ref_cnt_offset,
            context: self.context.clone(),
            worker: self.worker.clone(),
            endpoints: self.endpoints.clone(),
            remote_keys: self.remote_keys.clone(),
            alloc_table: self.alloc_table.clone(),
            ucc_team: self.ucc_team.clone(),
            ucc_sub_teams: self.ucc_sub_teams.clone(),
        }
    }
}

impl From<UcxBasicAlloc> for CommAlloc {
    fn from(alloc: UcxBasicAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::UcxBasicAlloc(alloc)),
            // alloc_type: CommAllocType::Fabric,
        }
    }
}

impl std::fmt::Debug for UcxBasicAlloc {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let fabric_ref_count = unsafe {
            AtomicUsize::from_ptr(
                self.mem
                    .inner
                    .ref_cnt_ptr(self.fabric_ref_cnt_offset, 0)
                    .cast_mut()
                    .cast::<usize>(),
            )
            .load(Ordering::SeqCst)
        };

        let mut temp = f.debug_struct("UcxBasicAlloc");
        temp.field(
            "addr",
            &format_args!(
                "{:x} - ({:x}) {:x}",
                self.mem.addr,
                self.mem.addr + self.data_num_bytes,
                self.mem.addr + self.mem.size
            ),
        )
        .field("data_num_bytes", &self.data_num_bytes)
        .field("my_pe", &self.my_pe)
        .field("num_pes", &self.num_pes)
        .field(
            "fabric_ref_cnt_offset",
            &format_args!(
                "{} ({:?}) cnt: {}",
                self.fabric_ref_cnt_offset,
                {
                    self.mem
                        .inner
                        .ref_cnt_ptr(self.fabric_ref_cnt_offset, 0)
                        .cast::<AtomicUsize>()
                },
                fabric_ref_count
            ),
        );
        if let AllocTable::Runtime(_, _, _, _) = &self.alloc_table {
            let rt_ref_count = unsafe {
                AtomicUsize::from_ptr(
                    self.mem
                        .inner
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
                    "{} ({:?}) cnt: {}, padding: {}",
                    self.rt_ref_cnt_offset,
                    {
                        self.mem
                            .inner
                            .ref_cnt_ptr(self.rt_ref_cnt_offset, 1)
                            .cast::<AtomicUsize>()
                    },
                    rt_ref_count,
                    padding,
                ),
            );
        }
        temp.finish()
    }
}

#[lamellar_prof::prof]
impl UcxBasicAlloc {
    /// AUDIT-ATOMSUB1: only reads `op`. It used to negate a `Sub`/`FetchSub` operand in place on every call, so an op
    /// issued to several PEs (`atomic_op_all`) alternated between subtracting and adding; the memory region now
    /// rewrites those ops as sums of the negated operand before they get here (`AtomicOp::sub_as_sum`).
    fn ucx_atomic_update<T: Copy>(op: &AtomicOp<T>) -> (ucp_atomic_op_t, *const T) {
        match op {
            AtomicOp::Write(val) => (ucp_atomic_op_t::UCP_ATOMIC_OP_SWAP, val.as_ref().get_ref()),
            AtomicOp::Sum(val) | AtomicOp::FetchSum(val) => {
                (ucp_atomic_op_t::UCP_ATOMIC_OP_ADD, val.as_ref().get_ref())
            }
            AtomicOp::Sub(_) | AtomicOp::FetchSub(_) => unreachable!(
                "AUDIT-ATOMSUB1: Sub/FetchSub reach the backend as Sum/FetchSum (AtomicOp::sub_as_sum)"
            ),
            AtomicOp::BitAnd(val) | AtomicOp::FetchBitAnd(val) => {
                (ucp_atomic_op_t::UCP_ATOMIC_OP_AND, val.as_ref().get_ref())
            }
            AtomicOp::BitOr(val) | AtomicOp::FetchBitOr(val) => {
                (ucp_atomic_op_t::UCP_ATOMIC_OP_OR, val.as_ref().get_ref())
            }
            AtomicOp::BitXor(val) | AtomicOp::FetchBitXor(val) => {
                (ucp_atomic_op_t::UCP_ATOMIC_OP_XOR, val.as_ref().get_ref())
            }
            _ => panic!("Unsupported atomic operation"),
        }
    }

    pub(crate) fn new(
        mem: MemoryHandle,
        data_num_bytes: usize,
        padding: usize,
        my_pe: usize,
        num_pes: usize,
        #[cfg(feature = "enable-on-node-shmem")] same_node_pes: Arc<Vec<bool>>,
        #[cfg(feature = "enable-on-node-shmem")] same_node_bases: Arc<Vec<Option<usize>>>,
        #[cfg(feature = "enable-on-node-shmem")] same_node_segments: Arc<
            Vec<Option<Arc<ShmemSegment>>>,
        >,
        context: Arc<Context>,
        worker: Arc<Worker>,
        endpoints: Vec<Arc<Endpoint>>,
        my_remote_keys: HashMap<usize, RemoteAddressInfo>,
        mem_handles: Arc<Mutex<Vec<UcxBasicAlloc>>>,
        remote_keys: Arc<Mutex<Vec<(UcxBasicAlloc, HashMap<usize, RemoteAddressInfo>)>>>,
        ucc_team: Option<Weak<UccTeam>>,
        ucc_sub_teams: Option<UccSubTeams>,
    ) -> AllocResult<Self> {
        let ref_cnt_offset = data_num_bytes + padding;
        let fabric_ref_cnt_offset = data_num_bytes + padding;
        let encoded = encode_ref_count_and_padding(1, padding);
        let alloc = Self {
            mem,
            data_num_bytes,
            my_pe,
            num_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments,
            fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset,
            context,
            worker,
            endpoints: Arc::new(endpoints),
            remote_keys: Arc::new(my_remote_keys),
            alloc_table: AllocTable::Fabric(mem_handles.clone(), remote_keys.clone()),
            ucc_team,
            ucc_sub_teams,
        };

        unsafe {
            AtomicUsize::from_ptr(
                alloc
                    .mem
                    .inner
                    .ref_cnt_ptr(alloc.fabric_ref_cnt_offset, 0)
                    .cast_mut()
                    .cast::<usize>(),
            )
            .store(encoded, Ordering::SeqCst);
        }
        debug!(target: "ucx", "Created UCX allocation: {:?}", alloc);
        Ok(alloc)
    }
    pub(crate) fn start(&self) -> usize {
        self.mem.addr.into()
    }
    /// This PE's whole local registered range (what `as_mut_slice` covers, including the ref-count trailer) as a raw
    /// pointer and byte length, for code that must not hold a reference over memory that peers write by RDMA.
    pub(crate) fn local_range_ptr(&self) -> (*mut u8, usize) {
        (self.mem.addr as *mut u8, self.mem.size)
    }
    /// This PE's team PE among the allocation's PEs (its UCC team PE), which is what the collectives' roots are in terms of.
    /// Equal to the world PE for a world allocation.
    pub(crate) fn team_pe(&self) -> usize {
        self.ucc().map_or(self.my_pe, |team| team.team_pe())
    }
    /// The allocation's UCC team, if it has one and the world teardown has not destroyed it yet. A collective on a handle
    /// that outlived the world finds none and fails as it does for an allocation without a team.
    fn ucc(&self) -> Option<Arc<UccTeam>> {
        self.ucc_team.as_ref().and_then(Weak::upgrade)
    }
    /// Called by the last handle of an allocation: a sub-allocation's team leaves the world's registry and is destroyed
    /// (outside the registry's lock). After the world teardown the registry is empty and there is nothing to remove.
    fn release_ucc_sub_team(&self) {
        if let (Some(registry), Some(team)) = (&self.ucc_sub_teams, &self.ucc_team) {
            let removed = {
                let mut teams = registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let i = teams
                    .iter()
                    .position(|t| std::ptr::eq(Arc::as_ptr(t), team.as_ptr()));
                i.map(|i| teams.swap_remove(i))
            };
            drop(removed);
        }
    }
    /// The world PEs the allocation spans, in order: the remote keys cover the other members (a sub-team's allocation only has
    /// its own members' keys) and the local PE is handled without one.
    pub(crate) fn all_pes(&self) -> Vec<usize> {
        let mut pes: Vec<usize> = self.remote_keys.keys().copied().collect();
        pes.push(self.my_pe);
        pes.sort_unstable();
        pes.dedup();
        pes
    }
    pub(crate) fn num_bytes(&self) -> usize {
        self.data_num_bytes
    }
    #[cfg(feature = "enable-on-node-shmem")]
    pub(crate) fn same_node_addr(&self, pe: usize, offset_bytes: usize) -> Option<CommAllocAddr> {
        self.same_node_bases
            .get(pe)
            .and_then(|base| base.map(|addr| CommAllocAddr(addr + offset_bytes)))
    }
    /// `same_node_addr` for atomics: a same-node peer's word is updated directly with CPU atomics, which is only coherent with UCX's
    /// remote atomics when UCX applies them on the target CPU (`UCX_ATOMIC_MODE=cpu`, or devices whose atomics are coherent with the
    /// CPU). With device-only atomics the operation goes through UCX like every remote one.
    #[cfg(feature = "enable-on-node-shmem")]
    fn same_node_atomic_addr(&self, pe: usize, offset_bytes: usize) -> Option<CommAllocAddr> {
        if crate::lamellae::ucx_atomic_domain().is_cpu_coherent() {
            self.same_node_addr(pe, offset_bytes)
        } else {
            None
        }
    }
    /// True when an atomic on every PE of `pes` is applied directly with CPU atomics (see `same_node_atomic_addr`) and so
    /// produces no UCX request: the futures for such operations must not wait with a worker flush.
    #[inline]
    pub(crate) fn direct_atomic_ops(&self, pes: &[usize]) -> bool {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            !pes.is_empty()
                && crate::lamellae::ucx_atomic_domain().is_cpu_coherent()
                && pes
                    .iter()
                    .all(|pe| self.same_node_bases.get(*pe).is_some_and(|b| b.is_some()))
        }
        #[cfg(not(feature = "enable-on-node-shmem"))]
        {
            let _ = pes;
            false
        }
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
    pub(crate) fn sub_alloc(&self, offset: usize, size: usize) -> AllocResult<Self> {
        if offset + size > self.num_bytes() {
            return Err(AllocError::InvalidSubAlloc(offset, size));
        }
        let remote_keys = self
            .remote_keys
            .iter()
            .map(|(pe, remote)| {
                (
                    *pe,
                    RemoteAddressInfo {
                        addr: remote.addr + offset,
                        rkey: remote.rkey.clone(),
                    },
                )
            })
            .collect::<HashMap<usize, RemoteAddressInfo>>();
        self.increment_fabric_ref_count();
        if let AllocTable::Runtime(_, _, _, _) = &self.alloc_table {
            self.increment_rt_ref_count();
        }
        let alloc = UcxBasicAlloc {
            mem: self.mem.sub_alloc(offset, size),
            data_num_bytes: size,
            my_pe: self.my_pe,
            num_pes: self.num_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_pes: self.same_node_pes.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.shifted_same_node_bases(offset),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: self.rt_ref_cnt_offset, //keep the same ref count offset as the parent allocation if this is actually a rt alloc, it will be updated when converted to a rt_alloc
            context: self.context.clone(),
            worker: self.worker.clone(),
            endpoints: self.endpoints.clone(),
            remote_keys: Arc::new(remote_keys),
            alloc_table: self.alloc_table.clone(),
            ucc_team: self.ucc_team.clone(),
            ucc_sub_teams: self.ucc_sub_teams.clone(),
        };

        debug!(target: "ucx", "Created UCX sub-allocation: {:?}", alloc);
        Ok(alloc)
    }

    //we call this function to create a sub-allocation that is tracked as part of a runtime allocation
    pub(crate) fn rt_alloc(
        &self,
        alloc_table: BTreeAlloc,
        offset: usize,
        padding: usize,
        size: usize,
    ) -> AllocResult<Self> {
        if offset + size > self.num_bytes() {
            return Err(AllocError::InvalidSubAlloc(offset, size));
        }
        let data_bytes = size - padding - std::mem::size_of::<AtomicUsize>();
        let my_remote_keys = self
            .remote_keys
            .iter()
            .map(|(pe, remote)| {
                (
                    *pe,
                    RemoteAddressInfo {
                        addr: remote.addr + offset,
                        rkey: remote.rkey.clone(),
                    },
                )
            })
            .collect::<HashMap<usize, RemoteAddressInfo>>();

        self.increment_fabric_ref_count();
        let ref_cnt_offset = offset + data_bytes + padding;
        let encoded = encode_ref_count_and_padding(1, padding);

        let (mem_handles, remote_keys) = match &self.alloc_table {
            AllocTable::Fabric(mem_handles, remote_keys) => {
                (mem_handles.clone(), remote_keys.clone())
            }
            AllocTable::Runtime(_, _, mem_handles, remote_keys) => {
                (mem_handles.clone(), remote_keys.clone())
            }
        };

        let mem = self.mem.sub_alloc(offset, size);
        let addr = mem.addr;

        let alloc = UcxBasicAlloc {
            mem,
            data_num_bytes: data_bytes,
            my_pe: self.my_pe,
            num_pes: self.num_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_pes: self.same_node_pes.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.shifted_same_node_bases(offset),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset,
            context: self.context.clone(),
            worker: self.worker.clone(),
            endpoints: self.endpoints.clone(),
            remote_keys: Arc::new(my_remote_keys),
            alloc_table: AllocTable::Runtime(
                alloc_table,
                addr,
                mem_handles.clone(),
                remote_keys.clone(),
            ),
            ucc_team: self.ucc_team.clone(),
            ucc_sub_teams: self.ucc_sub_teams.clone(),
        };

        unsafe {
            AtomicUsize::from_ptr(
                alloc
                    .mem
                    .inner
                    .ref_cnt_ptr(alloc.rt_ref_cnt_offset, 1)
                    .cast_mut()
                    .cast::<usize>(),
            )
            .store(encoded, Ordering::SeqCst);
        }
        debug!(target: "ucx", "Created UCX rt-sub-allocation: {:?}", alloc);
        Ok(alloc)
    }

    // This function is used to construct an rt_alloc from a raw sub-allocation
    // typically paired with a call to leak() we decrement the ref count as this instance recaptures the leaked instance
    pub(crate) fn as_rt_alloc(self, alloc_table: BTreeAlloc) -> AllocResult<Self> {
        let (mem_handles, remote_keys) = match &self.alloc_table {
            AllocTable::Fabric(mem_handles, remote_keys) => {
                (mem_handles.clone(), remote_keys.clone())
            }
            AllocTable::Runtime(_, _, mem_handles, remote_keys) => {
                (mem_handles.clone(), remote_keys.clone())
            }
        };

        //since we are recapturing a leaked alloc, the non-rt sub-allocation we are converting should contain the appropriate ref count space at the end of the allocation
        let ref_cnt_offset = ((self.start() - self.mem.inner.as_ptr() as usize) + self.num_bytes())
            - std::mem::size_of::<AtomicUsize>();

        let encoded_ref_count = unsafe {
            AtomicUsize::from_ptr(
                self.mem
                    .inner
                    .ref_cnt_ptr(ref_cnt_offset, 1)
                    .cast_mut()
                    .cast::<usize>(),
            )
            .load(Ordering::SeqCst)
        };

        let padding = decode_padding(encoded_ref_count);

        let alloc = Self {
            mem: self.mem.clone(),
            data_num_bytes: self.data_num_bytes - padding - std::mem::size_of::<AtomicUsize>(),
            my_pe: self.my_pe,
            num_pes: self.num_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_pes: self.same_node_pes.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.same_node_bases.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset,
            context: self.context.clone(),
            worker: self.worker.clone(),
            endpoints: self.endpoints.clone(),
            remote_keys: self.remote_keys.clone(),
            alloc_table: AllocTable::Runtime(
                alloc_table,
                self.mem.addr,
                mem_handles.clone(),
                remote_keys.clone(),
            ),
            ucc_team: self.ucc_team.clone(),
            ucc_sub_teams: self.ucc_sub_teams.clone(),
        };

        debug!(target: "ucx", "Converted UCX alloc to rt-alloc: {:?}", alloc);
        Ok(alloc)
    }

    pub(crate) fn leak(self) -> Option<CommAllocAddr> {
        match self.alloc_table {
            AllocTable::Fabric(_, _) => None, //only rt_allocs can be leaked
            AllocTable::Runtime(_, _, _, _) => {
                self.increment_fabric_ref_count(); //increment the ref count to account for the leaked instance
                self.increment_rt_ref_count(); //increment the ref count to account for the leaked instance
                debug!(target: "ucx", "Leaked UCX rt-alloc: {:?}", self);
                Some(CommAllocAddr(self.start()))
            }
        }
    }

    pub(crate) fn increment_fabric_ref_count(&self) -> usize {
        let ref_count = unsafe {
            AtomicUsize::from_ptr(
                self.mem
                    .inner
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
                    .inner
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
                    .inner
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
                    .inner
                    .ref_cnt_ptr(self.rt_ref_cnt_offset, 1)
                    .cast_mut()
                    .cast::<usize>(),
            )
        };
        decrement_ref_count(ref_count)
    }

    pub(crate) unsafe fn put_inner<T: Copy>(
        &self,
        pe: usize,
        offset: usize, //with respect to T
        src_addr: &[T],
        blocking: bool,
        managed: bool,
    ) -> Option<UcxBasicRequest> {
        let offset = offset * std::mem::size_of::<T>();
        trace!(target: "ucx",
            "put_inner my_pe {} pe {} offset {} src_addr len {} * size_of T {} total bytes {}, alloc local size {}",
            self.my_pe,
            pe,
            offset,
            src_addr.len(),
            std::mem::size_of::<T>(),
            src_addr.len() * std::mem::size_of::<T>(),
            self.num_bytes(),
        );
        assert!(offset + src_addr.len() * std::mem::size_of::<T>() <= self.num_bytes());
        trace!(target: "ucx", "put_inner pe {} offset {} src_addr {:p} local addr {:p}", pe, offset, src_addr.as_ptr(), (self.start() + offset) as *mut u8);
        if pe == self.my_pe {
            // SAFETY: local put: the assert above bounds offset + len*size_of::<T>() by num_bytes(), so the destination lies in this PE's allocation; src_addr is a live slice (ptr::copy tolerates overlap).
            unsafe {
                std::ptr::copy(
                    src_addr.as_ptr().cast::<u8>(),
                    (self.start() + offset) as *mut u8,
                    src_addr.len() * std::mem::size_of::<T>(),
                )
            };
            trace!(target: "ucx", "Completed local put to pe {} at offset {}", pe, offset);
            return None;
        }
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(addr) = self.same_node_addr(pe, offset) {
            // SAFETY: `same_node_addr` yields an address inside the peer's mapped on-node region, valid for `len * size_of::<T>()` bytes (offset checked against `num_bytes()` above), and the local buffer is valid for the same length; `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    src_addr.as_ptr().cast::<u8>(),
                    addr.as_ptr::<u8>().cast_mut(),
                    src_addr.len() * std::mem::size_of::<T>(),
                );
            }
            trace!(target: "ucx", "Completed same-node put to pe {} at offset {}", pe, offset);
            return None;
        }
        let (remote_addr, rkey) = if let Some(remote_info) = self.remote_keys.get(&pe) {
            trace!(target: "ucx", "Found remote key for pe {}: addr {:x} rkey {:?}", pe, remote_info.addr, remote_info.rkey);
            (remote_info.addr, &remote_info.rkey)
        } else {
            trace!(target: "ucx", "Missing remote key for pe {}", pe);
            panic!("put_inner missing remote key for pe {}", pe);
        };
        trace!(target: "ucx",
            "put to pe {} at remote addr {:x} + offset {:?}, final addr: {:x} rkey: {:?}",
            pe,
            remote_addr,
            offset,
            remote_addr + offset,
            rkey
        );
        let req = self.endpoints[pe].put(
            src_addr.as_ptr().cast(),
            src_addr.len() * std::mem::size_of::<T>(),
            remote_addr + offset,
            rkey,
            managed,
        );
        if blocking {
            if let Some(req) = req {
                req.wait().expect("blocking_put failed");
            }
            None
        } else {
            req
        }
    }

    pub(crate) unsafe fn inner_get<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        blocking: bool,
        dst_addr: &mut [T],
    ) -> Option<UcxBasicRequest> {
        let offset = offset * std::mem::size_of::<T>();
        trace!(target: "ucx",
            "get_inner pe {} offset {} dst_addr len {} * size_of T {} total bytes {}, alloc local size {}",
            pe,
            offset,
            dst_addr.len(),
            std::mem::size_of::<T>(),
            dst_addr.len() * std::mem::size_of::<T>(),
            self.num_bytes(),
        );
        assert!(offset + dst_addr.len() * std::mem::size_of::<T>() <= self.num_bytes());
        if pe == self.my_pe {
            // SAFETY: local get: the assert above bounds offset + len*size_of::<T>() by num_bytes(), so the source lies in this PE's allocation; dst_addr is a live exclusive slice.
            unsafe {
                std::ptr::copy(
                    (self.start() + offset) as *const u8,
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    dst_addr.len() * std::mem::size_of::<T>(),
                )
            };
            return None;
        }
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(addr) = self.same_node_addr(pe, offset) {
            // SAFETY: `same_node_addr` yields an address inside the peer's mapped on-node region, valid for `len * size_of::<T>()` bytes (offset checked against `num_bytes()` above), and the local buffer is valid for the same length; `ptr::copy` permits overlap.
            unsafe {
                std::ptr::copy(
                    addr.as_ptr::<u8>(),
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    dst_addr.len() * std::mem::size_of::<T>(),
                );
            }
            return None;
        }
        let (remote_addr, rkey) = if let Some(remote_info) = self.remote_keys.get(&pe) {
            (remote_info.addr, &remote_info.rkey)
        } else {
            panic!("inner_get missing remote key for pe {}", pe);
        };
        let req = self.endpoints[pe].get(
            dst_addr.as_mut_ptr() as _,
            dst_addr.len() * std::mem::size_of::<T>(),
            remote_addr + offset,
            rkey,
        );
        if blocking {
            req.wait().expect("blocking_get failed");
            None
        } else {
            Some(req)
        }
    }

    /// Like [`inner_get`](Self::inner_get), for a destination that may not be registered memory.
    ///
    /// When `dst_registered` is false and the transfer falls in the staging range, the data is fetched into a block of
    /// the context's staging pool (registered once, so UCX neither registers `dst_addr` for every operation nor copies
    /// through its own bounce buffers) and the returned [`StagedGet`] must be `finish`ed once the returned request has
    /// completed. With `blocking` the whole get, including the copy out, is done before this returns.
    ///
    /// `wait` says what to do if the pool has no block: see [`GetWait`]. `None` is returned (and nothing issued) only
    /// for `TryOnly` and `Wait`, when the operation has to be tried again.
    pub(crate) unsafe fn inner_get_staged<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        blocking: bool,
        dst_addr: &mut [T],
        dst_registered: bool,
        wait: GetWait<'_, '_>,
    ) -> Option<(Option<UcxBasicRequest>, Option<StagedGet<T>>)> {
        let bytes = dst_addr.len() * std::mem::size_of::<T>();
        let pool = self.context.staging();
        // A local or same-node get is a plain copy and needs no staging; `inner_get` does those.
        let remote = pe != self.my_pe;
        #[cfg(feature = "enable-on-node-shmem")]
        let remote = remote
            && self
                .same_node_addr(pe, offset * std::mem::size_of::<T>())
                .is_none();
        if dst_registered || !remote || !pool.wants(bytes) {
            // SAFETY: inner_get's contract (dst_addr valid until the get completes) is inherited from this fn's own contract; dst_addr is passed through unchanged.
            return Some((
                unsafe { self.inner_get(pe, offset, blocking, dst_addr) },
                None,
            ));
        }
        let offset = offset * std::mem::size_of::<T>();
        assert!(offset + bytes <= self.num_bytes());
        let (remote_addr, rkey) = if let Some(remote_info) = self.remote_keys.get(&pe) {
            (remote_info.addr, &remote_info.rkey)
        } else {
            panic!("inner_get_staged missing remote key for pe {}", pe);
        };
        let acquired = match wait {
            GetWait::Fallback => pool.acquire(bytes),
            GetWait::TryOnly => match pool.try_acquire(bytes) {
                StagingTry::Got(staging) => Some(staging),
                StagingTry::NotWanted => None,
                StagingTry::Exhausted => return None,
            },
            GetWait::Wait(cx, slot) => match pool.poll_acquire(cx, bytes, slot) {
                std::task::Poll::Ready(staging) => staging,
                std::task::Poll::Pending => return None,
            },
        };
        match acquired {
            Some(staging) => {
                let memh = UcxSlabBacking::memh(staging.token());
                let req = self.endpoints[pe].get_with_memh(
                    staging.ptr(),
                    bytes,
                    remote_addr + offset,
                    rkey,
                    memh,
                );
                let staged = StagedGet::new(staging, dst_addr.as_mut_ptr(), dst_addr.len());
                if blocking {
                    req.wait().expect("blocking_get failed");
                    staged.finish();
                    Some((None, None))
                } else {
                    Some((Some(req), Some(staged)))
                }
            }
            // No staging block (the pool could not provide one): the caller's buffer, as `inner_get` does.
            // SAFETY: same as the inner_get call above: dst_addr is passed through unchanged under this fn's contract.
            None => Some((
                unsafe {
                    self.inner_get(pe, offset / std::mem::size_of::<T>(), blocking, dst_addr)
                },
                None,
            )),
        }
    }

    pub(crate) fn inner_atomic_op<T: Copy + 'static>(
        &self,
        pe: usize,
        offset: usize,
        blocking: bool,
        op: &AtomicOp<T>,
        managed: bool,
    ) -> Option<UcxBasicRequest> {
        #[cfg(feature = "enable-on-node-shmem")]
        if matches!(
            op,
            AtomicOp::Write(_)
                | AtomicOp::Sum(_)
                | AtomicOp::Sub(_)
                | AtomicOp::BitAnd(_)
                | AtomicOp::BitOr(_)
                | AtomicOp::BitXor(_)
        ) {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr(pe, offset_bytes) {
                // a CPU atomic completes synchronously: there is no request to wait for
                crate::lamellae::comm::atomic::net_atomic_op(op, &addr);
                return None;
            }
        }
        let offset = offset * std::mem::size_of::<T>();
        debug_assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let (remote_addr, rkey) = if let Some(remote_info) = self.remote_keys.get(&pe) {
            (remote_info.addr, &remote_info.rkey)
        } else {
            panic!("inner_atomic_op missing remote key for pe {}", pe);
        };
        let req = match op {
            AtomicOp::Write(val) => self.endpoints[pe].atomic_swap(
                val.as_ref().get_ref(),
                &raw const ATOMIC_PUT_TMP as *mut T,
                remote_addr + offset,
                rkey,
                managed,
            ),
            AtomicOp::Sum(_)
            | AtomicOp::Sub(_)
            | AtomicOp::BitAnd(_)
            | AtomicOp::BitOr(_)
            | AtomicOp::BitXor(_) => {
                let (ucx_op, val) = Self::ucx_atomic_update(op);
                self.endpoints[pe].atomic_op(ucx_op, val, remote_addr + offset, rkey, managed)
            }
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
            _ => panic!("Unsupported atomic operation"),
        };
        if blocking {
            self.endpoints[pe]
                .ep_wait_all()
                .expect("blocking_atomic_op failed");
            None
        } else {
            req
        }
    }

    pub(crate) fn inner_atomic_fetch_op<T: Copy + 'static>(
        &self,
        pe: usize,
        offset: usize,
        blocking: bool,
        op: &AtomicOp<T>,
        result: &mut [T],
    ) -> Option<UcxBasicRequest> {
        #[cfg(feature = "enable-on-node-shmem")]
        if matches!(
            op,
            AtomicOp::Read(_)
                | AtomicOp::Write(_)
                | AtomicOp::FetchSum(_)
                | AtomicOp::FetchSub(_)
                | AtomicOp::FetchBitAnd(_)
                | AtomicOp::FetchBitOr(_)
                | AtomicOp::FetchBitXor(_)
        ) {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr(pe, offset_bytes) {
                crate::lamellae::comm::atomic::net_atomic_fetch_op(op, &addr, result.as_mut_ptr());
                return None;
            }
        }
        let offset = offset * std::mem::size_of::<T>();
        debug_assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let req = match op {
            AtomicOp::Read(zero) => {
                let (remote_addr, rkey) = if let Some(remote_info) = self.remote_keys.get(&pe) {
                    (remote_info.addr, &remote_info.rkey)
                } else {
                    panic!(
                        "inner_atomic_fetch_op missing remote key for pe {} (read)",
                        pe
                    );
                };
                self.endpoints[pe].atomic_get(
                    zero.as_ptr(),
                    result.as_mut_ptr(),
                    remote_addr + offset,
                    rkey,
                )
            }
            AtomicOp::Write(_)
            | AtomicOp::FetchSum(_)
            | AtomicOp::FetchSub(_)
            | AtomicOp::FetchBitAnd(_)
            | AtomicOp::FetchBitOr(_)
            | AtomicOp::FetchBitXor(_) => {
                let (ucx_op, val) = Self::ucx_atomic_update(op);
                let (remote_addr, rkey) = if let Some(remote_info) = self.remote_keys.get(&pe) {
                    (remote_info.addr, &remote_info.rkey)
                } else {
                    panic!("inner_atomic_fetch_op missing remote key for pe {}", pe);
                };
                self.endpoints[pe].atomic_fetch_op(
                    ucx_op,
                    val,
                    result.as_mut_ptr(),
                    remote_addr + offset,
                    rkey,
                )
            }
            AtomicOp::Min(_)
            | AtomicOp::Max(_)
            | AtomicOp::Sum(_)
            | AtomicOp::Sub(_)
            | AtomicOp::Prod(_)
            | AtomicOp::BitAnd(_)
            | AtomicOp::BitOr(_)
            | AtomicOp::BitXor(_) => {
                panic!("Non-fetch atomic ops must use the non-fetch path")
            }
            AtomicOp::Cas => {
                panic!("Compare atomic ops must use the compare path")
            }
            _ => panic!("Unsupported atomic operation"),
        };
        if blocking {
            req.wait().expect("atomic_fetch_op_blocking failed");
            None
        } else {
            Some(req)
        }
    }

    pub(crate) fn inner_atomic_compare_exchange_op<T: Copy + 'static>(
        &self,
        pe: usize,
        offset: usize,
        blocking: bool,
        compare: *const T,
        result: &mut [T],
    ) -> Option<UcxBasicRequest> {
        #[cfg(feature = "enable-on-node-shmem")]
        {
            let offset_bytes = offset * std::mem::size_of::<T>();
            if let Some(addr) = self.same_node_atomic_addr(pe, offset_bytes) {
                // SAFETY: `compare` points to the caller's current value, valid for a read of one `T`.
                let current = unsafe { *compare };
                // `result[0]` is pre-initialised to `new`, and receives the old value (the UCX contract)
                let new = result[0];
                result[0] = match crate::lamellae::comm::atomic::net_atomic_compare_exchange(
                    current, new, &addr,
                ) {
                    Ok(old) | Err(old) => old,
                };
                return None;
            }
        }
        let offset = offset * std::mem::size_of::<T>();
        debug_assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let (remote_addr, rkey) = if let Some(remote_info) = self.remote_keys.get(&pe) {
            (remote_info.addr, &remote_info.rkey)
        } else {
            panic!(
                "inner_atomic_compare_exchange_op missing remote key for pe {}",
                pe
            );
        };
        // result[0] must be pre-initialized to `new` (Z) before calling;
        // after completion it holds the original remote value (old Y).
        let req = self.endpoints[pe].atomic_compare_swap(
            compare,
            result.as_mut_ptr(),
            remote_addr + offset,
            rkey,
        );
        if blocking {
            req.wait()
                .expect("atomic_compare_exchange_blocking_op failed");
            None
        } else {
            Some(req)
        }
    }

    pub(crate) fn allgather_inner<T: Copy + 'static>(
        &self,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<Option<UccRequest>, ucc::Error> {
        if let Some(ucc_team) = self.ucc() {
            let req = ucc_team.allgather(src, result)?;

            if blocking {
                self.wait_ucc_request(&req)?;
                Ok(None)
            } else {
                Ok(Some(req))
            }
        } else {
            panic!("UCC team not initialized (or destroyed at the world teardown) for allgather");
        }
    }

    pub(crate) fn allreduce_inner<T: Copy + 'static>(
        &self,
        op: &AllReduceOp,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<Option<UccRequest>, ucc::Error> {
        if let Some(ucc_team) = self.ucc() {
            let req = ucc_team.allreduce(src, result, op.clone())?;
            if blocking {
                self.wait_ucc_request(&req)?;
                Ok(None)
            } else {
                Ok(Some(req))
            }
        } else {
            panic!("UCC team not initialized (or destroyed at the world teardown) for allreduce");
        }
    }

    pub(crate) fn allreduce_inplace_inner<T: Copy + 'static>(
        &self,
        op: &AllReduceOp,
        src_and_result: &mut [T],
        blocking: bool,
    ) -> Result<Option<UccRequest>, ucc::Error> {
        if let Some(ucc_team) = self.ucc() {
            let req = ucc_team.allreduce_inplace(src_and_result, op.clone())?;
            if blocking {
                self.wait_ucc_request(&req)?;
                Ok(None)
            } else {
                Ok(Some(req))
            }
        } else {
            panic!("UCC team not initialized (or destroyed at the world teardown) for allreduce");
        }
    }

    pub(crate) fn alltoall_inner<T: Copy + 'static>(
        &self,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<Option<UccRequest>, ucc::Error> {
        if let Some(ucc_team) = self.ucc() {
            let req = ucc_team.allgather(src, result)?;
            if blocking {
                self.wait_ucc_request(&req)?;
                Ok(None)
            } else {
                Ok(Some(req))
            }
        } else {
            panic!("UCC team not initialized (or destroyed at the world teardown) for alltoall");
        }
    }

    pub(crate) fn reduce_inner<T: Copy + 'static>(
        &self,
        op: &AllReduceOp,
        src: &[T],
        slice_or_pe: RootOrSliceMut<'_, T>,
        blocking: bool,
    ) -> Result<Option<UccRequest>, ucc::Error> {
        if let Some(ucc_team) = self.ucc() {
            let (result, root_pe) = match slice_or_pe {
                RootOrSliceMut::Root(result) => (Some(result), ucc_team.team_pe()),
                RootOrSliceMut::NotRoot(root_pe) => (None, root_pe),
            };
            // A non-root PE has no result buffer and UCC ignores the destination there: pass `src`'s address as a raw
            // pointer, not a `&mut` made from the shared `src`.
            let (res, res_len) = match result {
                Some(res) => (res.as_mut_ptr(), res.len()),
                None => (src.as_ptr().cast_mut(), src.len()),
            };

            // SAFETY: `src` and the root's `res` are live for the call; a non-blocking request's buffers are kept alive
            // by the collective future that owns them until the request completes (as before).
            let req = unsafe { ucc_team.reduce(src, res, res_len, root_pe, op.clone()) }?;
            if blocking {
                self.wait_ucc_request(&req)?;
                Ok(None)
            } else {
                Ok(Some(req))
            }
        } else {
            panic!("UCC team not initialized (or destroyed at the world teardown) for reduce");
        }
    }

    pub(crate) fn gather_inner<T: Copy + 'static>(
        &self,
        src: &[T],
        slice_or_pe: RootOrSliceMut<'_, T>,
        blocking: bool,
    ) -> Result<Option<UccRequest>, ucc::Error> {
        if let Some(ucc_team) = self.ucc() {
            let (result, root_pe) = match slice_or_pe {
                RootOrSliceMut::Root(result) => (Some(result), ucc_team.team_pe()),
                RootOrSliceMut::NotRoot(root_pe) => (None, root_pe),
            };
            // As in `reduce_inner`: a raw pointer for the ignored non-root destination.
            let (res, res_len) = match result {
                Some(res) => (res.as_mut_ptr(), res.len()),
                None => (src.as_ptr().cast_mut(), src.len()),
            };

            // SAFETY: as in `reduce_inner`.
            let req = unsafe { ucc_team.gather(src, res, res_len, root_pe) }?;
            if blocking {
                self.wait_ucc_request(&req)?;
                Ok(None)
            } else {
                Ok(Some(req))
            }
        } else {
            panic!("UCC team not initialized (or destroyed at the world teardown) for gather");
        }
    }

    pub(crate) fn broadcast_inner<T: Copy + 'static>(
        &self,
        root_src: RootSrcOrSliceMut<'_, T>,
        blocking: bool,
    ) -> Result<Option<UccRequest>, ucc::Error> {
        if let Some(ucc_team) = self.ucc() {
            let (buf, root_pe) = match root_src {
                RootSrcOrSliceMut::Root(src) => (src, ucc_team.team_pe()),
                RootSrcOrSliceMut::NotRoot(result, root_pe) => (result, root_pe),
            };
            // UCC broadcasts in place: one raw pointer for source and destination, instead of a `&[T]` and a `&mut [T]`
            // over the same buffer.
            let (ptr, len) = (buf.as_mut_ptr(), buf.len());
            // SAFETY: `buf` is exclusively borrowed for the call; a non-blocking request's buffer is kept alive by the
            // collective future that owns it until the request completes (as before).
            let req = unsafe { ucc_team.broadcast(ptr, len, root_pe) }?;
            if blocking {
                self.wait_ucc_request(&req)?;
                Ok(None)
            } else {
                Ok(Some(req))
            }
        } else {
            panic!("UCC team not initialized (or destroyed at the world teardown) for broadcast");
        }
    }

    pub(crate) fn scatter_inner<T: Copy + 'static>(
        &self,
        res: &mut [T],
        src_or_root_pe: RootSrcSliceOrNone<'_, T>,
        blocking: bool,
    ) -> Result<Option<UccRequest>, ucc::Error> {
        if let Some(ucc_team) = self.ucc() {
            let (src, root_pe) = match src_or_root_pe {
                RootSrcSliceOrNone::Root(src) => (src, ucc_team.team_pe()),
                RootSrcSliceOrNone::NotRoot(root_pe) => (
                    unsafe { std::slice::from_raw_parts(res.as_ptr(), res.len()) },
                    root_pe,
                ),
            };

            let req = ucc_team.scatter(src, res, root_pe)?;
            if blocking {
                self.wait_ucc_request(&req)?;
                Ok(None)
            } else {
                Ok(Some(req))
            }
        } else {
            panic!("UCC team not initialized (or destroyed at the world teardown) for scatter");
        }
    }

    pub(crate) fn reduce_scatter_inner<T: Copy + 'static>(
        &self,
        op: &AllReduceOp,
        src: &[T],
        result: &mut [T],
        blocking: bool,
    ) -> Result<Option<UccRequest>, ucc::Error> {
        if let Some(ucc_team) = self.ucc() {
            let req = ucc_team.reduce_scatter(src, result, op.clone())?;
            if blocking {
                self.wait_ucc_request(&req)?;
                Ok(None)
            } else {
                Ok(Some(req))
            }
        } else {
            panic!(
                "UCC team not initialized (or destroyed at the world teardown) for reduce_scatter"
            );
        }
    }

    pub(crate) fn wait_ucc_request(&self, req: &UccRequest) -> Result<(), ucc::Error> {
        if let Some(ucc_team) = self.ucc() {
            while let Err(err) = req.test() {
                if !matches!(err, Error::Inprogress) {
                    return Err(err);
                }
                ucc_team.context.progress()?;
                crate::lamellae::comm::blocking_progress();
            }
            Ok(())
        } else {
            panic!(
                "UCC team not initialized (or destroyed at the world teardown) for waiting on UCC request"
            );
        }
    }

    /// Non-blocking, single-shot-per-call version of `wait_ucc_request`. Caller
    /// must keep polling (e.g. via a waker) until this returns `Poll::Ready`.
    pub(crate) fn poll_wait_ucc_request(&self, req: &UccRequest) -> Poll<Result<(), ucc::Error>> {
        if let Some(ucc_team) = self.ucc() {
            match req.test() {
                Ok(()) => Poll::Ready(Ok(())),
                Err(Error::Inprogress) => {
                    let _ = ucc_team.context.progress();
                    Poll::Pending
                }
                Err(e) => Poll::Ready(Err(e)),
            }
        } else {
            panic!(
                "UCC team not initialized (or destroyed at the world teardown) for waiting on UCC request"
            );
        }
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
        let len = self.mem.size / std::mem::size_of::<usize>();
        assert!(
            index < len,
            "atomic_load_usize index {index} out of range (len {len})"
        );
        assert!(
            self.mem.addr.is_multiple_of(std::mem::align_of::<usize>()),
            "atomic_load_usize on an allocation not aligned for usize"
        );
        let base = self.mem.addr as *mut usize;
        // SAFETY: `index < len` (checked above), so the offset stays inside this allocation's live registered range.
        let slot = unsafe { base.add(index) };
        // SAFETY: `slot` is a live, `usize`-aligned (checked above) slot inside this allocation, taken from the
        // allocation's address rather than from a reference.
        let word = unsafe { std::sync::atomic::AtomicUsize::from_ptr(slot) };
        word.load(order)
    }

    /// # Safety
    /// See `MemoryHandle::as_slice`: no remote or local one-sided write may be in flight to the elements read through the
    /// slice while it is alive, and the allocation must be aligned for `T`.
    pub(crate) unsafe fn as_slice<T>(&self) -> &[T] {
        // SAFETY: this function's contract is `MemoryHandle::as_slice`'s.
        unsafe { self.mem.as_slice() }
    }

    pub(crate) fn wait_ucc_all(&self) {
        if let Some(ucc_team) = self.ucc() {
            loop {
                ucc_team.context.progress().unwrap();
                let completed = ucc_team
                    .req_completed
                    .load(std::sync::atomic::Ordering::SeqCst);
                let pending = ucc_team
                    .req_pending
                    .load(std::sync::atomic::Ordering::SeqCst);
                if completed == pending {
                    break;
                }
                crate::lamellae::comm::blocking_progress();
                std::thread::yield_now();
            }
        }
        // else {
        //     panic!("UCC team not initialized (or destroyed at the world teardown) for waiting on UCC requests");
        // }
    }

    /// Non-blocking, single-shot-per-call flush of this PE's one-sided operations (puts, gets, atomics), not
    /// collectives. Caller owns `state` across polls and must keep polling (e.g. via a waker) until this returns
    /// `Poll::Ready`.
    pub(crate) fn poll_wait_rma(
        &self,
        state: &mut AllocFlushState,
    ) -> Poll<Result<(), error::Error>> {
        match self.worker.poll_wait_all(&mut state.worker) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {}
        }
        Poll::Ready(Ok(()))
    }

    /// Wait until this PE's outstanding one-sided operations (puts, gets, atomics) have completed.  This does NOT wait for
    /// collectives: a UCX worker flush cannot tell puts from gets, so it covers both.
    pub(crate) fn wait_rma(&self) {
        self.worker
            .wait_all()
            .expect("UcxBasicAlloc::wait_rma failed waiting on UCX requests");
    }

    /// One progress pass over this PE's worker, for spin-waits that peers' AM-emulated RMA depends on (review F1).
    pub(crate) fn progress_rma(&self) {
        self.worker.progress();
    }

    /// Wait until every UCC collective request issued so far has completed.  Note that this includes a collective the caller
    /// may itself be waiting in, so it must not be called from a task that runs inside a collective wait.
    pub(crate) fn wait_collectives(&self) {
        self.wait_ucc_all();
    }

    /// Everything outstanding: one-sided operations and collectives.
    pub(crate) fn wait(&self) {
        self.wait_rma();
        self.wait_collectives();
    }
}

#[lamellar_prof::prof]
impl Drop for UcxBasicAlloc {
    fn drop(&mut self) {
        trace!(target: "ucx", "drop UcxBasicAlloc mem: {:x} - ({:x}) {:x} {:?}",
                self.mem.addr,
                self.mem.addr + self.data_num_bytes,
                self.mem.addr + self.mem.size,
                self);
        let fabric_ref_count = self.decrement_fabric_ref_count();
        match &self.alloc_table {
            AllocTable::Fabric(mem_handles, remote_keys) => {
                if fabric_ref_count == 3 {
                    debug!(target: "ucx", "Dropping UCX alloc: {:?}", self);
                    //last reference, remove from world tracking
                    mem_handles
                        .lock()
                        .unwrap()
                        .retain(|a| a.mem.inner.addr != self.mem.inner.addr);
                    remote_keys
                        .lock()
                        .unwrap()
                        .retain(|(a, _)| a.mem.inner.addr != self.mem.inner.addr);
                    self.release_ucc_sub_team();
                }
                if fabric_ref_count == 1 {
                    let mem_handles_count = Arc::strong_count(&mem_handles);
                    let mem_handle_count = Arc::strong_count(&self.mem.inner);
                    let remote_keys_count = Arc::strong_count(&remote_keys);
                    debug!(
                        "Dropping UCX alloc:  mem_handles_count: {}, mem_handle_count: {}, remote_keys_count: {}",
                        mem_handles_count, mem_handle_count, remote_keys_count
                    );
                }
            }
            AllocTable::Runtime(rt_alloc_table, addr, mem_handles, remote_keys) => {
                let rt_ref_cnt = self.decrement_rt_ref_count();
                if rt_ref_cnt == 1 {
                    debug!(target: "ucx", "Dropping UCX rt-alloc: {:?}", self);
                    //last rt reference, free from alloc table
                    rt_alloc_table.free(*addr).expect(&format!(
                        "[{:?}] Error removing from runtime alloc table {:x}",
                        std::thread::current().id(),
                        addr
                    ));
                }
                if fabric_ref_count == 3 {
                    debug!(target: "ucx", "Dropping UCX alloc (from RT): {:?}", self);
                    //last reference, remove from world tracking
                    mem_handles
                        .lock()
                        .unwrap()
                        .retain(|a| a.mem.inner.addr != self.mem.inner.addr);
                    remote_keys
                        .lock()
                        .unwrap()
                        .retain(|(a, _)| a.mem.inner.addr != self.mem.inner.addr);
                    self.release_ucc_sub_team();
                }
                // if fabric_ref_count == 1 {
                //     let mem_handles_count = Arc::strong_count(&mem_handles);
                //     let mem_handle_count = Arc::strong_count(&self.mem.inner);
                //     let remote_keys_count = Arc::strong_count(&remote_keys);
                //     debug!("Dropping UCX alloc:  mem_handles_count: {}, mem_handle_count: {}, remote_keys_count: {}",
                //     mem_handles_count, mem_handle_count, remote_keys_count);
                // }
            }
        }
        trace!(target: "drop", "end drop UcxBasicAlloc");
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OneSidedUcxBasicAlloc {
    pub(crate) remote_pe: usize,
    pub(crate) alloc: UcxBasicAlloc,
}

impl OneSidedUcxBasicAlloc {
    pub(crate) fn num_bytes(&self) -> usize {
        self.alloc.num_bytes()
    }
    pub(crate) fn start(&self) -> usize {
        self.alloc.start()
    }
    pub(crate) fn sub_alloc(&self, offset: usize, size: usize) -> AllocResult<Self> {
        Ok(OneSidedUcxBasicAlloc {
            remote_pe: self.remote_pe,
            alloc: self.alloc.sub_alloc(offset, size)?,
        })
    }
}

impl From<OneSidedUcxBasicAlloc> for CommAlloc {
    fn from(alloc: OneSidedUcxBasicAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::OneSidedUcxBasicAlloc(alloc)),
            // alloc_type: CommAllocType::Remote,
        }
    }
}
