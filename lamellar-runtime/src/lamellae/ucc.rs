use crate::lamellae::collective::AllReduceOp;
use lamellar_ucc_sys::*;
use std::{
    mem::MaybeUninit,
    os::raw::c_void,
    sync::{Arc, atomic::AtomicUsize},
};

/// What the out-of-band bootstrap collective (an allgather over the lamellae's own allocation) needs from a UCX
/// allocation. Implemented by each UCX lamellae so this module does not depend on a specific allocation type.
pub(crate) trait UccOobAlloc {
    fn my_pe(&self) -> usize;
    fn num_pes(&self) -> usize;
    /// The start of this PE's local bytes of the allocation, used as bootstrap flags and staging, and their number
    /// ([`Self::flags_len`]). Other PEs write these bytes by RDMA during the bootstrap, so they are reached only
    /// through the raw-pointer helpers below ([`oob_load`], [`oob_store`], [`oob_write`], [`oob_read`]), never
    /// through a reference to the whole range.
    fn flags_ptr(&self) -> *mut u8;
    /// The number of local bytes at [`Self::flags_ptr`].
    fn flags_len(&self) -> usize;
    /// Only this PE's outstanding one-sided operations (the bootstrap flags are puts), not collectives.
    fn wait_rma(&self);
    /// One progress pass over every UCX worker of this PE. Every spin-wait on a flag must call it: when UCX emulates
    /// RMA with active messages (RC above its endpoint cap, leaving only UD between nodes), a peer's get or put to this
    /// PE completes only inside this PE's `ucp_worker_progress`, and `wait_rma` with nothing outstanding does not
    /// progress (review F1: the RC+UD start-up hang).
    fn progress(&self);
    /// Put `src` to `pe` at byte `offset`.
    unsafe fn put_u8(&self, pe: usize, offset: usize, src: &[u8], blocking: bool, managed: bool);
    /// Get from `pe` at byte `offset` into `dst`.
    unsafe fn get_u8(&self, pe: usize, offset: usize, blocking: bool, dst: &mut [u8]);
}

/// Bounds-checked pointer to bytes `offset..offset + len` of `alloc`'s local flags.
fn oob_range<A: UccOobAlloc + ?Sized>(alloc: &A, offset: usize, len: usize) -> *mut u8 {
    let total = alloc.flags_len();
    assert!(
        offset.checked_add(len).is_some_and(|end| end <= total),
        "OOB bootstrap range {offset}..{offset}+{len} exceeds the {total} local bytes"
    );
    // SAFETY: `offset + len <= flags_len()` (checked above), so the offset stays inside the local allocation.
    unsafe { alloc.flags_ptr().add(offset) }
}

/// Reads flag byte `i` with an atomic (acquire) load: other PEs set these bytes by RDMA while this PE polls them, so a
/// plain read could be hoisted out of the polling loop.
fn oob_load<A: UccOobAlloc + ?Sized>(alloc: &A, i: usize) -> u8 {
    let p = oob_range(alloc, i, 1);
    // SAFETY: `p` is a live byte of the allocation (bounds-checked above; u8 needs no alignment). Every local access to
    // the flag bytes goes through these helpers, without references, so an atomic view of one byte aliases nothing.
    unsafe { std::sync::atomic::AtomicU8::from_ptr(p) }.load(std::sync::atomic::Ordering::Acquire)
}

/// Stores flag byte `i` (atomic, release), for the same reason as [`oob_load`].
fn oob_store<A: UccOobAlloc + ?Sized>(alloc: &A, i: usize, v: u8) {
    let p = oob_range(alloc, i, 1);
    // SAFETY: as in `oob_load`.
    unsafe { std::sync::atomic::AtomicU8::from_ptr(p) }
        .store(v, std::sync::atomic::Ordering::Release)
}

/// Copies `src` into the local bytes at `offset`.
///
/// # Safety
/// No other PE may be writing bytes `offset..offset + src.len()` of this PE's allocation during the copy (the OOB
/// protocol orders those writes with the flags).
unsafe fn oob_write<A: UccOobAlloc + ?Sized>(alloc: &A, offset: usize, src: &[u8]) {
    let p = oob_range(alloc, offset, src.len());
    // SAFETY: `p..p + src.len()` is inside the allocation (checked above) and is not written by anyone else meanwhile
    // (caller); `src` is a separate Rust buffer, so the two do not overlap.
    unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), p, src.len()) };
}

/// Copies the local bytes at `offset` into `dst`.
///
/// # Safety
/// As for [`oob_write`]: no other PE may be writing bytes `offset..offset + dst.len()` during the copy.
unsafe fn oob_read<A: UccOobAlloc + ?Sized>(alloc: &A, offset: usize, dst: &mut [u8]) {
    let p = oob_range(alloc, offset, dst.len());
    // SAFETY: as in `oob_write`; `dst` is an exclusively borrowed Rust buffer outside the allocation.
    unsafe { std::ptr::copy_nonoverlapping(p.cast_const(), dst.as_mut_ptr(), dst.len()) };
}

/// How the UCC out-of-band (bootstrap) allgather runs, from `LAMELLAR_UCC_OOB` (the same on every PE):
/// - `root`: every PE flags the team's first PE, which gets all blocks one by one and puts the gathered buffer back to
///   each PE, over the OOB allocation (serial at the root: O(N^2) bytes through one PE);
/// - `pmi`: every PE puts its block into the process manager's key-value store and gets every other PE's block after
///   one fence. No RDMA and no UCX progress involved. World-sized teams only (a PMI fence is job-wide); other teams use
///   `root`;
/// - `ring` (default): a ring allgather over the OOB allocation (N-1 steps, one block per step to the right neighbour),
///   with epoch-valued per-step flags (no flag reset between allgathers). The fastest of the three at 4-32 nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OobMode {
    Root,
    Pmi,
    Ring,
}

impl OobMode {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "root" => Some(Self::Root),
            "pmi" => Some(Self::Pmi),
            "ring" => Some(Self::Ring),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Pmi => "pmi",
            Self::Ring => "ring",
        }
    }
}

/// The OOB allgather mode used when `LAMELLAR_UCC_OOB` is unset or not one of the modes.
pub(crate) const DEFAULT_OOB_MODE: OobMode = OobMode::Ring;

/// The OOB allgather mode of this process (`LAMELLAR_UCC_OOB`, read once). An unknown value warns and uses the default
/// ([`DEFAULT_OOB_MODE`], `ring`).
pub(crate) fn oob_mode() -> OobMode {
    static MODE: std::sync::OnceLock<OobMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("LAMELLAR_UCC_OOB") {
        Err(_) => DEFAULT_OOB_MODE,
        Ok(v) => OobMode::parse(&v).unwrap_or_else(|| {
            eprintln!(
                "lamellar: LAMELLAR_UCC_OOB={v:?} is not one of root, pmi, ring; using {}",
                DEFAULT_OOB_MODE.name()
            );
            DEFAULT_OOB_MODE
        }),
    })
}

/// Bytes per PE the UCX lamellae allocate for the OOB bootstrap, from `LAMELLAR_UCC_OOB_INIT_BUFFER_SIZE` (`per_pe`,
/// the largest bootstrap block a PE can contribute). The ring keeps two copies of the gathered data (by allgather
/// parity) and its step flags, so it needs about twice what `root` needs; the other modes keep the old size.
pub(crate) fn oob_buffer_bytes(per_pe: usize, num_pes: usize) -> usize {
    match oob_mode() {
        OobMode::Ring => 2 * per_pe * num_pes + ring_flags_bytes(num_pes),
        OobMode::Root | OobMode::Pmi => per_pe * num_pes,
    }
}

/// Every OOB allgather of this process gets the next number. UCC runs the OOB allgathers of a context or team in the
/// same order on every PE, so all PEs agree on it; `pmi` keys and `ring` epochs are derived from it.
static OOB_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Totals over this process's OOB allgathers: calls, bytes gathered (`size * team size`) and wall time in ns.
static OOB_CALLS: AtomicUsize = AtomicUsize::new(0);
static OOB_BYTES: AtomicUsize = AtomicUsize::new(0);
static OOB_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The OOB totals so far (calls, bytes, seconds), for the start-up summary line.
pub(crate) fn oob_stats() -> (usize, usize, f64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        OOB_CALLS.load(Relaxed),
        OOB_BYTES.load(Relaxed),
        OOB_NANOS.load(Relaxed) as f64 * 1e-9,
    )
}

/// Logs the OOB totals (target `ucc_oob`, debug level), once the world team exists.
pub(crate) fn log_oob_stats(my_pe: usize) {
    let (calls, bytes, secs) = oob_stats();
    tracing::debug!(
        target: "ucc_oob",
        "UCC_OOB_SUM pe={my_pe} mode={} calls={calls} bytes={bytes} secs={secs:.6}",
        oob_mode().name()
    );
}
#[derive(Debug)]
pub(crate) struct LibConfig {
    handle: ucc_lib_config_h,
}

impl Default for LibConfig {
    fn default() -> Self {
        let mut handle = MaybeUninit::uninit();
        let status = unsafe {
            ucc_lib_config_read(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                handle.as_mut_ptr(),
            )
        };
        Error::from_status(status).unwrap();

        LibConfig {
            handle: unsafe { handle.assume_init() },
        }
    }
}

impl Drop for LibConfig {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is the configuration `ucc_lib_config_read` returned, released exactly once, here.
        unsafe { ucc_lib_config_release(self.handle) };
    }
}

#[derive(Debug)]
struct CtxConfig {
    handle: ucc_context_config_h,
}

