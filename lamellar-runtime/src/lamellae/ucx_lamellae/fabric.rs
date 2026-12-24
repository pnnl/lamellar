use crate::lamellae::comm::atomic::AtomicOpType;
mod context;
mod endpoint;
mod memory_region;
mod worker;
// The UCX error type is shared with the other UCX backend.
use crate::lamellae::ucx_common::error;

use super::rdma::{UcxOpError, ucx_op_abort};
use super::ucc::UccLib;
use crate::config;
use crate::lamellae::CollectiveOpKind;
use crate::lamellae::comm::staging::Try as StagingTry;
pub(crate) use crate::lamellae::comm::ucx_staging::{
    GetWait, StagedGet, UcxSlabBacking, UcxStagingWait,
};
use crate::lamellae::ucx_common::SLOT_TOKEN_BYTES;
use context::Context;
use endpoint::Endpoint;
pub(crate) use endpoint::UcxRequest;
use memory_region::{
    MemoryHandle, MemoryHandleInner, RKey, RemoteAddressInfo, exchange_key_alloc,
    exchange_key_sub_alloc,
};
use worker::FlushState;
pub(crate) use worker::Worker;

use crate::{
    lamellae::{
        AllocError, AllocResult, AllocationType, AtomicOp, CommAlloc, CommAllocAddr,
        CommAllocInner, FabricError,
        collective::{AllReduceOp, RootOrSliceMut, RootSrcOrSliceMut, RootSrcSliceOrNone},
        comm::alloc::*,
        ucx_lamellae::ucc::{self, Error, UccContext, UccRequest, UccTeam},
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
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    task::Poll,
};
use tracing::{debug, trace};

/// Worker index for a target PE. A plain `pe % shards` degenerates when PE ids have structure
/// (e.g. round-robin placement puts every remote PE at an odd id, so an even shard count would
/// leave half the workers idle); a multiplicative hash spreads them regardless of layout.
#[inline]
fn pe_shard(pe: usize, shards: usize) -> usize {
    (((pe as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 33) as usize) % shards
}

/// Upper bound on `LAMELLAR_UCX_WORKERS`; keeps `AllocFlushState` a small `Copy` type.
pub(crate) const MAX_SHARDS: usize = 16;

/// Workers per PE when `LAMELLAR_UCX_WORKERS` is unset: one per executor thread, at most this many.
/// More workers than this lost bandwidth on large puts and remote-atomic rate in the scaling sweeps
/// (every worker connects to every PE), except for one PE per node with many threads, which can set
/// `LAMELLAR_UCX_WORKERS` explicitly.
const DEFAULT_MAX_WORKERS: usize = 4;

/// The world's registry of sub-allocation UCC teams (`ucc_sub_teams`), shared with those allocations so that the last
/// handle of one can remove its team.
type UccSubTeams = Arc<Mutex<Vec<Arc<UccTeam>>>>;

/// One UCX worker plus its endpoints to every PE's matching worker (`endpoints[pe]`).
#[derive(Clone)]
pub(crate) struct Shard {
    pub(crate) worker: Arc<Worker>,
    pub(crate) endpoints: Vec<Arc<Endpoint>>,
}

pub(crate) struct UcxBarrier {
    counter: AtomicUsize,
    sub_counter: AtomicU32,
    num_pes: usize,
    my_pe: usize,
    buffer: UcxAlloc,
    sub_buffer: UcxAlloc,
    sub_last_seen: Mutex<Vec<u32>>,
}

/// Sets every local byte of the UCC bootstrap buffer to `u8::MAX` (the "not yet written" flag value), through a raw
/// pointer: peers write this buffer by RDMA during the bootstrap, so no `&mut` over it.
fn fill_oob_flags(alloc: &UcxAlloc) {
    let (ptr, len) = alloc.local_range_ptr();
    // SAFETY: `ptr..ptr + len` is this PE's live registered range. Callers fill it between two world barriers, when
    // no peer is writing it and no reference to it is held.
    unsafe { std::ptr::write_bytes(ptr, u8::MAX, len) };
}

impl UcxBarrier {
    fn new(num_pes: usize, my_pe: usize, buffer: UcxAlloc) -> Self {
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
        UcxBarrier {
            counter: AtomicUsize::new(1),
            sub_counter: AtomicU32::new(1),
            num_pes,
            my_pe,
            buffer: full_buffer,
            sub_buffer,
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

                barrier_alloc.progress_all();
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
                    barrier_alloc.progress_all();
                    std::thread::yield_now();
                }
            }

            trace!(target: "ucx", "PE {} completed round {}/{} of barrier", self.my_pe, round, num_rounds);
        }
        barrier_alloc.wait_rma();
        trace!(target: "ucx","PE {} exiting barrier", self.my_pe);
    }
}

pub(crate) struct UcxWorld {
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
    /// Shards 1..K (empty with one worker); shard 0 is `worker`/`endpoints` above.
    extra_shards: Arc<Vec<Shard>>,
    mem_handles: Arc<Mutex<Vec<UcxAlloc>>>,
    remote_keys: Arc<Mutex<Vec<(UcxAlloc, Vec<Option<RemoteAddressInfo>>)>>>,
    ucc_context: Option<Arc<UccContext>>,
    ucc_world_team: Option<Arc<UccTeam>>,
    /// The owner of every sub-allocation's UCC team. Allocation handles hold only `Weak` references, so `final_teardown`
    /// destroys every team, and then the UCC context, while the endpoints are still open, even when a handle outlives the
    /// world (UCX-LFBW-TD1).
    ucc_sub_teams: UccSubTeams,
    exchange_buffer: Option<UcxAlloc>,
    barrier: Option<Arc<Mutex<UcxBarrier>>>,
    ucc_world_buffer: Option<Arc<UcxAlloc>>,
    /// Guards `final_teardown` so it runs exactly once no matter who calls
    /// it: UcxComm::drop calls it explicitly (on a known-good thread), and
    /// Drop::drop below calls it too as a fallback. PMI barrier calls are
    /// not safe from an arbitrary OS thread, and Rust's implicit Arc-drop
    /// can run on any thread.
    teardown_done: AtomicBool,
}

#[cfg(feature = "enable-on-node-shmem")]
static UCX_SHMEM_ALLOC_ID: AtomicUsize = AtomicUsize::new(0);

impl std::fmt::Debug for UcxWorld {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("UcxWorld")
            .field("my_pe", &self.my_pe)
            .field("num_pes", &self.num_pes)
            .finish()
    }
}

/// UCX-EP2: the `LAMELLAR_UCX_LANES` summary of one remote endpoint of this PE, set at start-up; quoted by the error
/// messages of failed operations (UCX-ERR1).
static UCX_LANE_SUMMARY: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The lane summary recorded at start-up, or a note that there is none.
pub(crate) fn ucx_lane_summary() -> &'static str {
    UCX_LANE_SUMMARY.get().map_or(
        "not recorded (one PE, or the failure came before the endpoints were created)",
        |s| s.as_str(),
    )
}

/// The text of `ucp_ep_print_info` for `ep`, through an in-memory stream; `None` if the stream cannot be opened.
fn ep_print_info(ep: &Endpoint) -> Option<String> {
    let mut buf: *mut libc::c_char = std::ptr::null_mut();
    let mut len: libc::size_t = 0;
    // SAFETY: `buf` and `len` outlive the stream, which is closed before they are read.
    let f = unsafe { libc::open_memstream(&raw mut buf, &raw mut len) };
    if f.is_null() {
        return None;
    }
    // SAFETY: `ep.handle` is a live endpoint (owned by `ep`); UCX takes the worker lock itself in multi-thread mode.
    unsafe { lamellar_ucx_sys::ucp_ep_print_info(ep.handle, f.cast()) };
    // SAFETY: `f` came from `open_memstream` and is closed once; afterwards `buf` holds `len` bytes owned by us.
    unsafe { libc::fclose(f) };
    if buf.is_null() {
        return None;
    }
    // SAFETY: after `fclose`, `buf` points to `len` initialised bytes (plus a NUL) that the stream allocated for us.
    let bytes = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) };
    let text = String::from_utf8_lossy(bytes).into_owned();
    // SAFETY: `buf` was allocated by `open_memstream` with `malloc`, is not used after this, and is freed once.
    unsafe { libc::free(buf.cast()) };
    Some(text)
}

/// UCX-EP1: start-up phase times for `LAMELLAR_UCX_STARTUP_TIMING=1`. `mark(phase)` records the time since the previous
/// mark; `report` gathers every PE's times through PMI and PE 0 prints them (format in `comm::ucx_setup`). When timing is
/// off, nothing is recorded or exchanged.
struct StartupClock {
    on: bool,
    epoch_start: f64,
    start: std::time::Instant,
    last: std::time::Duration,
    phases: Vec<(&'static str, f64)>,
}

impl StartupClock {
    fn new(on: bool) -> Self {
        let epoch_start = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        StartupClock {
            on,
            epoch_start,
            start: std::time::Instant::now(),
            last: std::time::Duration::ZERO,
            phases: Vec::new(),
        }
    }

    fn mark(&mut self, phase: &'static str) {
        if self.on {
            let now = self.start.elapsed();
            self.phases.push((phase, (now - self.last).as_secs_f64()));
            self.last = now;
        }
    }

