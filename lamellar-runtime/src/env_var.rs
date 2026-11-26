//! Lamellar uses a number of environment variables to configure its behavior
//! the following variables are supported along with a brief description and default value
//!
//! - `LAMELLAR_BACKEND` - the backend used during execution. Note that if a backend is explicitly set in the world builder, this variable is ignored.
//!     - possible values
//!         - `local` -- default (if none of `enable-rofi-c`, `enable-libfabric`, `enable-libfabric-basic`, `enable-libfabric-safe-basic`, `enable-ucx` or `enable-ucx-basic` features are active)
//!         - `shmem` -- single node, multi process; zero-copy mailbox over a universal-address shared heap. Always compiled in, never the default
//!         - `shmem-dist-emu` -- single node, multi process; the command-queue active message path of the network backends, for emulating a distributed run on one node. Always compiled in, never the default
//!         - `libfabric` -- only available with the `enable-libfabric` feature; default if active, checked first
//!         - `rofi_c`  -- only available with the `enable-rofi-c` feature; default if active and `enable-libfabric` is not
//!         - `libfabric-basic` -- only available with the `enable-libfabric-basic` feature; default if active and neither `enable-libfabric` nor `enable-rofi-c` are
//!         - `libfabric-safe-basic` -- only available with the `enable-libfabric-safe-basic` feature; default if active and none of `enable-libfabric`, `enable-rofi-c`, `enable-libfabric-basic` are
//!         - `ucx` -- only available with the `enable-ucx` feature; default if active and none of `enable-libfabric`, `enable-rofi-c`, `enable-libfabric-basic`, `enable-libfabric-safe-basic` are
//!         - `ucx-basic` -- only available with the `enable-ucx-basic` feature; default if active and none of `enable-libfabric`, `enable-rofi-c`, `enable-libfabric-basic`, `enable-libfabric-safe-basic`, `enable-ucx` are
//! - `LAMELLAR_EXECUTOR` - the executor used during execution. Note that if a executor is explicitly set in the world builder, this variable is ignored.
//!     - possible values
//!         - `lamellar` -- default, work stealing backend
//!         - `smol` -- alternative backend built on the smol `async-executor` (the deprecated name `async_std` is still accepted as an alias)
//!         - `tokio` -- only available with the `tokio-executor` feature in which case it is the default executor
//! - `LAMELLAR_BATCHER` - selects how small active messages are batched for remote operations
//!     - possible values
//!         - `auto` -- default, `stream` on the shmem backend, `adaptive` everywhere else
//!         - `simple` -- active messages are only batched based on the PE they are sent to
//!         - `direct` -- stages batched messages into a local Vec before copying into transport buffers at flush time
//!         - `team_am` -- active messages are batched hierarchically based on the remote PE, team sending the message, and AM id
//!         - `adaptive` -- per-PE staging buffer, sent inline when the PE has no send in flight, otherwise coalesced until it completes
//!         - `stream` -- `adaptive`, but small records go straight into a per-PE-pair byte ring (shmem only, falls back to staging elsewhere)
//! - `LAMELLAR_THREADS` - The number of worker threads used within a lamellar PE, defaults to [std::thread::available_parallelism] if available or else 4
//! - `LAMELLAR_HEAP_SIZE` - Specify the initial size of the Runtime "RDMAable" memory pool. Defaults to 4GB
//!     - Internally, Lamellar utilizes memory pools of RDMAable memory for Runtime data structures (e.g. [Darcs][crate::Darc],
//!       [OneSidedMemoryRegion][crate::memregion::OneSidedMemoryRegion],etc), aggregation buffers, and message queues.
//!     - Note: when running multiple PEs on a single system, the total allocated memory for the pools would be equal to `LAMELLAR_HEAP_SIZE * number of processes`
//! - `LAMELLAR_HEAP_MODE` - Specify whether the heap will be allocated statically or dynamically
//!     - possible values
//!         - `static`
//!         - `dynamic` -- default, Additional memory pools are dynamically allocated across the system as needed.
//!           This can be a fairly expensive operation (as the operation is synchronous across all PEs) so the runtime
//!           will print a message at the end of execution with how many additional pools were allocated.
//!              - if you find you are dynamically allocating new memory pools, try setting `LAMELLAR_HEAP_SIZE` to a larger value
//! - `LAMELLAR_RDMA_STAGING` - (libfabric, libfabric-basic, libfabric-safe-basic, ucx and ucx-basic backends)
//!   stage heap-backed RDMA local buffers through pre-registered memory so the provider never registers them on the
//!   fly. Default: true. Setting it to false restores the provider's on-the-fly registration (slow for UCX, and subject
//!   to MR-cache staleness with reused heap memory for libfabric).
//!     - `LAMELLAR_RDMA_STAGING_MIN` / `LAMELLAR_RDMA_STAGING_MAX` - the range of buffer sizes in bytes that are staged
//!       through the shared pool. Defaults: ucx and ucx-basic 512 B and 1 MiB (smaller buffers are copied by UCX itself;
//!       larger ones are registered by UCX for the transfer because the extra copy costs more than the registration);
//!       libfabric backends 1 B and 16 MiB (larger buffers are staged in an exact-size block of the runtime heap).
//!     - `LAMELLAR_RDMA_STAGING_POOL` - the most registered memory in bytes the staging pool may hold. Default: ucx and
//!       ucx-basic 256 MiB; libfabric backends half of `LAMELLAR_HEAP_SIZE`
//! - `LAMELLAR_DEADLOCK_WARNING_TIMEOUT` - the timeout in seconds before a deadlock warning is printed. Defaults to 600, set to 0 to disable. Note this does not cause your application to terminate
//! - `LAMELLAR_AM_GROUP_BATCH_SIZE` - The maximum number of sub messages that will be sent in a single AMGroup Active Message, default: 10000
//! - `LAMELLAR_BLOCKING_CALL_WARNING` - flag used to print warnings when users call barriers on worker threads. Default: true
//! - `LAMELLAR_DROPPED_UNUSED_HANDLE_WARNING` - flag used to print warnings when users drop active message handles without awaiting, spawning, or blocking on them. Default:
//! - `LAMELLAR_UNSPAWNED_TASK_WARNING` - flag used to print warnings when users attempt to call wait_all while there are tasks that have not been spawned. Default: true
//! - `LAMELLAR_BARRIER_DISSEMINATION_FACTOR` - (Experimental) The dissemination factor for the n-way barrier, default: 2
//! - `LAMELLAR_BATCH_OP_THREADS` - the number of threads used to initiate batched operations, defaults to 1/2 LAMELLAR_THREADS (it was 1/4, which left a single task packing a whole batch at 4 threads per PE)
//! - `LAMELLAR_ARRAY_INDEX_SIZE` - specify static or dynamic array index size
//!     - possible values
//!         - `static` -- constant usize indices
//!         - `dynamic` -- default, only uses as large an int as necessary to index the array, bounded by the max number of elements on any PE.
//! - `LAMELLAR_AM_SIZE_THRESHOLD` - the threshold for an activemessage (in bytes) on whether it will be sent directly or aggregated, default: 100000
//! - `LAMELLAR_SCALAR_INLINE_THRESHOLD` - the threshold (in bytes) below which a scalar (POD) array batch-op payload is inlined
//!   directly into its active message instead of being allocated from the RDMAable memory pool and fetched via a GET, default: 524288
//! - `LAMELLAR_ROFI_PROVIDER` - the provider for the rofi backend (only used with the rofi backend), default: the provider ROFI
//!   was built for. That is "cxi" when libfabric has the CXI provider (rdma/fi_cxi_ext.h is installed), the `rofi-cxi` feature is
//!   on (e.g. `enable-rofi-c-cxi-pmix`) or `ROFI_OFI_PROVIDER=cxi` was set at build time, otherwise "verbs". The build itself is
//!   not changed by this setting
//! - `LAMELLAR_ROFI_DOMAIN` - the domain for the rofi backend (only used with the rofi backend), default: ""
//! - `LAMELLAR_DISABLE_ON_NODE_SHMEM` - set to true or 1 to disable same-node shared-memory fast path (UCX/libfabric), default: false
//! - `LAMELLAR_ON_NODE_SHM_BACKING` - how the same-node segments of the UCX/libfabric backends (and the `shmem-dist-emu` backend) are
//!   backed, default: `xpmem` when lamellar was built with the `enable-xpmem` feature (on by default) and `/dev/xpmem` is usable on the
//!   node, otherwise `posix` for each segment that fits (the segment size times the PEs of the node within three quarters of the
//!   `/dev/shm` capacity) and `memfd` for the rest
//!     - possible values
//!         - `xpmem` -- every PE exports its own anonymous memory with xpmem and its same-node peers attach it
//!         - `memfd` -- anonymous in-memory files, mapped by the peers through `/proc/<pid>/fd` (not limited by the size of `/dev/shm`)
//!         - `posix` -- `shm_open` segments under `/dev/shm`
//! - `LAMELLAR_SHMEM_LAYOUT` - the layout of the plain `shmem` backend's allocations, default: `perpe` (every PE owns a segment of its
//!   own, in memfd memory, and the others attach it); `shared` puts the data of every PE of an allocation in one segment, which
//!   is slower to first-touch (the page allocation of one shared file serializes). With `perpe`, `LAMELLAR_ON_NODE_SHM_BACKING=xpmem`
//!   uses xpmem regions instead of memfd segments
//! - `LAMELLAR_SHMEM_BACKING` - the backing of the `shmem` backend's symmetric heap: `tmpfs` (default) or `xpmem`
//!   (anonymous memory exported with xpmem; measured slower than tmpfs for bulk remote reads)
//! - `LAMELLAR_CMD_QUEUE` - selects the command queue protocol variant
//!     - possible values
//!         - `batched` -- GET-based protocol that batches multiple outgoing commands into shared buffers before flushing
//!         - `get` -- default, receiver issues RDMA GET for data
//!         - `geteager` -- GET-based protocol with eager send for small messages
//!         - `getslots` -- GET-based protocol with multiple in-flight slots per PE pair
//!         - `put` -- receiver allocates a buffer, sender PUTs data and completion signal directly
//!         - `putslots` -- PUT-based protocol with multiple in-flight slots per PE pair
//!         - `puteager` -- PUT-based protocol with eager send for small messages
use serde::Deserialize;
use std::sync::OnceLock;