impl CtxConfig {
    fn new(lib: &UccLib) -> Self {
        let mut handle = MaybeUninit::uninit();
        let status = unsafe {
            ucc_context_config_read(lib.handle, std::ptr::null_mut(), handle.as_mut_ptr())
        };
        Error::from_status(status).unwrap();
        CtxConfig {
            handle: unsafe { handle.assume_init() },
        }
    }
}

impl Drop for CtxConfig {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is the configuration `ucc_context_config_read` returned, released exactly once, here.
        unsafe { ucc_context_config_release(self.handle) };
    }
}

#[derive(Debug)]
pub(crate) struct UccLib {
    handle: ucc_lib_h,
}

impl UccLib {
    pub(crate) fn new() -> Self {
        Self::new_with_config(&LibConfig::default())
    }

    pub(crate) fn new_with_config(config: &LibConfig) -> Self {
        let requested_coll_types = ucc_coll_type_t_UCC_COLL_TYPE_ALLGATHER as u64
            | ucc_coll_type_t_UCC_COLL_TYPE_ALLREDUCE as u64
            | ucc_coll_type_t_UCC_COLL_TYPE_ALLTOALL as u64
            | ucc_coll_type_t_UCC_COLL_TYPE_BARRIER as u64
            | ucc_coll_type_t_UCC_COLL_TYPE_BCAST as u64
            | ucc_coll_type_t_UCC_COLL_TYPE_GATHER as u64
            | ucc_coll_type_t_UCC_COLL_TYPE_REDUCE as u64
            | ucc_coll_type_t_UCC_COLL_TYPE_SCATTER as u64
            | ucc_coll_type_t_UCC_COLL_TYPE_REDUCE_SCATTER as u64;

        let requested_reduction_types = ucc_reduction_op_t_UCC_OP_SUM as u64
            | ucc_reduction_op_t_UCC_OP_PROD as u64
            | ucc_reduction_op_t_UCC_OP_MIN as u64
            | ucc_reduction_op_t_UCC_OP_MAX as u64
            | ucc_reduction_op_t_UCC_OP_LAND as u64
            | ucc_reduction_op_t_UCC_OP_LOR as u64
            | ucc_reduction_op_t_UCC_OP_LXOR as u64
            | ucc_reduction_op_t_UCC_OP_BAND as u64
            | ucc_reduction_op_t_UCC_OP_BOR as u64
            | ucc_reduction_op_t_UCC_OP_BXOR as u64
            | ucc_reduction_op_t_UCC_OP_MAXLOC as u64
            | ucc_reduction_op_t_UCC_OP_MINLOC as u64;
        let requested_sync_types = ucc_coll_sync_type_t_UCC_SYNC_COLLECTIVES
            | ucc_coll_sync_type_t_UCC_NO_SYNC_COLLECTIVES;

        let params = ucc_lib_params_t {
            mask: ucc_lib_params_field_UCC_LIB_PARAM_FIELD_THREAD_MODE as u64
                | ucc_lib_params_field_UCC_LIB_PARAM_FIELD_COLL_TYPES as u64
                | ucc_lib_params_field_UCC_LIB_PARAM_FIELD_REDUCTION_TYPES as u64
                | ucc_lib_params_field_UCC_LIB_PARAM_FIELD_SYNC_TYPE as u64,
            thread_mode: ucc_thread_mode_t_UCC_THREAD_MULTIPLE,
            coll_types: requested_coll_types,
            reduction_types: requested_reduction_types,
            sync_type: requested_sync_types,
        };

        let mut handle = MaybeUninit::uninit();
        let status = unsafe {
            ucc_init_version(
                UCC_API_MAJOR,
                UCC_API_MINOR,
                &raw const params,
                config.handle,
                handle.as_mut_ptr(),
            )
        };
        assert_eq!(status, ucc_status_t_UCC_OK);
        Self {
            handle: unsafe { handle.assume_init() },
        }
    }
}

impl Drop for UccLib {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is the library `ucc_init` returned; every UCC context holds an `Arc` of it, so none is left.
        unsafe { ucc_finalize(self.handle) };
    }
}

pub(crate) struct UccContext {
    _lib: Arc<UccLib>,
    handle: ucc_context_h,
    _params: Box<UccTeamParams>, // pin?
    progress_lock: std::sync::Mutex<()>,
}

// SAFETY: the library is initialised with `UCC_THREAD_MULTIPLE`, and progress on this context is serialised by `progress_lock`.
unsafe impl Send for UccContext {}
// SAFETY: as for `Send` above.
unsafe impl Sync for UccContext {}

impl UccContext {
    pub(crate) fn new(
        ucc_lib: Arc<UccLib>,
        ucx_alloc: Arc<dyn UccOobAlloc>,
    ) -> Result<Self, Error> {
        let config = CtxConfig::new(&ucc_lib);
        let mut params = Box::new(UccTeamParams {
            my_pe: ucx_alloc.my_pe(),
            pes: (0..ucx_alloc.num_pes()).collect(),
            ucx_alloc: Some(ucx_alloc.clone()),
            pmi: oob_pmi(),
        });
        let ctx_params = ucc_context_params_t {
            mask: (ucc_context_params_field_UCC_CONTEXT_PARAM_FIELD_TYPE
                | ucc_context_params_field_UCC_CONTEXT_PARAM_FIELD_OOB) as u64,
            type_: ucc_context_type_t_UCC_CONTEXT_SHARED,
            sync_type: 0,
            oob: ucc_oob_coll_t {
                allgather: Some(oob_collective),
                req_test: Some(req_test),
                req_free: Some(req_free),
                n_oob_eps: u32::try_from(ucx_alloc.num_pes()).expect("UCC takes a u32 PE count"),
                oob_ep: u32::try_from(ucx_alloc.my_pe()).expect("UCC takes a u32 PE id"),
                coll_info: (&raw mut *params).cast::<c_void>(),
            },
            ctx_id: ucx_alloc.my_pe() as u64,
            mem_params: ucc_mem_map_params {
                segments: std::ptr::null_mut(),
                n_segments: 0,
            },
        };
        // let oob_info = unsafe {Box::from_raw(ctx_params.oob.coll_info as *mut oob_info)};

        let mut ctx = MaybeUninit::uninit();

        let status = unsafe {
            ucc_context_create(
                ucc_lib.handle,
                &raw const ctx_params,
                config.handle,
                ctx.as_mut_ptr(),
            )
        };
        Error::from_status(status)?;

        Ok(Self {
            _lib: ucc_lib.clone(),
            handle: unsafe { ctx.assume_init() },
            _params: params,
            progress_lock: std::sync::Mutex::new(()),
        })
    }

    pub(crate) fn progress(&self) -> Result<(), Error> {
        let _guard = self.progress_lock.lock().unwrap();
        Error::from_status(unsafe { ucc_context_progress(self.handle) })
    }
}

impl Drop for UccContext {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is the context `ucc_context_create` returned; every team holds an `Arc` of it, so none is left.
        unsafe { ucc_context_destroy(self.handle) };
    }
}

// SAFETY: the team handle is only used through UCC calls on a context that serialises progress (`progress_lock`).
unsafe impl Send for UccTeam {}
// SAFETY: as for `Send` above.
unsafe impl Sync for UccTeam {}
pub(crate) struct UccTeam {
    handle: ucc_team_h,
    pub(crate) context: Arc<UccContext>,
    #[allow(dead_code)]
    params: Box<UccTeamParams>, // pin?
    // The team-PE to world-PE array a sub-team was created with. UCC copies the `ucc_ep_map_t` struct, not the array it
    // points to, and keeps using it for the team's whole life, so it has to live as long as the team (fields drop after
    // `ucc_team_destroy` in `Drop`). Empty for the world team, which has no map.
    _ep_map: Vec<u64>,
    // This PE's team PE. UCC names the root of a rooted collective (and the participants) by team PE, which is
    // not the world PE for a sub-team.
    team_pe: usize,
    pub(crate) req_pending: Arc<AtomicUsize>,
    pub(crate) req_completed: Arc<AtomicUsize>,
}

pub(crate) struct UccTeamParams {
    pub(crate) my_pe: usize,
    pub(crate) pes: Vec<usize>,
    pub(crate) ucx_alloc: Option<Arc<dyn UccOobAlloc>>,
    /// The PMI session for `LAMELLAR_UCC_OOB=pmi`, taken when the context or team is created and kept for its whole
    /// life: UCC runs one more OOB allgather inside `ucc_context_destroy`, after the world has released its own
    /// reference to the session, and asking `pmi_session` then would open (and never finalize) a second session.
    pub(crate) pmi: Option<Arc<dyn pmi::pmi::Pmi>>,
}

/// The PMI session if this process uses `LAMELLAR_UCC_OOB=pmi`, else `None`.
fn oob_pmi() -> Option<Arc<dyn pmi::pmi::Pmi>> {
    (oob_mode() == OobMode::Pmi)
        .then(crate::pmi_session::get)
        .and_then(Result::ok)
}