    /// Collective (every PE calls it when timing is on): the node count (a PMI collective under PMI-1/PMI-2), one PMI put
    /// and exchange, then PE 0 reads every PE's times and prints the lines. Every PMI call that can fence must be made
    /// by every PE, in the same order.
    fn report(&self, pmi: &Arc<dyn Pmi>, workers: usize, warmup: bool) {
        use crate::lamellae::comm::ucx_setup::{
            phase_stats, startup_config_line, startup_phase_line,
        };
        const KEY: &str = "lamellar_ucx_startup_times";
        // `num_nodes` is a collective under PMI-1 and PMI-2 (a put and a fence over every PE's node id; PMIx answers it
        // locally), so every PE calls it here, not just PE 0 below: a PE-0-only call left PE 0 two fences behind the
        // others, which then completed the next fences without it (`UcxComm::new`'s barrier, the heap's key exchange)
        // while the PEs on PE 0's node waited for its heap segment, and start-up hung under srun/PMI-2 (EP-START1).
        let num_nodes = pmi.num_nodes();
        let bytes = self
            .phases
            .iter()
            .flat_map(|(_, t)| t.to_ne_bytes())
            .collect::<Vec<u8>>();
        if let Err(e) = pmi.put(KEY, &bytes).and_then(|_| pmi.exchange()) {
            if pmi.rank() == 0 {
                eprintln!(
                    "{} phase=error PMI exchange of the start-up times failed: {e:?}",
                    crate::lamellae::comm::ucx_setup::STARTUP_TAG
                );
            }
            return;
        }
        if pmi.rank() != 0 {
            return;
        }
        let num_pes = pmi.ranks().len();
        let per_pe = (0..num_pes)
            .map(|pe| match pmi.get(KEY, &pe) {
                Ok(v) => v
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|c| f64::from_ne_bytes(*c))
                    .collect::<Vec<f64>>(),
                Err(_) => Vec::new(),
            })
            .collect::<Vec<_>>();
        let names = self.phases.iter().map(|(n, _)| *n).collect::<Vec<_>>();
        let tls = std::env::var("UCX_TLS").ok();
        let mut out = startup_config_line(
            num_pes,
            num_nodes,
            workers,
            warmup,
            self.epoch_start,
            tls.as_deref(),
        );
        out.push('\n');
        for st in phase_stats(&names, &per_pe) {
            out.push_str(&startup_phase_line(&st));
            out.push('\n');
        }
        // one write, so the lines stay together in a merged log
        use std::io::Write;
        let _ = std::io::stderr().write_all(out.as_bytes());
    }
}