fn default_deadlock_warning_timeout() -> f64 {
    600.0
}

fn default_am_group_batch_size() -> usize {
    10000
}

fn default_dissemination_factor() -> usize {
    2
}

/// D5 progress discipline (`ucx_lamellae`): how many `spin_loop()` iterations a
/// waiter runs before falling back to `yield_now()` when it can't take the worker's
/// progress lock (i.e. someone else is already progressing it).
fn default_ucx_spin() -> usize {
    1000
}

/// `ucx_lamellae`: largest blocking put, in bytes, that is preceded by a `ucp_worker_fence`. 8 covers the
/// 8-byte flag and acknowledgement writes that a program issues after bulk data and a quiet, and nothing larger.
fn default_ucx_fence_put_max() -> usize {
    8
}

/// `ucx_lamellae` D4: UCX workers (shards) per PE. Unset means `clamp(threads_per_pe, 1, 4)`:
/// one worker per executor thread, at most 4. A single-threaded PE gets one worker, since extra workers
/// only add endpoints per peer (every worker connects to every PE at startup): remote atomics were 3.4x
/// slower with 4 workers than with 1 at 16 nodes x 16 PEs x 1 thread. A PE that is alone on its node with
/// many threads issuing small puts does better with more (up to 16), so set this explicitly there.
fn default_ucx_workers() -> Option<usize> {
    None
}