impl UccTeam {
    pub(crate) fn new(
        my_pe: usize,
        pes: &[usize],
        ctx: Arc<UccContext>,
        ucx_alloc: Arc<dyn UccOobAlloc>,
    ) -> Result<Self, Error> {
        let mut handle: MaybeUninit<ucc_team_h> = MaybeUninit::uninit();
        let team_pe = pes
            .iter()
            .position(|&pe| pe == my_pe)
            .ok_or(Error::InvalidParam)?;
        let mut params = Box::new(UccTeamParams {
            my_pe,
            pes: pes.to_vec(),
            ucx_alloc: Some(ucx_alloc.clone()),
            pmi: oob_pmi(),
        });
        let ucc_coll_info = ucc_oob_coll_t {
            allgather: Some(oob_collective),
            req_test: Some(req_test),
            req_free: Some(req_free),
            n_oob_eps: u32::try_from(pes.len()).expect("UCC takes a u32 PE count"),
            oob_ep: u32::try_from(team_pe).expect("UCC takes a u32 PE id"),
            coll_info: (&raw mut *params).cast::<c_void>(),
        };

        // let is_contiguous = ucx_alloc.num_pes()).windows(2).all(|w| w[1] == w[0] + 1);
        // let range = if is_contiguous {
        //     ucc_ep_range_type_t_UCC_COLLECTIVE_EP_RANGE_CONTIG
        // } else {
        let range = ucc_ep_range_type_t_UCC_COLLECTIVE_EP_RANGE_NONCONTIG;
        // };

        // let rank_in_team = pes
        //                             .iter()
        //                             .position(|&r| r == my_rank)
        //                             .expect("My rank must be in the list of ranks for the team");

        let team_params = ucc_team_params {
            mask: (ucc_team_params_field_UCC_TEAM_PARAM_FIELD_EP
                | ucc_team_params_field_UCC_TEAM_PARAM_FIELD_TEAM_SIZE
                | ucc_team_params_field_UCC_TEAM_PARAM_FIELD_EP_RANGE
                | ucc_team_params_field_UCC_TEAM_PARAM_FIELD_OOB) as u64,
            flags: 0,
            ordering: 0,
            outstanding_colls: 0,
            ep: ucx_alloc.my_pe() as u64,
            ep_list: std::ptr::null_mut(),
            ep_range: range,
            team_size: ucx_alloc.num_pes() as u64,
            sync_type: 0,
            oob: ucc_coll_info,
            p2p_conn: ucc_team_p2p_conn {
                conn_info_lookup: None,
                conn_info_release: None,
                conn_ctx: std::ptr::null_mut(),
                req_test: None,
                req_free: None,
            },
            mem_params: ucc_mem_map_params {
                segments: std::ptr::null_mut(),
                n_segments: 0,
            },
            // Zeroed: type 0 / no map. Avoids naming bindgen's anonymous union for the map payload.
            ep_map: unsafe { std::mem::zeroed() },
            id: 0,
        };
        let mut contexts = [ctx.handle];
        let status = unsafe {
            ucc_team_create_post(
                contexts.as_mut_ptr(),
                u32::try_from(contexts.len()).expect("one UCC context per team"),
                &raw const team_params,
                handle.as_mut_ptr(),
            )
        };
        Error::from_status(status)?;
        let handle = unsafe { handle.assume_init() };
        assert_ne!(handle, std::ptr::null_mut());
        loop {
            ctx.progress()?;
            let team_status = unsafe { ucc_team_create_test(handle) };
            if team_status == ucc_status_t_UCC_INPROGRESS {
                continue;
            }
            Error::from_status(team_status)?;
            break;
        }
        Ok(Self {
            handle,
            context: ctx.clone(),
            params,
            _ep_map: Vec::new(),
            team_pe,
            req_pending: Arc::new(AtomicUsize::new(0)),
            req_completed: Arc::new(AtomicUsize::new(0)),
        })
    }