#[lamellar_prof::prof]
impl UcxWorld {
    pub(crate) fn new() -> Self {
        // UCX-EP1: phase times for `LAMELLAR_UCX_STARTUP_TIMING=1` (a no-op otherwise)
        let mut clock = StartupClock::new(crate::env_var::ucx_startup_timing());
        let my_pmi = crate::pmi_session::get()
            .map_err(|e| {
                eprintln!("Error initializing PMI: {:?}", e);
                FabricError::InitError(1)
            })
            .unwrap();
        clock.mark("pmi_init");
        let context = Context::new(my_pmi.clone()).unwrap();
        // `config().threads`, not `env_var::threads()`: the fabric starts before the world builder decides the thread count
        // (`set_num_threads`, `LAMELLAR_THREADS=auto`), and the worker count must be identical on every PE, which a per-PE share
        // or a per-PE `set_num_threads` would not guarantee. Clamped to 4 by default, so only counts below 4 differ.
        let num_workers = config()
            .ucx_workers
            .unwrap_or_else(|| config().threads.clamp(1, DEFAULT_MAX_WORKERS))
            .clamp(1, MAX_SHARDS);
        let workers = (0..num_workers)
            .map(|_| context.create_worker().unwrap())
            .collect::<Vec<_>>();
        let worker = workers[0].clone();
        clock.mark("ucp_init");

        let all_addresses = Worker::exchange_addresses(&workers, my_pmi.clone()).unwrap();
        clock.mark("addr_exchange");
        // UCX-TLS1: a peer that no enabled transport can reach (e.g. `UCX_TLS=rc_verbs` alone) used to panic here with a bare
        // `Err(Unreachable)`; name the peer, the status and the UCX settings instead.
        let my_rank = my_pmi.rank();
        let mut shards = workers
            .iter()
            .zip(all_addresses.iter())
            .enumerate()
            .map(|(wi, (w, addrs))| Shard {
                worker: w.clone(),
                endpoints: addrs
                    .iter()
                    .enumerate()
                    .map(|(pe, a)| {
                        Endpoint::new(w.clone(), a).unwrap_or_else(|e| {
                            panic!(
                                "{}",
                                crate::lamellae::comm::ucx_setup::endpoint_error_message_from_env(
                                    "ucx",
                                    my_rank,
                                    pe,
                                    wi,
                                    &e,
                                    &format!("{e:?}"),
                                    e == error::Error::Unreachable,
                                )
                            )
                        })
                    })
                    .collect::<Vec<_>>(),
            })
            .collect::<Vec<_>>();
        drop(workers);
        clock.mark("ep_create");
        let shard0 = shards.remove(0);
        let endpoints = shard0.endpoints;
        Self::check_lanes(&my_pmi, &endpoints, clock.on);
        let extra_shards = Arc::new(shards);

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
            &extra_shards,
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
        clock.mark("key_exchange");

        // UCX-EP1: `LAMELLAR_UCX_WARMUP=0` skips both warm-ups (diagnostic: does UCX still need them?). The progressing
        // barrier below stays, so the next PMI fence cannot strand a peer's operation that needs this PE's progress.
        let warmup = crate::env_var::ucx_warmup_enabled();
        if warmup {
            Self::warmup_peer_puts(&worker, &extra_shards, &exchange_buffer, my_pe, num_pes);
        }
        clock.mark("warmup_put");
        if warmup {
            Self::warmup_peer_atomics(&worker, &extra_shards, &exchange_buffer, my_pe, num_pes);
        }
        clock.mark("warmup_amo");
        // With CPU-executed atomics the TARGET applies the warm-up atomics, so a PE that has finished its own and entered the
        // next blocking PMI fence can no longer serve a peer's atomic, and that peer spins in `warmup_flush_all` forever. Keep
        // progressing until every PE has finished its warm-up.
        //
        // UCX-RCV1: this used to run only when `ucx_atomic_domain()` was not `DeviceOnly`, but that domain (from
        // `UCX_ATOMIC_MODE`, `UCX_TLS` and the devices' `atomic_cap`) does not tell whether UCX found a transport for the
        // atomics. UCP's default atomic mode picks device atomics when a transport has them, and then enables only the
        // transports that support every operation of the requested features (AMO32 and AMO64: add, and, or, xor, swap,
        // cswap). `rc_verbs` offers only 64-bit add and cswap, so with `UCX_TLS=rc_verbs,ud_verbs` (with or without
        // self,sm) no transport qualifies ("no support for atomics" in UCX's debug log) and UCP emulates the atomics
        // with active messages (the `amo_am` lane in its info log), which only the target's progress completes. The
        // devices still said `DeviceOnly`, so start-up skipped this barrier and hung now and then: one PE spun in
        // `warmup_flush_all` while its peers sat in the next PMI fence. Running the barrier with progress always costs
        // one helper thread at start-up and is correct in every mode.
        Self::progress_through_barrier(&worker, &extra_shards, &my_pmi);
        clock.mark("warmup_barrier");

        let barrier_buffer = Self::initial_alloc(
            false,
            &context,
            &endpoints,
            &extra_shards,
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
        clock.mark("key_exchange2");

        let mut world = UcxWorld {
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
            extra_shards,
            mem_handles,
            remote_keys,
            ucc_context: None,
            ucc_world_team: None,
            ucc_sub_teams: Arc::new(Mutex::new(Vec::new())),
            exchange_buffer: Some(exchange_buffer),
            barrier: Some(Arc::new(Mutex::new(UcxBarrier::new(
                num_pes,
                my_pe,
                barrier_buffer,
            )))),
            ucc_world_buffer: None,
            teardown_done: AtomicBool::new(false),
        };
        my_pmi
            .barrier(false)
            .expect("Failed to perform barrier after initial allocations");
        clock.mark("pmi_barrier");

        let mut ucc_alloc = world
            .alloc(
                ucc::oob_buffer_bytes(config().ucc_oob_init_buffer_size, world.num_pes),
                8,
                AllocationType::Global,
            )
            .unwrap_or_else(|e| panic!("UCX start-up: could not allocate the UCC OOB buffer: {e}"));
        // UCC's OOB allgather puts data then a flag to the same peer and relies on their order,
        // so it must stay on a single endpoint.
        ucc_alloc.pinned = true;
        let alloc = Arc::new(ucc_alloc);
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
        clock.mark("ucc_setup");
        if clock.on {
            // one more barrier, so the slowest PE's arrival shows up as this phase on the others
            world.barrier();
            clock.mark("final_barrier");
            clock.report(&my_pmi, world.extra_shards.len() + 1, warmup);
        }
        world
    }

    /// UCX-EP2: reads the lanes UCX chose on worker 0 for one peer (on another node when there is one) and keeps the
    /// summary for error messages (`ucx_lane_summary`). PE 0 warns when RMA or atomics to a peer on another node are
    /// emulated with active messages, and prints the summary line when `timing` or `LAMELLAR_UCX_INFO` is on. It runs right after the endpoints
    /// are created: UCX selects an endpoint's lanes in `ucp_ep_create` from the peer's full worker address, and a start-up
    /// with AM-emulated RMA can hang later (in the UCC bootstrap), so the warning must come first.
    fn check_lanes(pmi: &Arc<dyn Pmi>, endpoints: &[Arc<Endpoint>], timing: bool) {
        use crate::lamellae::comm::ucx_setup::{
            lane_problems, lane_summary_line, lane_warning, parse_ep_lanes,
        };
        let my_pe = pmi.rank();
        let num_pes = endpoints.len();
        if num_pes < 2 {
            return;
        }
        let local = pmi.ranks_on_node(pmi.node());
        let others = (1..num_pes).map(|i| (my_pe + i) % num_pes);
        let (peer, remote) = match others.clone().find(|p| !local.contains(p)) {
            Some(p) => (p, true),
            None => (others.clone().next().unwrap_or(0), false),
        };
        let Some(text) = ep_print_info(&endpoints[peer]) else {
            return;
        };
        let lanes = parse_ep_lanes(&text);
        let summary = lane_summary_line(peer, remote, &lanes);
        let _ = UCX_LANE_SUMMARY.set(summary.clone());
        if my_pe != 0 {
            return;
        }
        if timing || crate::env_var::env_flag("LAMELLAR_UCX_INFO") {
            eprintln!("{summary}");
        }
        let problems = lane_problems(&lanes);
        if remote && !problems.is_empty() {
            let tls = std::env::var("UCX_TLS").ok();
            eprintln!(
                "{}",
                lane_warning(my_pe, peer, num_pes, &problems, &summary, tls.as_deref())
            );
        }
    }

    // Found this was necessary in the offchance that the first call to a intranode PE
    // happened simultaneously (in a MT environment) with other operations like progress or flush
    // if this becomes a bottleneck it may be sufficient to just do a put to each node instead of each PE, but for now we will do it to each PE to be safe
    // With K workers every shard is warmed separately (each has its own endpoints and lanes).
    fn warmup_flush_all(worker: &Arc<Worker>, extra: &Arc<Vec<Shard>>, shard: usize, my_pe: usize) {
        // Flush the shard being warmed while progressing EVERY shard: a peer that is still
        // warming shard j needs this PE to keep progressing shard j even after this PE has
        // moved on to a later shard.
        let target = if shard == 0 {
            worker
        } else {
            &extra[shard - 1].worker
        };
        let mut state = FlushState::default();
        loop {
            worker.try_progress(32);
            for s in extra.iter() {
                s.worker.try_progress(32);
            }
            match target.poll_wait_all(&mut state) {
                Poll::Ready(res) => {
                    if let Err(e) = res {
                        ucx_op_abort(my_pe, UcxOpError::worker_flush("warm-up flush", shard, e));
                    }
                    break;
                }
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn warmup_peer_puts(
        worker: &Arc<Worker>,
        extra: &Arc<Vec<Shard>>,
        buffer: &UcxAlloc,
        my_pe: usize,
        num_pes: usize,
    ) {
        // The point of this warm-up is to make UCX wire up the put lane to every peer before any concurrent progress / flush
        // can race with a lazy wire-up.  `put_inner_on` takes the same-node shortcut (a plain memory copy) when the buffer has
        // same-node bases, which would leave the lanes to same-node peers unwired; use a view of the buffer without them.
        #[cfg(feature = "enable-on-node-shmem")]
        let network_view = buffer.without_same_node();
        #[cfg(feature = "enable-on-node-shmem")]
        let buffer = &network_view;
        for shard in 0..=extra.len() {
            for pe in 0..num_pes {
                if pe == my_pe {
                    continue;
                }
                unsafe {
                    buffer.put_inner_on(
                        shard,
                        pe,
                        0,
                        std::slice::from_ref(&my_pe),
                        false,
                        false,
                        false,
                    );
                }
            }
            Self::warmup_flush_all(worker, extra, shard, my_pe);
        }
    }

    /// A PMI barrier that keeps this PE's workers progressing until it completes. The barrier blocks, so it runs on a helper thread
    /// while this one progresses every shard, as `warmup_flush_all` does: a peer's operation that needs this PE's progress (software
    /// atomics) can then complete while the peers are still arriving.
    fn progress_through_barrier(worker: &Arc<Worker>, extra: &Arc<Vec<Shard>>, pmi: &Arc<dyn Pmi>) {
        std::thread::scope(|scope| {
            let barrier = scope.spawn(|| pmi.barrier(false));
            while !barrier.is_finished() {
                worker.try_progress(32);
                for s in extra.iter() {
                    s.worker.try_progress(32);
                }
                std::thread::yield_now();
            }
            barrier
                .join()
                .expect("PMI barrier thread panicked")
                .expect("PMI barrier failed");
        });
    }

    // Mirrors warmup_peer_puts above, but for the AMO path: UCX wires up a lane the first
    // time it's actually used, independent of whether other lanes on the same endpoint are
    // already wired up. warmup_peer_puts only ever forces PUT (RMA) wireup, so the first real
    // atomic op on an endpoint -- e.g. AtomicArray's "Write" path firing a batch of concurrent
    // atomic_swap calls from many worker threads during wait_all -- was still that same unsafe
    // "first call raced with concurrent progress/flush" scenario, just for the AMO lane instead.
    fn warmup_peer_atomics(
        worker: &Arc<Worker>,
        extra: &Arc<Vec<Shard>>,
        buffer: &UcxAlloc,
        my_pe: usize,
        num_pes: usize,
    ) {
        for shard in 0..=extra.len() {
            for pe in 0..num_pes {
                if pe == my_pe {
                    continue;
                }
                let op = AtomicOp::Write(Box::pin(my_pe));
                buffer.inner_atomic_op_on::<usize>(shard, pe, 0, false, &op, false);
            }
            Self::warmup_flush_all(worker, extra, shard, my_pe);
        }
    }

    pub(crate) fn atomic_avail<T: 'static>(&self) -> bool {
        // 32- and 64-bit integers (UCP_FEATURE_AMO32/AMO64); 8- and 16-bit types and everything else are not.
        let id = std::any::TypeId::of::<T>();
        [
            std::any::TypeId::of::<u32>(),
            std::any::TypeId::of::<u64>(),
            std::any::TypeId::of::<i32>(),
            std::any::TypeId::of::<i64>(),
            std::any::TypeId::of::<usize>(),
            std::any::TypeId::of::<isize>(),
        ]
        .contains(&id)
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
        endpoints: &[Arc<Endpoint>],
        extra_shards: &Arc<Vec<Shard>>,
        worker: &Arc<Worker>,
        pmi: Arc<dyn Pmi>,
        num_pes: usize,
        my_pe: usize,
        #[cfg(feature = "enable-on-node-shmem")] same_node_pes: &Vec<bool>,
        #[cfg(feature = "enable-on-node-shmem")] disable_on_node_shmem: bool,
        #[cfg(feature = "enable-on-node-shmem")] job_id: usize,
        mem_handles: Arc<Mutex<Vec<UcxAlloc>>>,
        remote_keys: Arc<Mutex<Vec<(UcxAlloc, Vec<Option<RemoteAddressInfo>>)>>>,
    ) -> AllocResult<UcxAlloc> {
        let data_size = if exchange_buffer {
            //dummy allocation to get the size of the exchange buffer
            let mem_handle = MemoryHandleInner::alloc(context, 1024)
                .expect("UCX start-up: could not register the probe region");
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
        // start-up registrations: a failure here stops the job on that PE, as before (REG-ERR1 covers later ones)
        const STARTUP: &str = "UCX start-up: could not register the key-exchange or barrier buffer";
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let mem_handle = MemoryHandleInner::alloc(context, size).expect(STARTUP);
        #[cfg(feature = "enable-on-node-shmem")]
        let (mem_handle, mut same_node_bases, mut same_node_segments, token) =
            if disable_on_node_shmem {
                (
                    MemoryHandleInner::alloc(context, size * num_pes).expect(STARTUP),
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
                )
                .expect(STARTUP);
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
                )
                .expect(STARTUP);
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
        let (buffer_keys, tokens) = mem_handle
            .exchange_key_pmi(endpoints, extra_shards, &pmi, token)
            .unwrap();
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
            size,
            inner: mem_handle.clone(),
        };
        // SAFETY: `mem.addr..mem.addr + mem.size` is the segment registered just above and is live; byte writes need
        // no alignment, and no Rust reference into it exists yet. Zeroed through the pointer rather than a `&mut`
        // slice because peers already hold this segment's key.
        unsafe { std::ptr::write_bytes(mem.addr as *mut u8, 0, mem.size) };

        let alloc = UcxAlloc::new(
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
            endpoints.to_vec(),
            extra_shards.clone(),
            true, // exchange/barrier buffers are ordering-critical: pinned to shard 0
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

    /// Collectively register `len` bytes at `ptr` (owned by the caller, never freed here) and
    /// exchange the per-PE base addresses and rkeys. Every PE must call this in the same order;
    /// `ptr` may differ between PEs. Offsets into the returned allocation are relative to each PE's
    /// own `ptr`.
    ///
    /// The packed rkey of an external range must fit the slot size of the key-exchange buffer, which
    /// was sized at startup from the key of a `ucp_mem_map`-allocated region. Every PE computes the
    /// same key size for the same kind of memory, so all PEs take the error path together.
    pub(crate) fn register_external(&self, ptr: *mut u8, len: usize) -> AllocResult<UcxAlloc> {
        let mem_handle = if crate::lamellae::comm::fault::registration_fails(self.my_pe) {
            Err(AllocError::RegistrationFailed(
                "injected registration failure (test-fault-injection)".into(),
            ))
        } else {
            MemoryHandleInner::register_external(&self.context, ptr.cast::<std::ffi::c_void>(), len)
        };
        let exchange_buffer = self.exchange_buffer.as_ref().unwrap();
        let record = mem_handle
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|h| h.exchange_record(exchange_buffer, Some(0))); // external memory is not exported to same-node peers
        let exchanged = exchange_key_alloc(
            record.as_deref().ok(),
            &self.endpoints,
            &self.extra_shards,
            &self.barrier.as_ref().unwrap().lock().unwrap(),
            exchange_buffer,
        );
        let buffer_keys = self.agree(record.map(|_| ()), exchanged)?.0;
        let mem_handle = mem_handle.expect("a PE whose registration failed has returned above");

        let mem = MemoryHandle {
            addr: ptr as usize,
            size: len,
            inner: mem_handle.clone(),
        };
        let alloc = UcxAlloc::new(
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
            self.extra_shards.clone(),
            false,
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

    pub(crate) fn alloc(
        &self,
        data_size: usize,
        align: usize,
        alloc_type: AllocationType,
    ) -> AllocResult<UcxAlloc> {
        match alloc_type {
            AllocationType::Sub(pes) => self.sub_alloc(&pes, data_size, align),
            AllocationType::Global => self.full_alloc(data_size, align),
            _ => panic!("Unexpected allocation type: {:?}", alloc_type),
        }
    }

    /// `MemoryHandleInner::alloc` behind the test-only fault-injection hook (REG-ERR1).
    fn alloc_handle(&self, size: usize) -> AllocResult<Arc<MemoryHandleInner>> {
        if crate::lamellae::comm::fault::registration_fails(self.my_pe) {
            return Err(AllocError::RegistrationFailed(
                "injected registration failure (test-fault-injection)".into(),
            ));
        }
        MemoryHandleInner::alloc(&self.context, size)
    }

    /// `MemoryHandleInner::map_existing` behind the test-only fault-injection hook (REG-ERR1).
    #[cfg(feature = "enable-on-node-shmem")]
    fn map_handle(&self, addr: *mut c_void, size: usize) -> AllocResult<Arc<MemoryHandleInner>> {
        if crate::lamellae::comm::fault::registration_fails(self.my_pe) {
            return Err(AllocError::RegistrationFailed(
                "injected registration failure (test-fault-injection)".into(),
            ));
        }
        MemoryHandleInner::map_existing(&self.context, addr, size)
    }

    /// REG-ERR1: the outcome of a collective registration on this PE, from its own result (`local`) and the key
    /// exchange's. A PE that failed returns its own error; the others return `PeerRegistrationFailed` with the
    /// lowest failed PE. Either way every PE of the collective returns an error, and what it registered is released
    /// when the caller drops it.
    fn agree<K>(&self, local: AllocResult<()>, exchanged: Result<K, usize>) -> AllocResult<K> {
        match (local, exchanged) {
            (Err(e), _) => {
                tracing::warn!(target: "ucx", "PE {}: collective memory registration failed: {e}", self.my_pe);
                Err(e)
            }
            (Ok(()), Err(pe)) => Err(AllocError::PeerRegistrationFailed(pe)),
            (Ok(()), Ok(keys)) => Ok(keys),
        }
    }

    pub(crate) fn full_alloc(&self, data_size: usize, align: usize) -> AllocResult<UcxAlloc> {
        //add space for ref count and padding to align it
        let (padding, size, _align) = calc_alloc_padding_size_align(data_size, align);
        // REG-ERR1: a failed registration is not returned here: this PE still takes part in the key exchange (with the
        // failed-entry marker), so that every PE returns the error together
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let mem_handle = self.alloc_handle(size);

        #[cfg(feature = "enable-on-node-shmem")]
        let (mem_handle, mut same_node_bases, mut same_node_segments, token) =
            if self.disable_on_node_shmem {
                (
                    self.alloc_handle(size),
                    vec![None; self.num_pes],
                    vec![None; self.num_pes],
                    0u64,
                )
            } else if use_xpmem() {
                // owner: ordinary anonymous memory exported with xpmem_make BEFORE the exchange; peers attach after it
                let (local_segment, token) = create_xpmem_segment(size);
                let mem_handle = self.map_handle(local_segment.base_ptr().cast::<c_void>(), size);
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
                let mem_handle = self.map_handle(local_segment.base_ptr().cast::<c_void>(), size);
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
        let exchange_buffer = self.exchange_buffer.as_ref().unwrap();
        let record = mem_handle
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|h| h.exchange_record(exchange_buffer, Some(token)));
        let exchanged = exchange_key_alloc(
            record.as_deref().ok(),
            &self.endpoints,
            &self.extra_shards,
            &self.barrier.as_ref().unwrap().lock().unwrap(),
            exchange_buffer,
        );
        // every same-node PE attached this PE's segment before it entered the exchange: drop the name now, so a job that
        // is killed later leaves nothing in /dev/shm (a no-op for xpmem, which has no name). Done on the failure path
        // too, before the segments are dropped.
        #[cfg(feature = "enable-on-node-shmem")]
        if let Some(segment) = same_node_segments[self.my_pe].as_ref() {
            segment.unlink_name();
        }
        let (buffer_keys, tokens) = match self.agree(record.map(|_| ()), exchanged) {
            Ok(keys) => keys,
            Err(e) => {
                // deregister before the segments it was mapped over are unmapped (when they drop on return)
                drop(mem_handle);
                return Err(e);
            }
        };
        let mem_handle = mem_handle.expect("a PE whose registration failed has returned above");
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
        #[cfg(not(feature = "enable-on-node-shmem"))]
        let _ = tokens;

        let mem = MemoryHandle {
            addr: mem_handle.addr,
            size,
            inner: mem_handle.clone(),
        };

        let alloc = UcxAlloc::new(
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
            self.extra_shards.clone(),
            false,
            buffer_keys.clone(),
            self.mem_handles.clone(),
            self.remote_keys.clone(),
            self.ucc_world_team.as_ref().map(Arc::downgrade),
            None,
        )
        .expect("UcxAlloc::new failed");
        self.mem_handles.lock().unwrap().push(alloc.clone());
        self.remote_keys
            .lock()
            .unwrap()
            .push((alloc.clone(), buffer_keys));
        Ok(alloc)
    }

    pub(crate) fn sub_alloc(
        &self,
        pes: &[usize],
        data_size: usize,
        align: usize,
    ) -> AllocResult<UcxAlloc> {
        //add space for ref count and padding to align it
        let (padding, size, _align) = calc_alloc_padding_size_align(data_size, align);
        // REG-ERR1: on failure this PE still takes part in the exchange, with the failed-entry marker
        let mem_handle = self.alloc_handle(size);
        let exchange_buffer = self.exchange_buffer.as_ref().unwrap();
        let record = mem_handle
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|h| h.exchange_record(exchange_buffer, None));
        let exchanged = exchange_key_sub_alloc(
            record.as_deref().ok(),
            &self.endpoints,
            &self.extra_shards,
            pes,
            &self.barrier.as_ref().unwrap().lock().unwrap(),
            exchange_buffer,
        );
        let buffer_keys_map = self.agree(record.map(|_| ()), exchanged)?;
        let mem_handle = mem_handle.expect("a PE whose registration failed has returned above");

        let mem = MemoryHandle {
            addr: mem_handle.addr,
            size,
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
        let alloc = UcxAlloc::new(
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
            self.extra_shards.clone(),
            false,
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
        .expect("UcxAlloc::new failed");
        self.mem_handles.lock().unwrap().push(alloc.clone());
        self.remote_keys
            .lock()
            .unwrap()
            .push((alloc.clone(), buffer_keys_map));
        Ok(alloc)
    }

    /// Wait until this PE's outstanding one-sided operations on every worker have completed. With several workers every
    /// worker is progressed while any flush is pending, as `UcxAlloc::wait_rma` does (UCX-HARD2, review F7): waiting on
    /// the workers one after another left the others unprogressed meanwhile.
    pub(crate) fn wait_all(&self) {
        wait_all_workers(self.my_pe, &self.worker, &self.extra_shards, "wait_all");
    }

    pub(crate) fn progress(&self) {
        // D5: single-shot, no retry loop needed since this caller doesn't block.
        self.worker.try_progress(32);
        for shard in self.extra_shards.iter() {
            shard.worker.try_progress(32);
        }

        // Only progress the UCC context when a collective is actually in
        // flight (D7/U8): otherwise every progress() call pays a UCC
        // progress cost for nothing. Safe because req_pending/req_completed
        // are only ever equal when there is truly no outstanding request,
        // matching the same check used by wait_ucc_all/wait_ucc above.
        if let Some(ucc_team) = &self.ucc_world_team {
            let pending = ucc_team.req_pending.load(Ordering::SeqCst);
            let completed = ucc_team.req_completed.load(Ordering::SeqCst);
            if pending != completed {
                ucc_team
                    .context
                    .progress()
                    .expect("Failed to progress UCC context");
            }
        }
    }

    /// The world barrier (UcxComm::barrier, team destroy, world drop). A PMI barrier blocks this thread, so it runs through
    /// `progress_through_barrier`: this PE keeps progressing every worker until the barrier completes (UCX-TEARDOWN2). With
    /// AM-emulated RMA (UD between nodes, e.g. RC+UD above RC's endpoint cap) a peer's put or flush completes only when this
    /// PE runs the AM handler and returns UD's acknowledgements; a bare PMI fence here left peers that were still flushing
    /// (`LamellarTeamRT::destroy` / `put_dropped`) waiting forever while this PE waited for them in the fence.
    pub(crate) fn barrier(&self) {
        Self::progress_through_barrier(&self.worker, &self.extra_shards, &self.pmi);
    }

    /// Same as `barrier` (kept as a separate name for the teardown call sites). Every PMI barrier that can follow one-sided
    /// traffic must progress the workers while it waits; see `barrier`.
    pub(crate) fn pmi_barrier(&self) {
        Self::progress_through_barrier(&self.worker, &self.extra_shards, &self.pmi);
    }

    pub(crate) fn local_addr(&self, remote_pe: usize, remote_addr: usize) -> Option<usize> {
        let allocs = self.remote_keys.lock().unwrap();
        for (alloc, remote_addrs) in allocs.iter() {
            if let Some(remote_info) = remote_addrs.get(remote_pe).and_then(|o| o.as_ref()) {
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
            if let Some(remote_info) = remote_addrs.get(remote_pe).and_then(|o| o.as_ref()) {
                let remote_pe_addr = remote_info.addr;
                if remote_pe_addr <= remote_addr
                    && remote_addr + num_bytes <= remote_pe_addr + alloc.data_num_bytes
                {
                    let offset = remote_addr - remote_pe_addr;
                    return OneSidedUcxAlloc {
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
            if let Some(remote_info) = remote_addrs.get(remote_pe).and_then(|o| o.as_ref()) {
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
                if let Some(remote_info) = remote_addrs.get(pe).and_then(|o| o.as_ref()) {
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
    ) -> Result<UcxAlloc, String> {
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
            for remote_info in rkeys.iter().flatten() {
                let ref_cnt = Arc::strong_count(&remote_info.rkeys);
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
    same_node_pes: &[bool],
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

impl UcxWorld {
    /// Explicit, idempotent teardown -- called directly from UcxComm::drop
    /// on its own (known-good) thread rather than left to fire implicitly
    /// whenever the last Arc<UcxWorld> clone happens to drop. PMI barrier
    /// calls are not safe from an arbitrary OS thread; see
    /// libfabric_lamellae for the confirmed hang this caused there.
    /// Drop::drop below calls this too as a fallback.
    ///
    /// Takes `&mut self`: the `ucc_*`/`exchange_buffer`/`barrier` fields are
    /// plain `Option<T>` (no interior mutability), so the caller must obtain
    /// exclusive access via `Arc::get_mut` (comm.rs spin-waits for
    /// `strong_count == 1` before calling this, same as `Drop::drop` itself
    /// naturally gets once the last `Arc<UcxWorld>` clone is gone).
    pub(crate) fn final_teardown(&mut self) {
        if self.teardown_done.swap(true, Ordering::SeqCst) {
            return;
        }
        trace!(target: "drop", "begin drop UcxWorld");
        debug!("dropping ucx world");
        let t_teardown = std::time::Instant::now();
        self.pmi_barrier();

        // xpmem teardown, two phases.  xpmem_remove (the owner's drop) is synchronous in the kernel: it clears the PTEs of
        // EVERY attachment of the segment, taking each attached process' mmap lock and unpinning every faulted page, and
        // process exit does the same (xpmem_teardown).  Detach all peer attachments first, on every PE, and only then let
        // any owner remove/unmap, so the removes find nothing attached.  The barrier is taken whenever the build has xpmem
        // (compile time + global config), whatever each node's backing turned out to be, so all PEs agree on it.
        // (It runs after the UCC/exchange/barrier teardown below, which still do same-node stores into the peers.)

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
        #[cfg(feature = "enable-xpmem")]
        if !self.disable_on_node_shmem {
            for alloc in self.mem_handles.lock().unwrap().iter() {
                alloc.release_xpmem_peers();
            }
            self.pmi_barrier();
        }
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
        debug!(
            target: "ucx_amo",
            "pe {}: {} unmanaged atomics were still in flight when their call returned",
            self.my_pe,
            endpoint::unmanaged_amo_pending()
        );
        self.close_endpoints();
        debug!(
            target: "drop",
            "pe {}: ucx final_teardown {:.3} s",
            self.my_pe,
            t_teardown.elapsed().as_secs_f64()
        );
        debug!("dropped ucx world");
        trace!(target: "drop", "end drop UcxWorld");
    }
}

impl UcxWorld {
    /// Closes every endpoint of every shard at once (review F8), after the last barrier of `final_teardown`: all closes
    /// are issued without waiting, then every worker is progressed until all of them have completed. The closes are
    /// FLUSH mode, as the one-at-a-time closes in `Endpoint::drop` were; only the serial waits go. A final barrier,
    /// taken while this PE keeps progressing, keeps any PE from destroying its workers while a peer's close may still
    /// need them.
    fn close_endpoints(&self) {
        let t = std::time::Instant::now();
        let shards = std::iter::once((&self.worker, &self.endpoints))
            .chain(self.extra_shards.iter().map(|s| (&s.worker, &s.endpoints)));
        let mut pending: Vec<(&Arc<Worker>, lamellar_ucx_sys::ucs_status_ptr_t)> = Vec::new();
        let mut closed = 0usize;
        for (worker, endpoints) in shards {
            for ep in endpoints.iter() {
                // SAFETY: the last PMI barrier of `final_teardown` has passed, every allocation has been cleared, and
                // nothing issues operations after teardown; each endpoint is closed only here (the Vecs are distinct).
                match unsafe { ep.start_close() } {
                    Ok(Some(request)) => pending.push((worker, request)),
                    Ok(None) => {}
                    Err(e) => debug!("pe {}: closing an endpoint failed: {:?}", self.my_pe, e),
                }
                closed += 1;
            }
        }
        let waited = pending.len();
        while !pending.is_empty() {
            self.worker.progress_blocking(32);
            for s in self.extra_shards.iter() {
                s.worker.progress_blocking(32);
            }
            pending.retain(|&(_, request)| {
                // SAFETY: `request` is a live close request (a real pointer) not yet freed: it is freed exactly once,
                // here, when it is no longer in progress, and then dropped from `pending`.
                let status = unsafe { lamellar_ucx_sys::ucp_request_check_status(request.cast()) };
                if status == lamellar_ucx_sys::ucs_status_t::UCS_INPROGRESS {
                    return true;
                }
                if status != lamellar_ucx_sys::ucs_status_t::UCS_OK {
                    debug!(
                        "pe {}: an endpoint close completed with {:?}",
                        self.my_pe, status
                    );
                }
                // SAFETY: as above; the request has completed.
                unsafe { lamellar_ucx_sys::ucp_request_free(request.cast()) };
                false
            });
        }
        let closes_s = t.elapsed().as_secs_f64();
        Self::progress_through_barrier(&self.worker, &self.extra_shards, &self.pmi);
        debug!(
            target: "drop",
            "pe {}: closed {closed} endpoints ({waited} not inline) in {closes_s:.3} s, then barrier, {:.3} s in all",
            self.my_pe,
            t.elapsed().as_secs_f64()
        );
    }
}

impl Drop for UcxWorld {
    fn drop(&mut self) {
        self.final_teardown();
    }
}

#[derive(Clone)]
enum AllocTable {
    Fabric(
        Arc<Mutex<Vec<UcxAlloc>>>,
        Arc<Mutex<Vec<(UcxAlloc, Vec<Option<RemoteAddressInfo>>)>>>,
    ),
    Runtime(
        BTreeAlloc,
        usize,
        Arc<Mutex<Vec<UcxAlloc>>>,
        Arc<Mutex<Vec<(UcxAlloc, Vec<Option<RemoteAddressInfo>>)>>>,
    ), //the usize is the offset of the rt_alloc so that we can free it properly if a sub_alloc is the last reference
}

/// The worker flushes of one [`UcxAlloc::poll_wait_rma`] wait. Owns the flush requests it holds: a future dropped while
/// a flush is pending releases it here (review F9). Not `Clone`: a copy of a pending request would be freed twice.
#[derive(Debug, Default)]
pub(crate) struct AllocFlushState {
    worker: FlushState,
    /// Flush state for shards 1..K. Starts empty (no allocation) and is sized on first use, so a
    /// single-worker run pays nothing per future for the sharding support.
    extra: Vec<FlushState>,
}

impl Drop for AllocFlushState {
    fn drop(&mut self) {
        // `Worker::poll_wait_all` frees a request when it sees it complete and moves the state on to `Done`, so only a
        // flush still pending here (the waiting future was dropped) is left to release. `ucp_request_free` on a request
        // that is still in progress is allowed in UCX 1.20: the flush keeps running inside UCX and its request is
        // returned to the worker's pool when it completes; no callback was set for it. (`ucp_request_cancel` applies to
        // tag and stream receives only.)
        for state in std::iter::once(&mut self.worker).chain(self.extra.iter_mut()) {
            if let FlushState::Pending(request) = std::mem::take(state) {
                // SAFETY: `request` is a live UCX flush request (a real pointer, `UCS_PTR_IS_PTR`) that nothing else
                // frees: `poll_wait_all` replaces `Pending` once it has freed it, and `take` above leaves `NotIssued`.
                unsafe { lamellar_ucx_sys::ucp_request_free(request.cast()) };
            }
        }
    }
}

/// Poll the flushes of every worker (the shard-0 worker and `extra`) once, issuing any not yet issued. Every shard is
/// polled even when an earlier one is pending, so all K flushes make progress together instead of one after another.
fn poll_flush_workers(
    worker: &Worker,
    extra: &[Shard],
    state: &mut AllocFlushState,
) -> Poll<Result<(), error::Error>> {
    let mut pending = false;
    if state.extra.len() != extra.len() {
        state.extra.resize(extra.len(), FlushState::default());
    }
    match worker.poll_wait_all(&mut state.worker) {
        Poll::Pending => pending = true,
        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
        Poll::Ready(Ok(())) => {}
    }
    for (i, s) in extra.iter().enumerate() {
        match s.worker.poll_wait_all(&mut state.extra[i]) {
            Poll::Pending => pending = true,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {}
        }
    }
    if pending {
        return Poll::Pending;
    }
    Poll::Ready(Ok(()))
}

/// Blocking flush of every worker: `UcxAlloc::wait_rma` and `UcxWorld::wait_all`. With one worker this is
/// `Worker::wait_all`. With several, all K flushes are issued first and every worker is progressed while any of them is
/// pending (review F7, UCX-HARD2). Waiting on the workers one after another left the others unprogressed meanwhile, so
/// peers whose AM-emulated operations target those workers (UD between nodes) waited for this PE's turn to reach them.
/// A failed flush ends the process with one clear message naming `op` (UCX-ERR1 / review F4).
fn wait_all_workers(my_pe: usize, worker: &Worker, extra: &[Shard], op: &'static str) {
    if extra.is_empty() {
        if let Err(e) = worker.wait_all() {
            ucx_op_abort(my_pe, UcxOpError::worker_flush(op, 0, e));
        }
        return;
    }
    let mut state = AllocFlushState::default();
    let mut first = true;
    loop {
        match poll_flush_workers(worker, extra, &mut state) {
            Poll::Ready(res) => {
                if let Err(e) = res {
                    // `poll_flush_workers` does not say which worker's flush failed
                    ucx_op_abort(my_pe, UcxOpError::flush(op, None, e));
                }
                if first {
                    // Every flush completed inline, which progresses nothing (see `Worker::wait_all`, review F1).
                    worker.progress();
                    for s in extra.iter() {
                        s.worker.progress();
                    }
                }
                return;
            }
            Poll::Pending => {
                // A blocking wait: the fair blocking progress lock on every worker, not only the try-lock passes
                // `poll_flush_workers` makes (see `Worker::progress_blocking`).
                worker.progress_blocking(32);
                for s in extra.iter() {
                    s.worker.progress_blocking(32);
                }
            }
        }
        first = false;
    }
}

pub(crate) struct UcxAlloc {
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
    // Flat table indexed by (global) PE id instead of a HashMap: PE ids are dense
    // 0..num_pes, so this avoids a hash per RDMA/atomic op on the hot path (D6/U5).
    //
    // Declared, and so dropped, before `context`, `worker` and `endpoints`: `ucp_rkey_destroy` returns each rkey to the
    // memory pool of the worker it was unpacked on, so when a handle is the last owner of both, its rkeys must be
    // released first (UCX-LFBW-TD1).
    remote_keys: Arc<Vec<Option<RemoteAddressInfo>>>,
    context: Arc<Context>,
    worker: Arc<Worker>,
    endpoints: Arc<Vec<Arc<Endpoint>>>,
    /// Shards 1..K (empty with one worker). Data-path ops choose a shard per thread.
    extra_shards: Arc<Vec<Shard>>,
    /// Ordering-critical allocs (barrier, key exchange, UCC OOB) always use shard 0.
    pub(crate) pinned: bool,
    /// Added to every `remote_keys[pe].addr`.  A sub-allocation shares its parent's key table and records its offset into the
    /// parent here, instead of copying the table with every address shifted.  That copy (a `Vec` of `num_pes` entries, one
    /// reference count cloned per peer, all freed again on drop) was made for EVERY runtime allocation, that is on every message,
    /// so it was a cost per message that grew with the number of PEs.
    key_offset: usize,
    /// The same for `same_node_bases`.
    #[cfg(feature = "enable-on-node-shmem")]
    node_base_offset: usize,
    alloc_table: AllocTable,
    /// Weak: the world owns the team (`ucc_world_team`, `ucc_sub_teams`), so a handle that outlives the world cannot keep
    /// the UCC team and context alive past the UCX teardown (UCX-LFBW-TD1). See [`Self::ucc`].
    ucc_team: Option<Weak<UccTeam>>,
    /// The world's registry, for a sub-allocation's own team (`None` for the world team): the last handle removes the team
    /// from it, so the team is destroyed when the allocation is freed, as before the registry existed.
    ucc_sub_teams: Option<UccSubTeams>,
}

#[lamellar_prof::prof]
impl Clone for UcxAlloc {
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
            extra_shards: self.extra_shards.clone(),
            pinned: self.pinned,
            remote_keys: self.remote_keys.clone(),
            key_offset: self.key_offset,
            #[cfg(feature = "enable-on-node-shmem")]
            node_base_offset: self.node_base_offset,
            alloc_table: self.alloc_table.clone(),
            ucc_team: self.ucc_team.clone(),
            ucc_sub_teams: self.ucc_sub_teams.clone(),
        }
    }
}

impl From<UcxAlloc> for CommAlloc {
    fn from(alloc: UcxAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::UcxAlloc(alloc)),
            // alloc_type: CommAllocType::Fabric,
        }
    }
}

impl std::fmt::Debug for UcxAlloc {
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

        let mut temp = f.debug_struct("UcxAlloc");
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
impl UcxAlloc {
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
        extra_shards: Arc<Vec<Shard>>,
        pinned: bool,
        my_remote_keys: Vec<Option<RemoteAddressInfo>>,
        mem_handles: Arc<Mutex<Vec<UcxAlloc>>>,
        remote_keys: Arc<Mutex<Vec<(UcxAlloc, Vec<Option<RemoteAddressInfo>>)>>>,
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
            extra_shards,
            pinned,
            remote_keys: Arc::new(my_remote_keys),
            key_offset: 0,
            #[cfg(feature = "enable-on-node-shmem")]
            node_base_offset: 0,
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
        self.mem.addr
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
    /// The world PEs the allocation spans, in order: those with a remote key (a sub-team's allocation only has its own
    /// members') and the local PE, which is handled without one.
    pub(crate) fn all_pes(&self) -> Vec<usize> {
        (0..self.remote_keys.len().max(self.my_pe + 1))
            .filter(|&pe| pe == self.my_pe || self.remote_keys.get(pe).is_some_and(|k| k.is_some()))
            .collect()
    }
    pub(crate) fn num_bytes(&self) -> usize {
        self.data_num_bytes
    }
    /// Detach and release this PE's xpmem attachments to the other PEs' segments of this allocation (teardown phase one).
    #[cfg(feature = "enable-xpmem")]
    pub(crate) fn release_xpmem_peers(&self) {
        for (pe, seg) in self.same_node_segments.iter().enumerate() {
            if pe != self.my_pe {
                if let Some(seg) = seg {
                    seg.release_peer();
                }
            }
        }
    }
    /// True when an operation on `pe` completes synchronously, with no UCX request: the local PE, or (with the same-node fast path)
    /// a peer whose segment is attached, where puts and gets are plain memory copies.  The futures for such operations must not wait
    /// with a worker flush: that is a flush of EVERY endpoint of the worker, issued once per operation.
    #[inline]
    pub(crate) fn direct_op(&self, pe: usize) -> bool {
        #[cfg(feature = "enable-on-node-shmem")]
        if self.same_node_bases.get(pe).is_some_and(|b| b.is_some()) {
            return true;
        }
        pe == self.my_pe
    }

    /// A handle to the same allocation that has no same-node shortcut: every operation on it goes through UCX.
    #[cfg(feature = "enable-on-node-shmem")]
    fn without_same_node(&self) -> Self {
        let mut view = self.clone();
        view.same_node_bases = Arc::new(vec![None; self.num_pes]);
        view
    }
    #[cfg(feature = "enable-on-node-shmem")]
    pub(crate) fn same_node_addr(&self, pe: usize, offset_bytes: usize) -> Option<CommAllocAddr> {
        self.same_node_bases.get(pe).and_then(|base| {
            base.map(|addr| CommAllocAddr(addr + self.node_base_offset + offset_bytes))
        })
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
    pub(crate) fn sub_alloc(&self, offset: usize, size: usize) -> AllocResult<Self> {
        if offset + size > self.num_bytes() {
            return Err(AllocError::InvalidSubAlloc(offset, size));
        }
        self.increment_fabric_ref_count();
        if let AllocTable::Runtime(_, _, _, _) = &self.alloc_table {
            self.increment_rt_ref_count();
        }
        let alloc = UcxAlloc {
            mem: self.mem.sub_alloc(offset, size),
            data_num_bytes: size,
            my_pe: self.my_pe,
            num_pes: self.num_pes,
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_pes: self.same_node_pes.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_bases: self.same_node_bases.clone(),
            #[cfg(feature = "enable-on-node-shmem")]
            same_node_segments: self.same_node_segments.clone(),
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: self.rt_ref_cnt_offset, //keep the same ref count offset as the parent allocation if this is actually a rt alloc, it will be updated when converted to a rt_alloc
            context: self.context.clone(),
            worker: self.worker.clone(),
            endpoints: self.endpoints.clone(),
            extra_shards: self.extra_shards.clone(),
            pinned: self.pinned,
            remote_keys: self.remote_keys.clone(),
            key_offset: self.key_offset + offset,
            #[cfg(feature = "enable-on-node-shmem")]
            node_base_offset: self.node_base_offset + offset,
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

        let alloc = UcxAlloc {
            mem,
            data_num_bytes: data_bytes,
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
            extra_shards: self.extra_shards.clone(),
            pinned: self.pinned,
            remote_keys: self.remote_keys.clone(),
            key_offset: self.key_offset + offset,
            #[cfg(feature = "enable-on-node-shmem")]
            node_base_offset: self.node_base_offset + offset,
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
            extra_shards: self.extra_shards.clone(),
            pinned: self.pinned,
            remote_keys: self.remote_keys.clone(),
            key_offset: self.key_offset,
            #[cfg(feature = "enable-on-node-shmem")]
            node_base_offset: self.node_base_offset,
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

    /// Shard used for data-path ops to `pe`.
    ///
    /// Chosen by TARGET PE, not by issuing thread: the runtime's protocols (the command
    /// queue's per-peer header/ack slots, flag-after-data patterns) repeatedly write the
    /// same remote address from arbitrary threads and rely on those writes arriving in
    /// order. One endpoint per peer gives exactly that (RC delivery order), identical to a
    /// single worker, while traffic to different peers still spreads across workers.
    #[inline]
    fn shard_idx(&self, pe: usize) -> usize {
        let n = self.extra_shards.len();
        if n == 0 || self.pinned {
            0
        } else {
            pe_shard(pe, n + 1)
        }
    }

    /// Like `shard_idx`, but in the thread-sharded modes ("bulk" = gets and puts, "bulkget",
    /// "bulkput") transfers of at least `<bytes>` are sharded by issuing thread
    /// instead of target PE. Large transfers are where one peer's traffic can usefully spread
    /// over several workers; the small writes that runtime protocols order (headers, acks,
    /// flags) stay on the per-peer endpoint.
    #[inline]
    fn shard_idx_sized(&self, pe: usize, bytes: usize, is_get: bool) -> usize {
        let n = self.extra_shards.len();
        if n == 0 || self.pinned {
            return 0;
        }
        // (shard gets by thread, shard puts by thread, size threshold)
        static CFG: std::sync::OnceLock<(bool, bool, usize)> = std::sync::OnceLock::new();
        let (gets, puts, thresh) = *CFG.get_or_init(|| {
            // `LAMELLAR_UCX_SHARD_MODE=<mode>[:<bytes>]`
            let spec = config().ucx_shard_mode.as_str();
            let (mode, bytes) = spec.split_once(':').unwrap_or((spec, "0"));
            let bytes = bytes.trim().parse::<usize>().unwrap_or_else(|_| {
                panic!("LAMELLAR_UCX_SHARD_MODE must be <mode>[:<bytes>], got {spec:?}")
            });
            (
                mode == "bulk" || mode == "bulkget",
                mode == "bulk" || mode == "bulkput",
                bytes,
            )
        });
        if bytes >= thresh && ((is_get && gets) || (!is_get && puts)) {
            crate::LAMELLAR_THREAD_ID.with(|id| *id) % (n + 1)
        } else {
            pe_shard(pe, n + 1)
        }
    }

    #[inline]
    fn ep(&self, shard: usize, pe: usize) -> &Arc<Endpoint> {
        if shard == 0 {
            &self.endpoints[pe]
        } else {
            &self.extra_shards[shard - 1].endpoints[pe]
        }
    }

    /// Progress every shard's worker (raw, unguarded), for spin loops that must keep all
    /// of this PE's workers serviceable for peers.
    pub(crate) fn progress_all(&self) {
        self.worker.progress();
        for s in self.extra_shards.iter() {
            s.worker.progress();
        }
    }

    pub(crate) unsafe fn put_inner<T: Copy>(
        &self,
        pe: usize,
        offset: usize, //with respect to T
        src_addr: &[T],
        blocking: bool,
        managed: bool,
    ) -> Option<UcxRequest> {
        // SAFETY: put_inner_on's contract (src_addr valid until the put completes) is inherited from put_inner's own contract; src_addr is passed through unchanged.
        unsafe {
            self.put_inner_on(
                self.shard_idx_sized(pe, src_addr.len() * std::mem::size_of::<T>(), false),
                pe,
                offset,
                src_addr,
                blocking,
                managed,
                false,
            )
        }
    }

    /// Unmanaged put whose source may be registered memory. A put of at least
    /// [`endpoint::UNMANAGED_NOWAIT_MIN_BYTES`] from a registered source returns without waiting for local
    /// completion: the source must then stay valid until the next `wait_all`, which drains the put.
    pub(crate) unsafe fn put_inner_unmanaged<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        src_addr: &[T],
        registered: bool,
    ) -> Option<UcxRequest> {
        let bytes = std::mem::size_of_val(src_addr);
        let nowait = registered && bytes >= endpoint::UNMANAGED_NOWAIT_MIN_BYTES;
        // SAFETY: put_inner_on's contract (src_addr valid until the put completes) is inherited from this fn's contract; src_addr is passed through unchanged.
        unsafe {
            self.put_inner_on(
                self.shard_idx_sized(pe, bytes, false),
                pe,
                offset,
                src_addr,
                false,
                false,
                nowait,
            )
        }
    }

    pub(crate) unsafe fn put_inner_on<T: Copy>(
        &self,
        shard: usize,
        pe: usize,
        offset: usize, //with respect to T
        src_addr: &[T],
        blocking: bool,
        managed: bool,
        nowait: bool,
    ) -> Option<UcxRequest> {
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
            // SAFETY: local put: the assert above bounds offset + len*size_of::<T>() by num_bytes(), so the destination lies in this PE's allocation; src_addr is a live slice.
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
        let (remote_addr, rkey) = if let Some(remote_info) =
            self.remote_keys.get(pe).and_then(|o| o.as_ref())
        {
            trace!(target: "ucx", "Found remote key for pe {}: addr {:x} rkey {:?}", pe, remote_info.addr, remote_info.rkeys[0]);
            (
                remote_info.addr + self.key_offset,
                remote_info.rkey_for(shard),
            )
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
        if nowait {
            self.ep(shard, pe).put_nowait(
                src_addr.as_ptr().cast(),
                src_addr.len() * std::mem::size_of::<T>(),
                remote_addr + offset,
                rkey,
            );
            return None;
        }
        let req = self.ep(shard, pe).put(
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

    /// The part of a get that doesn't depend on how its completion is tracked: picks the shard,
    /// bounds-checks, satisfies local and same-node targets with a copy, and otherwise returns the
    /// shard, remote address and rkey for the remote get. `None` means the get is already done.
    unsafe fn prepare_get<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        dst_addr: &mut [T],
    ) -> Option<(usize, usize, &RKey)> {
        let shard = self.shard_idx_sized(pe, std::mem::size_of_val(dst_addr), true);
        let offset = offset * std::mem::size_of::<T>();
        trace!(target: "ucx",
            "get_inner pe {} offset {} dst_addr len {} * size_of T {} total bytes {}, alloc local size {}",
            pe,
            offset,
            dst_addr.len(),
            std::mem::size_of::<T>(),
            std::mem::size_of_val(dst_addr),
            self.num_bytes(),
        );
        assert!(offset + std::mem::size_of_val(dst_addr) <= self.num_bytes());
        if pe == self.my_pe {
            // SAFETY: local get: the assert above bounds offset + len*size_of::<T>() by num_bytes(), so the source lies in this PE's allocation; dst_addr is a live exclusive slice.
            unsafe {
                std::ptr::copy(
                    (self.start() + offset) as *const u8,
                    dst_addr.as_mut_ptr().cast::<u8>(),
                    std::mem::size_of_val(dst_addr),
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
                    std::mem::size_of_val(dst_addr),
                );
            }
            return None;
        }
        let (remote_addr, rkey) =
            if let Some(remote_info) = self.remote_keys.get(pe).and_then(|o| o.as_ref()) {
                (
                    remote_info.addr + self.key_offset,
                    remote_info.rkey_for(shard),
                )
            } else {
                panic!("inner_get missing remote key for pe {}", pe);
            };
        Some((shard, remote_addr + offset, rkey))
    }

    pub(crate) unsafe fn inner_get<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        blocking: bool,
        dst_addr: &mut [T],
    ) -> Option<UcxRequest> {
        // SAFETY: prepare_get's contract is inherited from inner_get's own contract (pe/offset/dst_addr describe a transfer within the allocation); arguments are passed through unchanged.
        let (shard, remote_addr, rkey) = unsafe { self.prepare_get(pe, offset, dst_addr) }?;
        let req = self.ep(shard, pe).get(
            dst_addr.as_mut_ptr() as _,
            dst_addr.len() * std::mem::size_of::<T>(),
            remote_addr,
            rkey,
        );
        if blocking {
            if let Err(e) = req.wait() {
                ucx_op_abort(self.my_pe, UcxOpError::request("blocking get", Some(pe), e));
            }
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
    ) -> Option<(Option<UcxRequest>, Option<StagedGet<T>>)> {
        let bytes = dst_addr.len() * std::mem::size_of::<T>();
        let pool = self.context.staging();
        if dst_registered || !pool.wants(bytes) {
            // SAFETY: inner_get's contract (dst_addr valid until the get completes) is inherited from this fn's contract; arguments are passed through unchanged.
            return Some((
                unsafe { self.inner_get(pe, offset, blocking, dst_addr) },
                None,
            ));
        }
        // A local or same-node get is a plain copy and needs no staging.
        // SAFETY: prepare_get's contract is inherited from this fn's contract; arguments are passed through unchanged.
        let prepared = unsafe { self.prepare_get(pe, offset, dst_addr) };
        let Some((shard, remote_addr, rkey)) = prepared else {
            return Some((None, None));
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
                let req =
                    self.ep(shard, pe)
                        .get_with_memh(staging.ptr(), bytes, remote_addr, rkey, memh);
                let staged = StagedGet::new(staging, dst_addr.as_mut_ptr(), dst_addr.len());
                if blocking {
                    if let Err(e) = req.wait() {
                        ucx_op_abort(self.my_pe, UcxOpError::request("blocking get", Some(pe), e));
                    }
                    staged.finish();
                    Some((None, None))
                } else {
                    Some((Some(req), Some(staged)))
                }
            }
            // No staging block (not applicable, or the pool could not provide one): the caller's buffer, as `inner_get` does.
            None => {
                let req =
                    self.ep(shard, pe)
                        .get(dst_addr.as_mut_ptr() as _, bytes, remote_addr, rkey);
                if blocking {
                    if let Err(e) = req.wait() {
                        ucx_op_abort(self.my_pe, UcxOpError::request("blocking get", Some(pe), e));
                    }
                    Some((None, None))
                } else {
                    Some((Some(req), None))
                }
            }
        }
    }

    /// Fire-and-forget get for the unmanaged API: completion is observed only through `wait_all`.
    pub(crate) unsafe fn inner_get_unmanaged<T: Copy>(
        &self,
        pe: usize,
        offset: usize,
        dst_addr: &mut [T],
    ) {
        // SAFETY: prepare_get's contract is inherited from this fn's contract; arguments are passed through unchanged.
        let Some((shard, remote_addr, rkey)) = (unsafe { self.prepare_get(pe, offset, dst_addr) })
        else {
            return;
        };
        {
            if let Err(e) = self.ep(shard, pe).get_untracked(
                dst_addr.as_mut_ptr() as _,
                dst_addr.len() * std::mem::size_of::<T>(),
                remote_addr,
                rkey,
            ) {
                ucx_op_abort(
                    self.my_pe,
                    UcxOpError::request("unmanaged get", Some(pe), e),
                );
            }
        }
    }

    pub(crate) fn inner_atomic_op<T: Copy + 'static>(
        &self,
        pe: usize,
        offset: usize,
        blocking: bool,
        op: &AtomicOp<T>,
        managed: bool,
    ) -> Option<UcxRequest> {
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
        self.inner_atomic_op_on(self.shard_idx(pe), pe, offset, blocking, op, managed)
    }

    pub(crate) fn inner_atomic_op_on<T: Copy + 'static>(
        &self,
        shard: usize,
        pe: usize,
        offset: usize,
        blocking: bool,
        op: &AtomicOp<T>,
        managed: bool,
    ) -> Option<UcxRequest> {
        let offset = offset * std::mem::size_of::<T>();
        debug_assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let (remote_addr, rkey) =
            if let Some(remote_info) = self.remote_keys.get(pe).and_then(|o| o.as_ref()) {
                (
                    remote_info.addr + self.key_offset,
                    remote_info.rkey_for(shard),
                )
            } else {
                panic!("inner_atomic_op missing remote key for pe {}", pe);
            };
        let req = match op {
            AtomicOp::Write(val) => self.ep(shard, pe).atomic_swap(
                val.as_ref().get_ref(),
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
                self.ep(shard, pe)
                    .atomic_op(ucx_op, val, remote_addr + offset, rkey, managed)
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
            if let Err(e) = req.expect("blocking atomic_op always managed").wait() {
                ucx_op_abort(
                    self.my_pe,
                    UcxOpError::request("blocking atomic", Some(pe), e),
                );
            }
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
    ) -> Option<UcxRequest> {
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
        let shard = self.shard_idx(pe);
        let offset = offset * std::mem::size_of::<T>();
        debug_assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let req = match op {
            AtomicOp::Read(zero) => {
                let (remote_addr, rkey) =
                    if let Some(remote_info) = self.remote_keys.get(pe).and_then(|o| o.as_ref()) {
                        (
                            remote_info.addr + self.key_offset,
                            remote_info.rkey_for(shard),
                        )
                    } else {
                        panic!(
                            "inner_atomic_fetch_op missing remote key for pe {} (read)",
                            pe
                        );
                    };
                self.ep(shard, pe).atomic_get(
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
                let (remote_addr, rkey) =
                    if let Some(remote_info) = self.remote_keys.get(pe).and_then(|o| o.as_ref()) {
                        (
                            remote_info.addr + self.key_offset,
                            remote_info.rkey_for(shard),
                        )
                    } else {
                        panic!("inner_atomic_fetch_op missing remote key for pe {}", pe);
                    };
                self.ep(shard, pe).atomic_fetch_op(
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
    ) -> Option<UcxRequest> {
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
        let shard = self.shard_idx(pe);
        let offset = offset * std::mem::size_of::<T>();
        debug_assert!(offset + std::mem::size_of::<T>() <= self.num_bytes());
        let (remote_addr, rkey) =
            if let Some(remote_info) = self.remote_keys.get(pe).and_then(|o| o.as_ref()) {
                (
                    remote_info.addr + self.key_offset,
                    remote_info.rkey_for(shard),
                )
            } else {
                panic!(
                    "inner_atomic_compare_exchange_op missing remote key for pe {}",
                    pe
                );
            };
        // result[0] must be pre-initialized to `new` (Z) before calling;
        // after completion it holds the original remote value (old Y).
        let req = self.ep(shard, pe).atomic_compare_swap(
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
        poll_flush_workers(&self.worker, &self.extra_shards, state)
    }

    /// Wait until this PE's outstanding one-sided operations (puts, gets, atomics) on every worker have completed.  This does
    /// NOT wait for collectives: a UCX worker flush cannot tell puts from gets, so it covers both.
    ///
    /// With several workers, all K flushes are issued first and every worker is progressed while any of them is pending
    /// (review F7). Waiting on the workers one after another left the others unprogressed meanwhile, so peers whose
    /// AM-emulated operations target those workers (UD between nodes) waited for this PE's turn to reach them.
    pub(crate) fn wait_rma(&self) {
        wait_all_workers(self.my_pe, &self.worker, &self.extra_shards, "wait_rma");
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
impl Drop for UcxAlloc {
    fn drop(&mut self) {
        trace!(target: "ucx", "drop UcxAlloc mem: {:x} - ({:x}) {:x} {:?}",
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
                    let mem_handles_count = Arc::strong_count(mem_handles);
                    let mem_handle_count = Arc::strong_count(&self.mem.inner);
                    let remote_keys_count = Arc::strong_count(remote_keys);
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
                    rt_alloc_table.free(*addr).unwrap_or_else(|e| {
                        panic!(
                            "[{:?}] Error removing from runtime alloc table {:x}: {e:?}",
                            std::thread::current().id(),
                            addr
                        )
                    });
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
        // UCX-TEARDOWN-MR1: the last handle of an allocation releases the same-node segments in the order my_pe+1, ...,
        // n-1, 0, ..., my_pe (its own last) instead of 0..n. The pages of an (unlinked) segment are freed by the last
        // process to close it, at about 0.2-0.3 s per 4 GiB; when every PE of a node released in the same order, the PE
        // that freed the first segment fell behind and was then the last closer of every other one too, so one PE per
        // node freed all of them in turn (about 3 s at 16 PEs per node with a 4 GiB heap) while the others waited for it
        // in the next barrier. Rotated, each owner is normally the last to close its own segment, so the nodes' segments
        // are freed in parallel. Only the order within this one drop changes; `mem` (the UCX registration) is still
        // dropped before any segment. This runs at the end of `drop`: the
        // `retain`s above drop the world's copies of this allocation, so only then can this be the last handle.
        #[cfg(feature = "enable-on-node-shmem")]
        if Arc::strong_count(&self.same_node_segments) == 1
            && let Some(segments) = Arc::get_mut(&mut self.same_node_segments)
            && self.my_pe < segments.len()
        {
            segments.rotate_left(self.my_pe + 1);
        }
        trace!(target: "drop", "end drop UcxAlloc");
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OneSidedUcxAlloc {
    pub(crate) remote_pe: usize,
    pub(crate) alloc: UcxAlloc,
}

impl OneSidedUcxAlloc {
    pub(crate) fn num_bytes(&self) -> usize {
        self.alloc.num_bytes()
    }
    pub(crate) fn start(&self) -> usize {
        self.alloc.start()
    }
    pub(crate) fn sub_alloc(&self, offset: usize, size: usize) -> AllocResult<Self> {
        Ok(OneSidedUcxAlloc {
            remote_pe: self.remote_pe,
            alloc: self.alloc.sub_alloc(offset, size)?,
        })
    }
}

impl From<OneSidedUcxAlloc> for CommAlloc {
    fn from(alloc: OneSidedUcxAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::OneSidedUcxAlloc(alloc)),
            // alloc_type: CommAllocType::Remote,
        }
    }
}