/// `ucx_lamellae` D4: how data-path ops choose a worker. "pe" = by target PE (default,
/// keeps per-peer ordering); "bulk" = transfers of at least `ucx_shard_bulk_bytes` are
/// sharded by issuing thread, everything else stays by target PE.
fn default_ucx_shard_mode() -> String {
    "bulk".to_owned()
}

fn default_ucx_shard_bulk_bytes() -> usize {
    0
}

fn default_backend() -> String {
    // Several backends can be compiled in at once; this is the order in which the default is picked.
    if cfg!(feature = "enable-libfabric") {
        return "libfabric".to_owned();
    } else if cfg!(feature = "enable-rofi-c") {
        return "rofi_c".to_owned();
    } else if cfg!(feature = "enable-libfabric-basic") {
        return "libfabric-basic".to_owned();
    } else if cfg!(feature = "enable-libfabric-safe-basic") {
        return "libfabric-safe-basic".to_owned();
    } else if cfg!(feature = "enable-ucx") {
        return "ucx".to_owned();
    } else if cfg!(feature = "enable-ucx-basic") {
        return "ucx-basic".to_owned();
    } else {
        return "local".to_owned();
    }
}

/// The lamellae backend that will be used if `LAMELLAR_BACKEND` is unset, based on which
/// backend features this build was compiled with.
pub fn compiled_default_backend() -> String {
    default_backend()
}