    // Creates a sub-team using the context's inherited OOB (no per-team OOB needed).
    // `pes` is the ordered list of global PE ids in the sub-team.
    pub(crate) fn new_sub_team(
        my_pe: usize,
        pes: &[usize],
        ctx: Arc<UccContext>,
    ) -> Result<Self, Error> {
        let mut handle: MaybeUninit<ucc_team_h> = MaybeUninit::uninit();

        // The map must stay alive as long as the team does (UCC keeps the pointer), so it is stored in the UccTeam.
        let world_pes: Vec<u64> = pes.iter().map(|&p| p as u64).collect();

        let team_pe = pes
            .iter()
            .position(|&p| p == my_pe)
            .ok_or(Error::InvalidParam)?;

        // Team ID derived from the PE list and from how many sub-teams over this same PE list this PE has created so far, so
        // that the several allocations (each with its own UCC team) made over one sub-team get different IDs. Allocations
        // are collective, so every member counts the same way and agrees on the ID.
        // Avoids UCC's service-team allreduce for ID allocation (which requires all world PEs).
        // UCC_TEAM_ID_MAX = 0x7FFF; use lower 14 bits (nonzero) to avoid reserved values.
        let creation_seq = {
            static COUNTS: std::sync::OnceLock<
                std::sync::Mutex<std::collections::HashMap<Vec<usize>, u64>>,
            > = std::sync::OnceLock::new();
            let mut counts = COUNTS.get_or_init(Default::default).lock().unwrap();
            let count = counts.entry(pes.to_vec()).or_insert(0);
            *count += 1;
            *count
        };
        let team_id: u64 = {
            let mut h: u64 = 0xcbf29ce484222325; // FNV-1a offset basis
            for &pe in pes.iter() {
                h ^= pe as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
            h ^= creation_seq;
            h = h.wrapping_mul(0x100000001b3);
            let id = h & 0x3FFF; // 14 bits
            if id == 0 { 1 } else { id }
        };

        let team_params = ucc_team_params {
            mask: (ucc_team_params_field_UCC_TEAM_PARAM_FIELD_EP
                | ucc_team_params_field_UCC_TEAM_PARAM_FIELD_EP_MAP
                | ucc_team_params_field_UCC_TEAM_PARAM_FIELD_EP_RANGE
                | ucc_team_params_field_UCC_TEAM_PARAM_FIELD_TEAM_SIZE
                | ucc_team_params_field_UCC_TEAM_PARAM_FIELD_ID) as u64,
            flags: 0,
            ordering: 0,
            outstanding_colls: 0,
            // CONTIG ep_range: UCC derives team_pe directly from ep (team-local PE).
            // The ep_map then maps team-local rank -> global endpoint for transport.
            ep: team_pe as u64,
            ep_list: std::ptr::null_mut(),
            ep_range: ucc_ep_range_type_t_UCC_COLLECTIVE_EP_RANGE_CONTIG,
            team_size: pes.len() as u64,
            sync_type: 0,
            oob: ucc_oob_coll_t {
                allgather: None,
                req_test: None,
                req_free: None,
                n_oob_eps: 0,
                oob_ep: 0,
                coll_info: std::ptr::null_mut(),
            },
            p2p_conn: ucc_team_p2p_conn {
                conn_info_lookup: None,
                conn_info_release: None,
                conn_ctx: std::ptr::null_mut(),
                req_test: None,
                req_free: None,
            },
            mem_params: ucc_mem_map_params {
                segments: std::ptr::null_mut(),
                n_segments: 0,
            },
            ep_map: {
                let mut m: ucc_ep_map_t = unsafe { std::mem::zeroed() };
                m.type_ = ucc_ep_map_type_t_UCC_EP_MAP_ARRAY;
                m.ep_num = pes.len() as u64;
                m.__bindgen_anon_1.array = ucc_ep_map_array {
                    map: world_pes.as_ptr().cast::<c_void>().cast_mut(),
                    elem_size: std::mem::size_of::<u64>(),
                };
                m
            },
            id: team_id,
        };

        let mut contexts = [ctx.handle];
        let status = unsafe {
            ucc_team_create_post(
                contexts.as_mut_ptr(),
                u32::try_from(contexts.len()).expect("one UCC context per team"),
                &raw const team_params,
                handle.as_mut_ptr(),
            )
        };
        Error::from_status(status)?;
        let handle = unsafe { handle.assume_init() };
        assert_ne!(handle, std::ptr::null_mut());
        loop {
            ctx.progress()?;
            let team_status = unsafe { ucc_team_create_test(handle) };
            if team_status == ucc_status_t_UCC_INPROGRESS {
                continue;
            }
            Error::from_status(team_status)?;
            break;
        }
        let params = Box::new(UccTeamParams {
            my_pe,
            pes: pes.to_vec(),
            ucx_alloc: None, // OOB is at context level; no per-team ucx_alloc needed
            pmi: None,
        });
        Ok(Self {
            handle,
            context: ctx.clone(),
            params,
            // not dropped: UCC keeps pointing at it (see the field)
            _ep_map: world_pes,
            team_pe,
            req_pending: Arc::new(AtomicUsize::new(0)),
            req_completed: Arc::new(AtomicUsize::new(0)),
        })
    }
}

fn reduce_op_to_ucc_op(op: AllReduceOp) -> ucc_reduction_op_t {
    match op {
        AllReduceOp::Sum => ucc_reduction_op_t_UCC_OP_SUM,
        AllReduceOp::Prod => ucc_reduction_op_t_UCC_OP_PROD,
        AllReduceOp::Min => ucc_reduction_op_t_UCC_OP_MIN,
        AllReduceOp::Max => ucc_reduction_op_t_UCC_OP_MAX,
        // AllReduceOp::Land => ucc_reduction_op_t_UCC_OP_LAND,
        // AllReduceOp::Lor => ucc_reduction_op_t_UCC_OP_LOR,
        // AllReduceOp::Lxor => ucc_reduction_op_t_UCC_OP_LXOR,
        AllReduceOp::BitAnd => ucc_reduction_op_t_UCC_OP_BAND,
        AllReduceOp::BitOr => ucc_reduction_op_t_UCC_OP_BOR,
        AllReduceOp::BitXor => ucc_reduction_op_t_UCC_OP_BXOR,
    }
}

fn rust_type_to_ucc_dtype<T: 'static>() -> ucc_datatype_t {
    if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i8>() {
        UCC_DT_INT8
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u8>() {
        UCC_DT_UINT8
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i16>() {
        UCC_DT_INT16
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u16>() {
        UCC_DT_UINT16
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i32>() {
        UCC_DT_INT32
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u32>() {
        UCC_DT_UINT32
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i64>() {
        UCC_DT_INT64
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u64>() {
        UCC_DT_UINT64
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<u128>() {
        UCC_DT_UINT128
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<i128>() {
        UCC_DT_INT128
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<isize>() {
        if cfg!(target_pointer_width = "64") {
            UCC_DT_INT64
        } else {
            UCC_DT_INT32
        }
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<usize>() {
        if cfg!(target_pointer_width = "64") {
            UCC_DT_UINT64
        } else {
            UCC_DT_UINT32
        }
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
        UCC_DT_FLOAT32
    } else if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f64>() {
        UCC_DT_FLOAT64
    } else {
        panic!("Unsupported type");
    }
}

// SAFETY: a request handle is owned by this struct and only tested or finalised through UCC, which is thread safe for these calls.
unsafe impl Send for UccRequest {}
// SAFETY: as for `Send` above.
unsafe impl Sync for UccRequest {}

pub(crate) struct UccRequest {
    req_handle: ucc_coll_req_h,
    req_completed: Arc<AtomicUsize>,
    /// Count/displacement arrays UCC reads while the collective runs (scatterv); dropped after finalize.
    _arrays: Vec<Vec<u64>>,
}

impl UccRequest {
    pub(crate) fn new(
        req_handle: ucc_coll_req_h,
        req_completed: Arc<AtomicUsize>,
        arrays: Vec<Vec<u64>>,
    ) -> Self {
        Self {
            req_handle,
            req_completed,
            _arrays: arrays,
        }
    }

    pub(crate) fn test(&self) -> Result<(), Error> {
        Error::from_status(unsafe { ucc_collective_test_wrapper(self.req_handle) })?;
        self.req_completed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

impl Drop for UccRequest {
    fn drop(&mut self) {
        // SAFETY: `self.req_handle` was initialised by `ucc_collective_init` and is finalised exactly once, here.
        unsafe { ucc_collective_finalize(self.req_handle) };
    }
}

fn generate_coll_args<T: 'static>(
    buff: &[T],
    res: &mut [T],
    coll_type: ucc_coll_type_t,
    root: Option<usize>,
    op: Option<AllReduceOp>,
) -> ucc_coll_args_t {
    generate_coll_args_raw(
        buff.as_ptr(),
        buff.len(),
        res.as_mut_ptr(),
        res.len(),
        coll_type,
        root,
        op,
    )
}

/// [`generate_coll_args`] from raw buffers, for the collectives whose source and destination may be the same memory
/// (broadcast; reduce and gather on a non-root PE), where a `&[T]` and a `&mut [T]` would alias. Only the addresses and
/// counts are stored; nothing is dereferenced here.
fn generate_coll_args_raw<T: 'static>(
    buff: *const T,
    buff_len: usize,
    res: *mut T,
    res_len: usize,
    coll_type: ucc_coll_type_t,
    root: Option<usize>,
    op: Option<AllReduceOp>,
) -> ucc_coll_args_t {
    let op = if let Some(op) = op {
        reduce_op_to_ucc_op(op)
    } else {
        0
    };
    // Zero-initialise and assign by field instead of a struct literal: bindgen numbers the anonymous
    // unions (`ucc_coll_args__bindgen_ty_N`) by header order, so naming them breaks against any UCC
    // whose `ucc_coll_args_t` differs from the vendored 1.8.0. The memh fields stay null (zeroed).
    let mut args: ucc_coll_args_t = unsafe { std::mem::zeroed() };
    args.mask = 0;
    args.flags = 0;
    args.coll_type = coll_type;
    args.src.info = ucc_coll_buffer_info_t {
        buffer: buff.cast::<::std::os::raw::c_void>().cast_mut(),
        datatype: rust_type_to_ucc_dtype::<T>(),
        mem_type: ucc_memory_type_UCC_MEMORY_TYPE_HOST,
        count: buff_len as u64,
    };
    args.dst.info = ucc_coll_buffer_info_t {
        buffer: res.cast(),
        datatype: rust_type_to_ucc_dtype::<T>(),
        mem_type: ucc_memory_type_UCC_MEMORY_TYPE_HOST,
        count: res_len as u64,
    };
    args.op = op;
    args.tag = 0;
    args.root = root.unwrap_or(0) as u64;
    args.error_type = 0;
    args.global_work_buffer = std::ptr::null_mut();
    args.cb = ucc_coll_callback {
        cb: None,
        data: std::ptr::null_mut(),
    };
    args.timeout = 0.0;
    args.active_set.start = 0;
    args.active_set.stride = 0;
    args.active_set.size = 0;
    args
}

fn generate_allreduce_inplace_args<T: 'static>(res: &mut [T], op: AllReduceOp) -> ucc_coll_args_t {
    // UCC reads the input from dst for an in-place collective. Do not construct
    // a shared slice aliasing res or describe this as an out-of-place operation.
    let mut args = generate_coll_args::<T>(
        &[],
        res,
        ucc_coll_type_t_UCC_COLL_TYPE_ALLREDUCE,
        None,
        Some(op),
    );
    args.mask |= ucc_coll_args_field_UCC_COLL_ARGS_FIELD_FLAGS as u64;
    args.flags |= ucc_coll_args_flags_t_UCC_COLL_ARGS_FLAG_IN_PLACE as u64;
    args.src.info.buffer = std::ptr::null_mut();
    args
}

#[cfg(test)]
mod oob_tests {
    use super::*;
    use std::sync::atomic::AtomicU8;

    /// A heap-backed stand-in for a UCX allocation: the flag helpers only need its pointer and length.
    struct MockAlloc(Box<[AtomicU8]>);
    impl MockAlloc {
        fn new(len: usize) -> Self {
            MockAlloc((0..len).map(|_| AtomicU8::new(u8::MAX)).collect())
        }
    }
    impl UccOobAlloc for MockAlloc {
        fn my_pe(&self) -> usize {
            0
        }
        fn num_pes(&self) -> usize {
            1
        }
        fn flags_ptr(&self) -> *mut u8 {
            // AtomicU8 has u8's layout and interior mutability, so writes through this pointer are allowed
            self.0.as_ptr().cast::<u8>().cast_mut()
        }
        fn flags_len(&self) -> usize {
            self.0.len()
        }
        fn wait_rma(&self) {}
        fn progress(&self) {}
        unsafe fn put_u8(&self, _: usize, _: usize, _: &[u8], _: bool, _: bool) {}
        unsafe fn get_u8(&self, _: usize, _: usize, _: bool, _: &mut [u8]) {}
    }

    #[test]
    fn flag_helpers_round_trip_without_references() {
        let alloc = MockAlloc::new(16);
        assert_eq!(oob_load(&alloc, 0), u8::MAX);
        oob_store(&alloc, 0, 1);
        assert_eq!(oob_load(&alloc, 0), 1);
        // SAFETY: nothing else accesses the mock buffer.
        unsafe { oob_write(&alloc, 1, &[1, 2, 3]) };
        let mut out = [0u8; 4];
        // SAFETY: as above.
        unsafe { oob_read(&alloc, 1, &mut out) };
        assert_eq!(out, [1, 2, 3, u8::MAX]);
        // a store from another thread while this one polls, as a peer's put would land
        std::thread::scope(|s| {
            s.spawn(|| oob_store(&alloc, 15, 7));
            while oob_load(&alloc, 15) != 7 {
                std::hint::spin_loop();
            }
        });
    }

    /// PE `pe`'s view of `bufs`, one heap buffer per PE in one process: puts copy into the target PE's buffer, as RDMA
    /// would, so the ring runs for real across threads.
    struct MockRing {
        pe: usize,
        bufs: Arc<Vec<Box<[AtomicU8]>>>,
    }
    impl UccOobAlloc for MockRing {
        fn my_pe(&self) -> usize {
            self.pe
        }
        fn num_pes(&self) -> usize {
            self.bufs.len()
        }
        fn flags_ptr(&self) -> *mut u8 {
            self.bufs[self.pe].as_ptr().cast::<u8>().cast_mut()
        }
        fn flags_len(&self) -> usize {
            self.bufs[self.pe].len()
        }
        fn wait_rma(&self) {}
        fn progress(&self) {}
        unsafe fn put_u8(&self, pe: usize, offset: usize, src: &[u8], _: bool, _: bool) {
            for (i, &b) in src.iter().enumerate() {
                self.bufs[pe][offset + i].store(b, std::sync::atomic::Ordering::Release);
            }
        }
        unsafe fn get_u8(&self, _: usize, _: usize, _: bool, _: &mut [u8]) {
            unreachable!("the ring only puts")
        }
    }

    fn block(pe: usize, seq: u64, size: usize) -> Vec<u8> {
        (0..size)
            .map(|i| (pe * 31 + seq as usize * 7 + i) as u8)
            .collect()
    }

    /// Several back-to-back ring allgathers of different sizes (as a UCC bootstrap makes), with skew between the PEs,
    /// give every PE every block at its offset.
    #[test]
    fn ring_allgather_gathers_every_block_in_place() {
        for n in [1usize, 2, 3, 7] {
            // blocks of different sizes back to back, as UCC's bootstrap has (8, 2016, 4, then 1 at teardown): the
            // two parities' data areas must not overlap whatever the sizes
            let sizes = [8usize, 300, 1, 64, 300, 2, 300, 4].repeat(5);
            let sizes = &sizes;
            let per_pe = 2 * 300 * n + ring_flags_bytes(n);
            let bufs: Arc<Vec<Box<[AtomicU8]>>> = Arc::new(
                (0..n)
                    .map(|_| (0..per_pe).map(|_| AtomicU8::new(u8::MAX)).collect())
                    .collect(),
            );
            std::thread::scope(|s| {
                for pe in 0..n {
                    let bufs = bufs.clone();
                    s.spawn(move || {
                        let alloc: Arc<dyn UccOobAlloc> = Arc::new(MockRing { pe, bufs });
                        let params = UccTeamParams {
                            my_pe: pe,
                            pes: (0..n).collect(),
                            ucx_alloc: Some(alloc),
                            pmi: None,
                        };
                        for (seq, &size) in sizes.iter().enumerate() {
                            let seq = seq as u64 + 5;
                            if (pe + seq as usize) % 3 == 0 {
                                std::thread::sleep(std::time::Duration::from_millis(2));
                            }
                            let src = block(pe, seq, size);
                            let mut dst = vec![0u8; size * n];
                            let st = oob_allgather_ring(&params, pe, seq, &src, &mut dst, size);
                            assert_eq!(st, ucc_status_t_UCC_OK);
                            for q in 0..n {
                                assert_eq!(
                                    dst[q * size..(q + 1) * size],
                                    block(q, seq, size)[..],
                                    "n={n} pe={pe} seq={seq} block {q}"
                                );
                            }
                        }
                    });
                }
            });
        }
    }

    #[test]
    fn ring_refuses_a_buffer_that_is_too_small() {
        let bufs: Arc<Vec<Box<[AtomicU8]>>> = Arc::new(
            (0..2)
                .map(|_| (0..16).map(|_| AtomicU8::new(0)).collect())
                .collect(),
        );
        let params = UccTeamParams {
            my_pe: 0,
            pes: vec![0, 1],
            ucx_alloc: Some(Arc::new(MockRing { pe: 0, bufs })),
            pmi: None,
        };
        let mut dst = [0u8; 64];
        let st = oob_allgather_ring(&params, 0, 0, &[1u8; 32], &mut dst, 32);
        assert_eq!(st, ucc_status_t_UCC_ERR_NO_MEMORY);
    }

    #[test]
    fn ring_epochs_never_match_the_fill() {
        assert_ne!(ring_epoch(u64::from(u32::MAX) - 1), u32::MAX);
        assert_ne!(ring_epoch(0), ring_epoch(2));
        assert_eq!(ring_flags_bytes(1), 0);
        assert_eq!(ring_flags_bytes(4) % 8, 0);
    }

    /// An in-process PMI: one shared store, `exchange` is a barrier over the threads, keys carry the putting rank as the
    /// real layer's do.
    struct MockPmi {
        rank: usize,
        ranks: Vec<usize>,
        kvs: Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>,
        fence: Arc<std::sync::Barrier>,
        puts: std::sync::atomic::AtomicUsize,
    }
    impl pmi::pmi::Pmi for MockPmi {
        fn rank(&self) -> usize {
            self.rank
        }
        fn node(&self) -> usize {
            0
        }
        fn num_nodes(&self) -> usize {
            1
        }
        fn ranks_on_node(&self, _: usize) -> Vec<usize> {
            self.ranks.clone()
        }
        fn ranks(&self) -> &[usize] {
            &self.ranks
        }
        fn node_map(&self) -> std::collections::HashMap<usize, Vec<usize>> {
            Default::default()
        }
        fn job_id_str(&self) -> String {
            String::new()
        }
        fn job_id(&self) -> usize {
            0
        }
        fn get(&self, key: &str, rank: &usize) -> Result<Vec<u8>, pmi::pmi::PmiError> {
            let kvs = self.kvs.lock().unwrap();
            Ok(kvs
                .get(&format!("{rank}-{key}"))
                .expect("key present after the fence")
                .clone())
        }
        fn put(&self, key: &str, value: &[u8]) -> Result<(), pmi::pmi::PmiError> {
            assert!(
                2 * value.len() < 1024,
                "value over the PMI-2 limit once hex-encoded"
            );
            self.puts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut kvs = self.kvs.lock().unwrap();
            assert!(
                kvs.insert(format!("{}-{key}", self.rank), value.to_vec())
                    .is_none(),
                "key reused"
            );
            Ok(())
        }
        fn exchange(&self) -> Result<(), pmi::pmi::PmiError> {
            self.fence.wait();
            Ok(())
        }
        fn barrier(&self, _: bool) -> Result<(), pmi::pmi::PmiError> {
            self.fence.wait();
            Ok(())
        }
    }

    /// Blocks smaller and larger than one PMI value (chunked), several allgathers in a row, the same bytes as the
    /// other modes.
    #[test]
    fn pmi_allgather_chunks_and_gathers_every_block_in_place() {
        let n = 5;
        let kvs = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let fence = Arc::new(std::sync::Barrier::new(n));
        std::thread::scope(|s| {
            for pe in 0..n {
                let (kvs, fence) = (kvs.clone(), fence.clone());
                s.spawn(move || {
                    let pmi = MockPmi {
                        rank: pe,
                        ranks: (0..n).collect(),
                        kvs,
                        fence,
                        puts: Default::default(),
                    };
                    let sizes = [
                        0usize,
                        8,
                        PMI_OOB_CHUNK - PMI_OOB_HEADER,
                        PMI_OOB_CHUNK,
                        3000,
                    ];
                    for (seq, &size) in sizes.iter().enumerate() {
                        let seq = seq as u64;
                        let src = block(pe, seq, size);
                        let mut dst = vec![0u8; size * n];
                        let before = pmi.puts.load(std::sync::atomic::Ordering::Relaxed);
                        assert_eq!(
                            oob_allgather_pmi(&pmi, seq, pe, &src, &mut dst),
                            ucc_status_t_UCC_OK
                        );
                        let puts = pmi.puts.load(std::sync::atomic::Ordering::Relaxed) - before;
                        assert_eq!(
                            puts,
                            (size + PMI_OOB_HEADER).div_ceil(PMI_OOB_CHUNK),
                            "size {size}"
                        );
                        for q in 0..n {
                            assert_eq!(
                                dst[q * size..(q + 1) * size],
                                block(q, seq, size)[..],
                                "pe={pe} seq={seq} block {q}"
                            );
                        }
                    }
                });
            }
        });
    }

    #[test]
    fn oob_mode_parses_its_values() {
        assert_eq!(OobMode::parse(" Ring "), Some(OobMode::Ring));
        assert_eq!(OobMode::parse("pmi"), Some(OobMode::Pmi));
        assert_eq!(OobMode::parse("root"), Some(OobMode::Root));
        assert_eq!(OobMode::parse("bruck"), None);
    }

    #[test]
    #[should_panic(expected = "exceeds")]
    fn flag_helpers_check_bounds() {
        let alloc = MockAlloc::new(4);
        let mut out = [0u8; 4];
        // SAFETY: nothing else accesses the mock buffer (the call panics before touching it).
        unsafe { oob_read(&alloc, 1, &mut out) };
    }

    #[test]
    fn raw_args_describe_one_buffer_for_an_in_place_broadcast() {
        let mut values = [3u32; 8];
        let p = values.as_mut_ptr();
        let args = generate_coll_args_raw(
            p.cast_const(),
            8,
            p,
            8,
            ucc_coll_type_t_UCC_COLL_TYPE_BCAST,
            Some(1),
            None,
        );
        // SAFETY: the argument builder initialized these union members as buffer info.
        unsafe {
            assert_eq!(args.src.info.buffer, p.cast());
            assert_eq!(args.dst.info.buffer, p.cast());
            assert_eq!(args.src.info.count, 8);
            assert_eq!(args.dst.info.count, 8);
        }
        assert_eq!(args.root, 1);
        assert_eq!(values, [3u32; 8]);
    }
}

#[cfg(test)]
mod inplace_tests {
    use super::*;

    #[test]
    fn inplace_allreduce_declares_flags_and_destination_only() {
        let mut values = [1u64; 4096];
        let pointer = values.as_mut_ptr().cast();
        let args = generate_allreduce_inplace_args(&mut values, AllReduceOp::Sum);
        assert_ne!(
            args.mask & ucc_coll_args_field_UCC_COLL_ARGS_FIELD_FLAGS as u64,
            0
        );
        assert_ne!(
            args.flags & ucc_coll_args_flags_t_UCC_COLL_ARGS_FLAG_IN_PLACE as u64,
            0
        );
        assert_eq!(args.coll_type, ucc_coll_type_t_UCC_COLL_TYPE_ALLREDUCE);
        assert_eq!(args.op, ucc_reduction_op_t_UCC_OP_SUM);
        // SAFETY: the argument builder initialized these union members as buffer info.
        unsafe {
            assert!(args.src.info.buffer.is_null());
            assert_eq!(args.src.info.count, 0);
            assert_eq!(args.dst.info.buffer, pointer);
            assert_eq!(args.dst.info.count, 4096);
            assert_eq!(args.dst.info.datatype, UCC_DT_UINT64);
            assert_eq!(args.dst.info.mem_type, ucc_memory_type_UCC_MEMORY_TYPE_HOST);
        }
    }

    #[test]
    fn inplace_allreduce_retains_float_type_and_empty_count() {
        let mut values: [f64; 0] = [];
        let args = generate_allreduce_inplace_args(&mut values, AllReduceOp::Max);
        assert_eq!(args.op, ucc_reduction_op_t_UCC_OP_MAX);
        unsafe {
            assert_eq!(args.dst.info.count, 0);
            assert_eq!(args.dst.info.datatype, UCC_DT_FLOAT64);
            assert!(args.src.info.buffer.is_null());
        }
    }

    #[test]
    fn ordinary_allreduce_keeps_distinct_source_and_destination() {
        let source = [1u64, 2];
        let mut destination = [0u64; 2];
        let source_pointer = source.as_ptr().cast::<c_void>().cast_mut();
        let destination_pointer = destination.as_mut_ptr().cast();
        let args = generate_coll_args(
            &source,
            &mut destination,
            ucc_coll_type_t_UCC_COLL_TYPE_ALLREDUCE,
            None,
            Some(AllReduceOp::Sum),
        );
        assert_eq!(
            args.flags & ucc_coll_args_flags_t_UCC_COLL_ARGS_FLAG_IN_PLACE as u64,
            0
        );
        unsafe {
            assert_eq!(args.src.info.buffer, source_pointer);
            assert_eq!(args.src.info.count, 2);
            assert_eq!(args.dst.info.buffer, destination_pointer);
            assert_eq!(args.dst.info.count, 2);
        }
    }
}

impl UccTeam {
    /// This PE's team PE (what UCC calls a root or an endpoint), as opposed to its world PE.
    pub(crate) fn team_pe(&self) -> usize {
        self.team_pe
    }

    fn post_coll_req(&self, coll_args: ucc_coll_args_t) -> Result<UccRequest, Error> {
        self.post_coll_req_keeping(coll_args, Vec::new())
    }

    fn post_coll_req_keeping(
        &self,
        mut coll_args: ucc_coll_args_t,
        arrays: Vec<Vec<u64>>,
    ) -> Result<UccRequest, Error> {
        let mut coll_req = MaybeUninit::uninit();
        let err =
            unsafe { ucc_collective_init(&raw mut coll_args, coll_req.as_mut_ptr(), self.handle) };
        // A failed init leaves the handle uninitialized: return before building a UccRequest, whose
        // Drop would call ucc_collective_finalize on garbage.
        Error::from_status(err)?;
        let coll_req = unsafe { coll_req.assume_init() };
        self.req_pending
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let req = UccRequest::new(coll_req, self.req_completed.clone(), arrays);
        let err = unsafe { ucc_collective_post(req.req_handle) };
        Error::from_status(err)?;
        Ok(req)
    }

    pub(crate) fn allreduce<T: 'static>(
        &self,
        buff: &[T],
        res: &mut [T],
        op: AllReduceOp,
    ) -> Result<UccRequest, Error> {
        let allreduce_args = generate_coll_args::<T>(
            buff,
            res,
            ucc_coll_type_t_UCC_COLL_TYPE_ALLREDUCE,
            None,
            Some(op),
        );
        self.post_coll_req(allreduce_args)
    }

    pub(crate) fn allreduce_inplace<T: 'static>(
        &self,
        res: &mut [T],
        op: AllReduceOp,
    ) -> Result<UccRequest, Error> {
        self.post_coll_req(generate_allreduce_inplace_args(res, op))
    }

    pub(crate) fn allgather<T: 'static>(
        &self,
        buff: &[T],
        res: &mut [T],
    ) -> Result<UccRequest, Error> {
        let allgather_args = generate_coll_args::<T>(
            buff,
            res,
            ucc_coll_type_t_UCC_COLL_TYPE_ALLGATHER,
            None,
            None,
        );
        self.post_coll_req(allgather_args)
    }

    // pub(crate) fn barrier(&self) -> Result<UccRequest, Error> {
    //     let barrier_args = generate_coll_args::<i32>(&[], &mut [], ucc_coll_type_t_UCC_COLL_TYPE_BARRIER, None, None);
    //     self.post_coll_req(barrier_args)
    // }

    /// Broadcast of the `len` `T`s at `buf` (the source on the root, the destination elsewhere; UCC's BCAST works in
    /// place, so source and destination are the same buffer).
    ///
    /// # Safety
    /// `buf` must be valid for reads and writes of `len` `T`s until the returned request completes, and no reference to
    /// that memory may be used meanwhile.
    pub(crate) unsafe fn broadcast<T: 'static>(
        &self,
        buf: *mut T,
        len: usize,
        root: usize,
    ) -> Result<UccRequest, Error> {
        let bcast_args = generate_coll_args_raw::<T>(
            buf.cast_const(),
            len,
            buf,
            len,
            ucc_coll_type_t_UCC_COLL_TYPE_BCAST,
            Some(root),
            None,
        );
        self.post_coll_req(bcast_args)
    }

    /// Reduce of `buff` into the `res_len` `T`s at `res` on `root`. On a non-root PE UCC ignores the destination, and
    /// the caller may pass `buff`'s own address.
    ///
    /// # Safety
    /// `buff` must stay valid and unmodified, and `res` valid for writes of `res_len` `T`s, until the returned request
    /// completes; no reference to `res`'s memory may be used meanwhile unless it is `buff` on a non-root PE.
    pub(crate) unsafe fn reduce<T: 'static>(
        &self,
        buff: &[T],
        res: *mut T,
        res_len: usize,
        root: usize,
        op: AllReduceOp,
    ) -> Result<UccRequest, Error> {
        let reduce_args = generate_coll_args_raw::<T>(
            buff.as_ptr(),
            buff.len(),
            res,
            res_len,
            ucc_coll_type_t_UCC_COLL_TYPE_REDUCE,
            Some(root),
            Some(op),
        );
        self.post_coll_req(reduce_args)
    }

    /// Gather of `buff` into the `res_len` `T`s at `res` on `root`; as [`Self::reduce`] for a non-root PE.
    ///
    /// # Safety
    /// As for [`Self::reduce`].
    pub(crate) unsafe fn gather<T: 'static>(
        &self,
        buff: &[T],
        res: *mut T,
        res_len: usize,
        root: usize,
    ) -> Result<UccRequest, Error> {
        let gather_args = generate_coll_args_raw::<T>(
            buff.as_ptr(),
            buff.len(),
            res,
            res_len,
            ucc_coll_type_t_UCC_COLL_TYPE_GATHER,
            Some(root),
            None,
        );
        self.post_coll_req(gather_args)
    }

    /// This UCC build offers Scatterv but not Scatter, so scatter is Scatterv with equal counts: every rank
    /// receives `res.len()` elements and rank i's chunk starts at `i * res.len()` in the root's buffer.
    pub(crate) fn scatter<T: 'static>(
        &self,
        buff: &[T],
        res: &mut [T],
        root: usize,
    ) -> Result<UccRequest, Error> {
        let per_rank = res.len() as u64;
        let counts = vec![per_rank; self.params.pes.len()];
        let displacements: Vec<u64> = (0..counts.len() as u64).map(|i| i * per_rank).collect();
        let mut scatterv_args = generate_coll_args::<T>(
            buff,
            res,
            ucc_coll_type_t_UCC_COLL_TYPE_SCATTERV,
            Some(root),
            None,
        );
        scatterv_args.mask = ucc_coll_args_field_UCC_COLL_ARGS_FIELD_FLAGS as u64;
        scatterv_args.flags = (ucc_coll_args_flags_t_UCC_COLL_ARGS_FLAG_COUNT_64BIT
            | ucc_coll_args_flags_t_UCC_COLL_ARGS_FLAG_DISPLACEMENTS_64BIT)
            as u64;
        scatterv_args.src.info_v = ucc_coll_buffer_info_v_t {
            buffer: buff.as_ptr() as *mut ::std::os::raw::c_void,
            counts: counts.as_ptr().cast_mut(),
            displacements: displacements.as_ptr().cast_mut(),
            datatype: rust_type_to_ucc_dtype::<T>(),
            mem_type: ucc_memory_type_UCC_MEMORY_TYPE_HOST,
        };
        self.post_coll_req_keeping(scatterv_args, vec![counts, displacements])
    }

    pub(crate) fn reduce_scatter<T: 'static>(
        &self,
        buff: &[T],
        res: &mut [T],
        op: AllReduceOp,
    ) -> Result<UccRequest, Error> {
        let reduce_scatter_args = generate_coll_args::<T>(
            buff,
            res,
            ucc_coll_type_t_UCC_COLL_TYPE_REDUCE_SCATTER,
            None,
            Some(op),
        );
        self.post_coll_req(reduce_scatter_args)
    }
}

impl Drop for UccTeam {
    fn drop(&mut self) {
        // SAFETY: `self.handle` was created by `ucc_team_create_post` and is destroyed exactly once, here.
        unsafe { ucc_team_destroy(self.handle) };
    }
}

/// # Safety
/// `allgather_info` must point to a live `UccTeamParams`, and `src_buf`/`recv_buf` must be valid for `size` and
/// `size * pes.len()` bytes respectively (as UCC guarantees for an OOB allgather callback).
///
/// Every mode finishes the allgather before returning (the request handle is left untouched), so UCC's
/// [`req_test`] may poll it any number of times and always sees it complete, and [`req_free`] has nothing to free.
unsafe extern "C" fn oob_collective(
    src_buf: *mut ::std::os::raw::c_void,
    recv_buf: *mut ::std::os::raw::c_void,
    size: usize,
    allgather_info: *mut ::std::os::raw::c_void,
    _request: *mut *mut ::std::os::raw::c_void,
) -> ucc_status_t {
    // SAFETY: UCC hands back the `coll_info` pointer it was given, a `UccTeamParams` boxed in the context or team.
    let params = unsafe { &*(allgather_info as *const UccTeamParams) };
    let Some(my_team_idx) = params.pes.iter().position(|&pe| pe == params.my_pe) else {
        return ucc_status_t_UCC_ERR_INVALID_PARAM;
    };
    let n = params.pes.len();
    let Some(total) = size.checked_mul(n) else {
        return ucc_status_t_UCC_ERR_INVALID_PARAM;
    };
    // SAFETY: UCC passes a receive buffer of `size` bytes per team member (function contract).
    let dst_addr = unsafe { std::slice::from_raw_parts_mut(recv_buf.cast::<u8>(), total) };
    // SAFETY: UCC passes a source buffer of `size` bytes (function contract).
    let src_buf = unsafe { std::slice::from_raw_parts(src_buf as *const u8, size) };

    let seq = OOB_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let t0 = std::time::Instant::now();
    let (used, status) = match oob_mode() {
        OobMode::Pmi => match world_pmi(params) {
            Some(pmi) => (
                OobMode::Pmi,
                oob_allgather_pmi(pmi, seq, my_team_idx, src_buf, dst_addr),
            ),
            None => (
                OobMode::Root,
                oob_allgather_root(params, my_team_idx, src_buf, dst_addr, size),
            ),
        },
        OobMode::Ring => (
            OobMode::Ring,
            oob_allgather_ring(params, my_team_idx, seq, src_buf, dst_addr, size),
        ),
        OobMode::Root => (
            OobMode::Root,
            oob_allgather_root(params, my_team_idx, src_buf, dst_addr, size),
        ),
    };
    let elapsed = t0.elapsed();
    {
        use std::sync::atomic::Ordering::Relaxed;
        OOB_CALLS.fetch_add(1, Relaxed);
        OOB_BYTES.fetch_add(total, Relaxed);
        OOB_NANOS.fetch_add(
            u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
            Relaxed,
        );
    }
    tracing::debug!(
        target: "ucc_oob",
        "UCC_OOB pe={} seq={seq} mode={} pes={n} size={size} bytes={total} secs={:.6} status={status}",
        params.my_pe,
        used.name(),
        elapsed.as_secs_f64()
    );
    status
}

/// The PMI session of `params`, if its `pes` are the whole job in rank order (a PMI fence is job-wide, so only a
/// world-sized team can use it).
fn world_pmi(params: &UccTeamParams) -> Option<&dyn pmi::pmi::Pmi> {
    let pmi = params.pmi.as_deref()?;
    let pes = &params.pes;
    let world = pmi.ranks().len() == pes.len() && pes.iter().enumerate().all(|(i, &pe)| i == pe);
    world.then_some(pmi)
}

/// Raw bytes per PMI value. The PMI layer stores values hex-encoded (two characters a byte, plus a NUL), and PMI-2's
/// value limit is 1024 characters (`PMI2_MAX_VALLEN`), so at most 511 raw bytes fit; 448 leaves a margin. PMIx has no
/// such small limit, but one chunk size keeps the key layout the same on every PMI.
const PMI_OOB_CHUNK: usize = 448;
/// The first value of a PE's block starts with this header: the chunk count and the block size (u32 each, LE).
const PMI_OOB_HEADER: usize = 8;

/// The PMI key of chunk `chunk` of OOB allgather `seq`. The PMI layer prefixes keys with the putting PE, so the full
/// key is unique per PE, allgather and chunk.
fn pmi_oob_key(seq: u64, chunk: usize) -> String {
    format!("ucc-oob-{seq}-{chunk}")
}

/// OOB allgather over the process manager's key-value store: every PE puts its block (in chunks, the first one led by
/// [`PMI_OOB_HEADER`]), one PMI fence (`exchange`) publishes them, and every PE gets every other PE's chunks into that
/// PE's offset in `dst`. Every PE puts the same number of chunks (UCC's `size` is the same on all), which matters on
/// PMI-2, where every put is itself a fence.
fn oob_allgather_pmi(
    pmi: &dyn pmi::pmi::Pmi,
    seq: u64,
    me: usize,
    src: &[u8],
    dst: &mut [u8],
) -> ucc_status_t {
    let size = src.len();
    let n = dst.len().checked_div(size).unwrap_or(0);
    let payload_len = PMI_OOB_HEADER + size;
    let chunks = payload_len.div_ceil(PMI_OOB_CHUNK);
    let (Ok(chunks32), Ok(size32)) = (u32::try_from(chunks), u32::try_from(size)) else {
        return ucc_status_t_UCC_ERR_INVALID_PARAM;
    };
    let mut payload = Vec::with_capacity(payload_len);
    payload.extend_from_slice(&chunks32.to_le_bytes());
    payload.extend_from_slice(&size32.to_le_bytes());
    payload.extend_from_slice(src);
    let fail = |what: &str, e: pmi::pmi::PmiError| {
        eprintln!("lamellar: UCC OOB allgather {seq} over PMI: {what} failed: {e:?}");
        ucc_status_t_UCC_ERR_NO_MESSAGE
    };
    for (c, chunk) in payload.chunks(PMI_OOB_CHUNK).enumerate() {
        if let Err(e) = pmi.put(&pmi_oob_key(seq, c), chunk) {
            return fail("put", e);
        }
    }
    if let Err(e) = pmi.exchange() {
        return fail("fence", e);
    }
    let mut block = Vec::with_capacity(payload_len);
    for pe in 0..n {
        let out = &mut dst[pe * size..(pe + 1) * size];
        if pe == me {
            out.copy_from_slice(src);
            continue;
        }
        block.clear();
        for c in 0..chunks {
            match pmi.get(&pmi_oob_key(seq, c), &pe) {
                Ok(v) => block.extend_from_slice(&v),
                Err(e) => return fail(&format!("get of PE {pe} chunk {c}"), e),
            }
        }
        let header_ok = block.len() == payload_len
            && block[..4] == chunks32.to_le_bytes()
            && block[4..PMI_OOB_HEADER] == size32.to_le_bytes();
        if !header_ok {
            eprintln!(
                "lamellar: UCC OOB allgather {seq} over PMI: PE {pe} sent {} bytes (header {:?}), expected {payload_len} \
                 ({chunks} chunks of a {size}-byte block); is LAMELLAR_UCC_OOB the same on every PE?",
                block.len(),
                &block[..block.len().min(PMI_OOB_HEADER)]
            );
            return ucc_status_t_UCC_ERR_NO_MESSAGE;
        }
        out.copy_from_slice(&block[PMI_OOB_HEADER..]);
    }
    ucc_status_t_UCC_OK
}

/// Bytes at the start of the OOB allocation that hold the ring's step flags: one u32 per step (N-1) for each allgather
/// parity, rounded up to 8 so the data that follows stays aligned.
fn ring_flags_bytes(num_pes: usize) -> usize {
    (2 * num_pes.saturating_sub(1) * std::mem::size_of::<u32>()).next_multiple_of(8)
}

/// The value the ring writes into its step flags in allgather `seq`: never `u32::MAX`, the fill the flags start at.
fn ring_epoch(seq: u64) -> u32 {
    let e = u32::try_from(seq & u64::from(u32::MAX))
        .unwrap_or_default()
        .wrapping_add(1);
    if e == u32::MAX { 0 } else { e }
}

/// Reads the ring flag at byte `offset` (4-aligned) with an acquire load, as [`oob_load`] does for a byte.
fn ring_flag_load<A: UccOobAlloc + ?Sized>(alloc: &A, offset: usize) -> u32 {
    let p = oob_range(alloc, offset, std::mem::size_of::<u32>());
    #[expect(
        clippy::cast_ptr_alignment,
        reason = "the caller checks that the allocation start is 4-aligned, and offset is a multiple of 4"
    )]
    let p = p.cast::<u32>();
    // SAFETY: `p` is 4 live bytes of the allocation (bounds-checked above), 4-aligned (the allocation start is checked
    // by the caller and `offset` is a multiple of 4), and only reached through these helpers, as in `oob_load`.
    let v = unsafe { std::sync::atomic::AtomicU32::from_ptr(p) }
        .load(std::sync::atomic::Ordering::Acquire);
    u32::from_le(v)
}

/// Ring allgather over the OOB allocation. In step `s` (0..N-1) each PE puts block `(me - s) mod N` (its own at step 0,
/// then the block it received in the step before) to its right neighbour, at that block's final offset in the
/// neighbour's data area, flushes, and then puts the epoch into the neighbour's flag for step `s`; it then waits for its
/// own flag of step `s` and copies the block that arrived, `(me - 1 - s) mod N`, to `dst`. The result is the same bytes
/// at the same offsets as the root path.
///
/// Layout of each PE's local bytes: [`ring_flags_bytes`] of flags (u32 per step, for parity 0 then parity 1), then two
/// data areas of equal, fixed size (half of the rest each), one per allgather parity, each holding N blocks. A
/// neighbour can be at most one allgather ahead (it cannot finish allgather `k + 1` before this PE has sent its own
/// block in it), so it never writes the area or the flags this PE is still reading, and flags carry the epoch of their
/// allgather, so nothing needs re-arming between allgathers.
fn oob_allgather_ring(
    params: &UccTeamParams,
    me: usize,
    seq: u64,
    src: &[u8],
    dst: &mut [u8],
    size: usize,
) -> ucc_status_t {
    let n = params.pes.len();
    dst[me * size..(me + 1) * size].copy_from_slice(src);
    if n == 1 || size == 0 {
        return ucc_status_t_UCC_OK;
    }
    let Some(alloc) = params.ucx_alloc.as_ref() else {
        return ucc_status_t_UCC_ERR_INVALID_PARAM;
    };
    let alloc = alloc.as_ref();
    let flags = ring_flags_bytes(n);
    // Each parity's data area starts at a fixed offset, half-way through the bytes after the flags: the blocks of
    // consecutive allgathers differ in size, so an area placed by `size` would overlap the other parity's.
    let half = alloc.flags_len().saturating_sub(flags) / 2;
    let need = n.checked_mul(size);
    if need.is_none_or(|need| need > half) {
        eprintln!(
            "lamellar: the UCC OOB ring needs {need:?} bytes per data area for {n} PEs x {size} bytes but the OOB \
             buffer has {half} (two areas after {flags} flag bytes); raise LAMELLAR_UCC_OOB_INIT_BUFFER_SIZE"
        );
        return ucc_status_t_UCC_ERR_NO_MEMORY;
    }
    if !(alloc.flags_ptr() as usize).is_multiple_of(std::mem::align_of::<u32>()) {
        return ucc_status_t_UCC_ERR_INVALID_PARAM;
    }
    let parity = usize::from(seq % 2 == 1);
    let data = flags + parity * half;
    let flag_of = |step: usize| (parity * (n - 1) + step) * std::mem::size_of::<u32>();
    let epoch = ring_epoch(seq);
    let epoch_bytes = epoch.to_le_bytes();
    let right = params.pes[(me + 1) % n];
    for step in 0..n - 1 {
        let send = (me + n - step) % n;
        // SAFETY: the put is blocking (the source is reusable when it returns), and the source is a live subslice of
        // `dst`; the target range is the right neighbour's data area for this parity, which it reads only after the
        // flag below (bounds checked against `flags_len` above, the same on every PE).
        unsafe {
            alloc.put_u8(
                right,
                data + send * size,
                &dst[send * size..(send + 1) * size],
                true,
                false,
            );
        }
        // A blocking put is complete locally, not at the target: flush, so the data lands before the flag.
        alloc.wait_rma();
        // SAFETY: blocking put of a live local array to the neighbour's flag for this step.
        unsafe { alloc.put_u8(right, flag_of(step), &epoch_bytes, true, false) };
        // F1: progress while waiting, the left neighbour's puts may need this PE's progress (AM-emulated RMA).
        while ring_flag_load(alloc, flag_of(step)) != epoch {
            alloc.progress();
            std::thread::yield_now();
        }
        let recv = (me + n - 1 - step) % n;
        // SAFETY: the left neighbour wrote this block and flushed it before setting the flag just seen, and does not
        // write this parity's area again before this PE has finished this allgather (see the function doc).
        unsafe {
            oob_read(
                alloc,
                data + recv * size,
                &mut dst[recv * size..(recv + 1) * size],
            )
        };
    }
    // the flag puts were blocking; flush anyway so nothing of this allgather is outstanding when UCC gets the result
    alloc.wait_rma();
    ucc_status_t_UCC_OK
}