/// The lamellae backends available in this build, based on which backend features were
/// enabled at compile time. `local`, `shmem` and `shmem-dist-emu` are always available.
pub fn available_backends() -> Vec<&'static str> {
    let mut backends = Vec::new();
    if cfg!(feature = "enable-rofi-c") {
        backends.push("rofi_c");
    }
    if cfg!(feature = "enable-libfabric-basic") {
        backends.push("libfabric-basic");
    }
    if cfg!(feature = "enable-libfabric") {
        backends.push("libfabric");
    }
    if cfg!(feature = "enable-libfabric-safe-basic") {
        backends.push("libfabric-safe-basic");
    }
    if cfg!(feature = "enable-ucx-basic") {
        backends.push("ucx-basic");
    }
    if cfg!(feature = "enable-ucx") {
        backends.push("ucx");
    }
    backends.push("shmem");
    backends.push("shmem-dist-emu");
    backends.push("local");
    backends
}

fn default_executor() -> String {
    cfg_select! {
        feature = "tokio-executor" => { "tokio".to_owned() }
        _ => { "lamellar".to_owned() }
    }
}

fn default_batcher() -> String {
    "auto".to_owned()
}

fn default_threads() -> usize {
    #[cfg(doctest)]
    return 1;
    match std::thread::available_parallelism() {
        Ok(n) => n.into(),
        Err(_) => 4,
    }
}

#[doc(hidden)]
#[derive(Deserialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum HeapMode {
    Static,
    Dynamic,
}

fn default_heap_mode() -> HeapMode {
    HeapMode::Dynamic
}

#[doc(hidden)]
#[derive(Deserialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Alloc {
    Heap,
    Lamellae,
}

fn default_alloc() -> Alloc {
    Alloc::Heap
}

#[doc(hidden)]
#[derive(Deserialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum IndexType {
    Static,
    Dynamic,
}
fn default_array_dynamic_index() -> IndexType {
    IndexType::Dynamic
}

#[doc(hidden)]
#[derive(Deserialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum CmdQueue {
    /// GET-based protocol that batches multiple outgoing commands into shared buffers before flushing
    Batched,
    /// GET-based protocol: receiver GETs data from sender (default)
    Get,
    /// GET-based protocol with eager send for small messages (≤4096 bytes)
    GetEager,
    /// GET-based protocol with N=4 in-flight slots per PE pair
    GetSlots,
    /// PUT-based protocol: receiver allocates buffer, sender PUTs data and completion signal directly
    Put,
    /// PUT-based protocol with N=4 in-flight slots per PE pair
    PutSlots,
    /// PUT-based protocol with eager send for small messages (≤4096 bytes)
    PutEager,
}

fn default_cmd_queue() -> CmdQueue {
    CmdQueue::Get
}

fn default_cmd_buf_len() -> usize {
    50000
}

fn default_cmd_buf_cnt() -> usize {
    2
}

fn default_am_size_threshold() -> usize {
    100000
}

fn default_scalar_inline_threshold() -> usize {
    524288
}

// The provider the bundled ROFI was compiled for (verbs, or cxi when requested or auto-detected by rofi-sys's build
// script); LAMELLAR_ROFI_PROVIDER overrides it at run time.
fn default_rofi_provider() -> String {
    cfg_select! {
        any(feature = "enable-rofi-c", feature = "enable-rofi-c-shared") => { rofisys::OFI_PROVIDER.to_owned() }
        _ => { "verbs".to_owned() }
    }
}