/// The original OOB allgather: every PE flags the team's first PE, which gets every block in turn and puts the
/// gathered buffer back to every PE. Flags must be `u8::MAX` on entry (the lamellae fill the buffer between barriers).
fn oob_allgather_root(
    params: &UccTeamParams,
    my_team_idx: usize,
    src_buf: &[u8],
    dst_addr: &mut [u8],
    size: usize,
) -> ucc_status_t {
    if my_team_idx == 0 {
        let alloc = params.ucx_alloc.as_ref().unwrap();
        for i in 1..params.pes.len() {
            // println!("PE[{}]: Waiting for PE: {}", params.my_pe, i);
            // F1: progress, not just flush, while waiting: with AM-emulated RMA the peers' flag puts to this PE (and
            // the earlier steps of their own bootstrap) complete only inside this PE's progress.
            while oob_load(alloc.as_ref(), i) == u8::MAX {
                alloc.progress();
                std::thread::yield_now();
            }
            // println!("PE[{}]: Done Waiting for PE: {}", params.my_pe, i);
        }
        // println!("PE[{}]: Putting data to self", params.my_pe);
        // SAFETY: src_buf is a live slice of `size` bytes and remains valid for the (non-blocking) put to self at offset 1 within the allocation.
        unsafe {
            alloc.put_u8(params.my_pe, 1, src_buf, false, false);
        }
        // println!("PE[{}]: Done Putting data to self", params.my_pe);
        // alloc.wait_all();

        for (i, pe) in params.pes.iter().enumerate() {
            // println!("PE[{}]: Getting from PE: {}", params.my_pe, i);

            // SAFETY: the get is blocking and dst is a live, exclusively borrowed `size`-byte subslice of recv_buf, so it is valid for the whole transfer.
            unsafe {
                alloc.get_u8(*pe, 1, true, &mut dst_addr[i * size..(i + 1) * size]);
            }
            // println!("PE[{}]: Done getting from PE: {}", params.my_pe, i);
        }
        // alloc.wait_all();

        let one = [1u8];
        for (i, pe) in params.pes.iter().skip(1).enumerate() {
            // root re-arms the flag for PE i+1 in its own local bytes
            oob_store(alloc.as_ref(), i + 1, u8::MAX);
            // println!("PE[{}]: Putting data to PE: {}", params.my_pe, pe);
            // must complete before the "done" flag put below, else remote may
            // read the flag and consume stale data (races at high PE counts)
            // SAFETY: the put is blocking and dst_addr is a live slice, so the source stays valid until the put completes.
            unsafe {
                alloc.put_u8(*pe, 1, dst_addr, true, false);
            }
            // println!("PE[{}]: Done data Putting  to PE: {}", params.my_pe, pe);
        }
        // `put_u8(.., blocking = true, managed = false)` returns once the source buffer is reusable (local completion), not once the data is
        // visible at the target; at 512 PEs a "done" flag below overtook the data and a peer read the 0xFF fill (an address length of
        // SIZE_MAX, "failed to allocate -512 bytes for addr storage"). Flush every worker so the data puts are complete before any flag.
        alloc.wait_rma();

        for pe in params.pes.iter().skip(1) {
            // println!("PE[{}]: Putting done to PE: {}", params.my_pe, pe);
            // SAFETY: `one` is a live local array; the put is non-blocking and `one` is not dropped until the end of this fn's else/if block (code assumes the put has been consumed by then).
            unsafe {
                alloc.put_u8(*pe, 0, &one, false, false);
            }
            // println!("PE[{}]: Done Putting done to PE: {}", params.my_pe, pe);
        }
        // These puts are non-blocking and unmanaged, and their source `one` is a stack array that is dropped when this
        // function returns. Flush them first, so no put is still reading `one` after it is gone.
        alloc.wait_rma();
    } else {
        let alloc = params.ucx_alloc.as_ref().unwrap();
        // println!("PE[{}]: Putting data to self", params.my_pe);
        // SAFETY: bytes 1.. of this PE's allocation are written by root only after this PE's flag put below.
        unsafe { oob_write(alloc.as_ref(), 1, src_buf) };
        // println!("PE[{}]: Done Putting data to self", params.my_pe);
        let one = [1u8];
        // println!("PE[{}]: Putting data to Root", params.my_pe);
        // SAFETY: `one` is a live local array; the put is non-blocking and the code assumes it completes before `one` goes out of scope.
        unsafe {
            alloc.put_u8(params.pes[0], my_team_idx, &one, false, false);
        }
        // println!("PE[{}]: Done Putting data to Root", params.my_pe);
        // println!("PE[{}]: Waiting data from root", params.my_pe);
        // F1: progress while waiting. The root's gets of this PE's data and its puts into this PE are served by this
        // PE's progress when UCX emulates RMA with active messages; a flush with nothing outstanding does not progress.
        while oob_load(alloc.as_ref(), 0) == u8::MAX {
            alloc.progress();
            std::thread::yield_now();
        }
        // The flag put of `one` above must be complete before `one` goes out of scope (the loop no longer flushes).
        alloc.wait_rma();
        // println!("PE[{}]: Done waiting data from root", params.my_pe);
        oob_store(alloc.as_ref(), 0, u8::MAX);
        // SAFETY: root's data puts to bytes 1.. completed (it flushed them) before its flag put that ended the wait
        // above, and root writes nothing more here until the next bootstrap step.
        unsafe { oob_read(alloc.as_ref(), 1, dst_addr) };
    }
    ucc_status_t_UCC_OK
}