fn default_rofi_domain() -> String {
    "".to_owned()
}

fn deserialize_bool_or_int_to_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    if let Ok(int) = s.parse::<u8>() {
        Ok(Some(int != 0))
    } else if let Ok(bool) = s.parse::<bool>() {
        Ok(Some(bool))
    } else {
        Err(serde::de::Error::custom(format!(
            "invalid boolean value: {}",
            s
        )))
    }
}

fn default_ucc_oob_init_buffer_size() -> usize {
    16 * 1024
}

#[doc(hidden)]
#[derive(Deserialize, Debug)]
pub struct Config {
    /// A general timeout in seconds for various operations which may indicate a deadlock, default: 600.0 seconds
    #[serde(default = "default_deadlock_warning_timeout")]
    pub deadlock_warning_timeout: f64,

    /// The maximum number of sub messages that will be sent in a single AMGroup Active Message, default: 10000
    #[serde(default = "default_am_group_batch_size")]
    pub am_group_batch_size: usize, // am group batch size

    /// The dissemination factor for the n-way barrier, default: 2
    #[serde(default = "default_dissemination_factor")]
    pub barrier_dissemination_factor: usize,

    /// `ucx_lamellae` D5: spin_loop() iterations before yield_now() when a waiter
    /// can't take the worker's progress lock, default: 1000
    #[serde(default = "default_ucx_spin")]
    pub ucx_spin: usize,

    /// `ucx_lamellae`: a blocking put of at most this many bytes is preceded by a `ucp_worker_fence`, so UCX
    /// orders it after the puts issued before it. On InfiniBand with PCIe relaxed ordering (the UCX default on
    /// many systems), a small flag write that follows bulk data to the same peer can otherwise become visible
    /// first, even after a flush that returned. 0 turns the fence off. When this is above 0 and `UCX_FENCE_MODE`
    /// is not set, the fence mode is set to `weak` (the interface-wide fence, which is cheap), because UCX's
    /// default mode is a whole-worker flush. Default: 8
    #[serde(default = "default_ucx_fence_put_max")]
    pub ucx_fence_put_max: usize,

    /// `ucx_lamellae` D4: UCX workers per PE. Data-path RDMA/atomic ops use worker
    /// `LAMELLAR_THREAD_ID % n`; barriers and key exchange stay on worker 0. Clamped to
    /// [1, 16]. Must be identical on every PE. Default: clamp(threads per PE, 4, 16)
    #[serde(default = "default_ucx_workers")]
    pub ucx_workers: Option<usize>,

    /// `ucx_lamellae` D4: worker selection rule. "bulk" (default): transfers of at least
    /// `ucx_shard_bulk_bytes` are sharded by issuing thread (0 = all sizes); "bulkget"/"bulkput"
    /// shard only gets/puts that way; "pe": always by target PE.
    #[serde(default = "default_ucx_shard_mode")]
    pub ucx_shard_mode: String,

    /// `ucx_lamellae` D4: minimum transfer size (bytes) sharded by thread in the thread-sharded
    /// modes. Default: 0 (every size)
    #[serde(default = "default_ucx_shard_bulk_bytes")]
    pub ucx_shard_bulk_bytes: usize,

    /// flag used to print warnings when users call barriers on worker threads. Default: true
    #[serde(deserialize_with = "deserialize_bool_or_int_to_bool", default)]
    pub blocking_call_warning: Option<bool>,

    /// flag used to print warnings when users drop active message handles without awaiting, spawning, or blocking on them. Default: true
    #[serde(deserialize_with = "deserialize_bool_or_int_to_bool", default)]
    pub dropped_unused_handle_warning: Option<bool>,

    /// flag used to print warnings when users attempt to call wait_all while there are tasks that have not been spawned. Default: true
    #[serde(deserialize_with = "deserialize_bool_or_int_to_bool", default)]
    pub unspawned_task_warning: Option<bool>,