unsafe extern "C" fn req_test(_request: *mut ::std::os::raw::c_void) -> ucc_status_t {
    ucc_status_t_UCC_OK
}

unsafe extern "C" fn req_free(_request: *mut ::std::os::raw::c_void) -> ucc_status_t {
    ucc_status_t_UCC_OK
}

#[allow(missing_docs)]
#[repr(i8)]
#[derive(thiserror::Error, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    #[error("Operation in progress")]
    Inprogress,
    #[error("Operation initialized")]
    Initialized,
    #[error("Not supported")]
    NotSupported,
    #[error("Function not implemented")]
    NotImplemented,
    #[error("Invalid parameter")]
    InvalidParam,
    #[error("Out of memory")]
    NoMemory,
    #[error("Out of resources")]
    NoResource,
    #[error("No messages")]
    NoMessage,
    #[error("Not found")]
    NotFound,
    #[error("Operation timed out")]
    Timeout,
    #[error("IO error")]
    IoError,
    #[error("Unknown error")]
    Unknown,
}

impl Error {
    #[expect(non_upper_case_globals)]
    pub(crate) fn from_error(status: ucc_status_t) -> Self {
        debug_assert_ne!(status, ucc_status_t_UCC_OK);
        match status {
            ucc_status_t_UCC_INPROGRESS => Self::Inprogress,
            ucc_status_t_UCC_OPERATION_INITIALIZED => Self::Initialized,
            ucc_status_t_UCC_ERR_NOT_SUPPORTED => Self::NotSupported,
            ucc_status_t_UCC_ERR_NOT_IMPLEMENTED => Self::NotImplemented,
            ucc_status_t_UCC_ERR_INVALID_PARAM => Self::InvalidParam,
            ucc_status_t_UCC_ERR_NO_MEMORY => Self::NoMemory,
            ucc_status_t_UCC_ERR_NO_RESOURCE => Self::NoResource,
            ucc_status_t_UCC_ERR_NO_MESSAGE => Self::NoMessage,
            ucc_status_t_UCC_ERR_NOT_FOUND => Self::NotFound,
            ucc_status_t_UCC_ERR_TIMED_OUT => Self::Timeout,
            ucc_status_t_UCC_ERR_IO_ERROR => Self::IoError,
            _ => Self::Unknown,
        }
    }

    pub(crate) fn from_status(status: ucc_status_t) -> Result<(), Self> {
        if status == ucc_status_t_UCC_OK {
            Ok(())
        } else {
            Err(Self::from_error(status))
        }
    }
}