    /// The lamellae backend to use
    /// rofi -- multi pe distributed execution, default if rofi feature is turned on
    /// local -- single pe execution, default if rofi feature is turned off
    /// shmem -- multi pe single node execution
    #[serde(default = "default_backend")]
    pub backend: String, //rofi,shmem,local

    /// The executor (thread scheduler) to use, default: 'lamellar' unless the tokio feature is turned on
    #[serde(default = "default_executor")]
    pub executor: String, //lamellar,tokio,smol

    /// The batcher to use, default: 'auto' (stream on shmem, adaptive otherwise)
    #[serde(default = "default_batcher")]
    pub batcher: String,
    #[serde(default = "default_threads")]
    pub threads: usize,
    pub batch_op_threads: Option<usize>, //number of threads used to process array batch ops sending
    pub heap_size: Option<usize>,
    #[serde(default = "default_heap_mode")]
    pub heap_mode: HeapMode,
    #[serde(default = "default_alloc")]
    pub alloc: Alloc,
    #[serde(default = "default_array_dynamic_index")]
    pub array_index_size: IndexType,

    //used internally by the command queues
    #[serde(default = "default_cmd_buf_len")]
    pub cmd_buf_len: usize,
    //used internally by the command queues
    #[serde(default = "default_cmd_buf_cnt")]
    pub cmd_buf_cnt: usize,
    /// Command queue protocol variant: `batched`, `get` (default), `geteager`, `getslots`, `put`, `putslots`, or `puteager`
    #[serde(default = "default_cmd_queue")]
    pub cmd_queue: CmdQueue,

    #[serde(default = "default_am_size_threshold")]
    pub am_size_threshold: usize, //the threshold for an activemessage (in bytes) on whether it will be sent directly or aggregated
    /// Threshold (bytes) below which a scalar array batch-op payload is inlined into its AM instead of using the RDMAable memory pool + GET, default: 524288
    #[serde(default = "default_scalar_inline_threshold")]
    pub scalar_inline_threshold: usize,
    #[serde(default = "default_rofi_provider")]
    pub rofi_provider: String,
    #[serde(default = "default_rofi_domain")]
    pub rofi_domain: String,

    /// Disable same-node shared-memory fast path for UCX/libfabric backends, default: false
    #[serde(deserialize_with = "deserialize_bool_or_int_to_bool", default)]
    pub disable_on_node_shmem: Option<bool>,
    /// libfabric backend: stage heap-backed RDMA local buffers through the pre-registered
    /// runtime memory pool instead of letting the provider register them on the fly, default: true
    #[serde(deserialize_with = "deserialize_bool_or_int_to_bool", default)]
    pub rdma_staging: Option<bool>,
    /// The smallest RDMA local buffer, in bytes, that is staged through registered memory when `LAMELLAR_RDMA_STAGING`
    /// is on. For UCX, below it UCX copies through its own internal buffers, which is cheap. Default: 512 (ucx,
    /// ucx-basic), 1 (libfabric backends)
    #[serde(default)]
    pub rdma_staging_min: Option<usize>,
    /// The largest RDMA local buffer, in bytes, that is staged through the pool. For UCX, above it the extra copy costs
    /// more than letting UCX register the buffer once for the transfer. Default: 1 MiB (ucx, ucx-basic), 16 MiB
    /// (libfabric backends; larger buffers get an exact-size block of the runtime heap)
    #[serde(default)]
    pub rdma_staging_max: Option<usize>,
    /// The most registered memory, in bytes, the staging pool may hold. When it is exhausted the operation falls back to
    /// the caller's own (unregistered) buffer. Default: 256 MiB (ucx, ucx-basic), half of the heap size (libfabric
    /// backends)
    #[serde(default)]
    pub rdma_staging_pool: Option<usize>,
    #[serde(default = "default_ucc_oob_init_buffer_size")]
    pub ucc_oob_init_buffer_size: usize,
}

#[doc(hidden)]
/// Get the current Environment Variable configuration
pub fn config() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| match envy::prefixed("LAMELLAR_").from_env::<Config>() {
        Ok(config) => config,
        Err(error) => panic!("{}", error),
    })
}
