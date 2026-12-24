//! Lamellar uses a number of environment variables to configure its behavior
//! the following variables are supported along with a brief description and default value
//!
//! - `LAMELLAR_BACKEND` - the backend used during execution. Note that if a backend is explicitly set in the world builder, this variable is ignored.
//!     - possible values
//!         - `local` -- default (if none of `enable-rofi-c`, `enable-libfabric`, `enable-libfabric-basic`, `enable-libfabric-safe-basic`, `enable-ucx` or `enable-ucx-basic` features are active)
//!         - `shmem` -- single node, multi process; zero-copy mailbox over a universal-address shared heap. Always compiled in, never the default
//!         - `shmem-dist-emu` -- single node, multi process; the command-queue active message path of the network backends, for emulating a distributed run on one node. Always compiled in, never the default
//!         - `ucx` -- only available with the `enable-ucx` feature; default if active, checked first (since 0.9.2; faster than
//!           `libfabric` over verbs on most fine-grained operations and collectives on InfiniBand)
//!         - `libfabric` -- only available with the `enable-libfabric` feature; default if active and `enable-ucx` is not
//!           (CXI/Slingshot builds normally have no `enable-ucx`, so they still default to `libfabric`)
//!         - `rofi_c`  -- only available with the `enable-rofi-c` feature; default if active and neither `enable-ucx` nor `enable-libfabric` are
//!         - `ucx-basic` -- only available with the `enable-ucx-basic` feature; default if active and none of `enable-ucx`, `enable-libfabric`, `enable-rofi-c` are
//!         - `libfabric-basic` -- **deprecated since 0.9.2, removed in 0.10** (slower than `libfabric`; use `libfabric` instead, it prints a one-time warning); only available with the `enable-libfabric-basic` feature; default only if no other network backend (`ucx`, `libfabric`, `rofi_c`, `ucx-basic`) is compiled in
//!         - `libfabric-safe-basic` -- **deprecated since 0.9.2, removed in 0.10** (slower than `libfabric`; use `libfabric` instead, it prints a one-time warning); only available with the `enable-libfabric-safe-basic` feature; default only if no other network backend (`ucx`, `libfabric`, `rofi_c`, `ucx-basic`, `libfabric-basic`) is compiled in
//! - `LAMELLAR_EXECUTOR` - the executor used during execution. Note that if a executor is explicitly set in the world builder, this variable is ignored.
//!     - possible values
//!         - `lamellar` -- default, work stealing backend
//!         - `single_thread` -- no worker threads: the thread that calls into the runtime runs its tasks (the default of the OpenSHMEM shim)
//!         - `smol` -- alternative backend built on the smol `async-executor` (the deprecated name `async_std` is still accepted as an alias)
//!         - `tokio` -- deprecated (removed in 0.10 unless a user needs it); only available with the `tokio-executor` feature, in which case it is the default executor (with a warning)
//! - `LAMELLAR_BATCHER` - selects how small active messages are batched for remote operations
//!     - possible values
//!         - `auto` -- default, `stream` on the shmem backend, `adaptive` everywhere else
//!         - `simple` -- active messages are only batched based on the PE they are sent to
//!         - `direct` -- stages batched messages into a local Vec before copying into transport buffers at flush time
//!         - `team_am` -- active messages are batched hierarchically based on the remote PE, team sending the message, and AM id
//!         - `adaptive` -- per-PE staging buffer, sent inline when the PE has no send in flight, otherwise coalesced until it completes
//!         - `stream` -- `adaptive`, but small records go straight into a per-PE-pair byte ring (shmem only, falls back to staging elsewhere)
//!         - `vec_simple`, `vec_team_am` -- (experimental) `simple` and `team_am` staging into `Vec`s
//! - `LAMELLAR_ADAPTIVE_HIGH_WATER` - staged bytes beyond which the adaptive batcher's producer sends the buffer itself instead of waiting on the in-flight flusher; it also sets the typical frame size under load, default: 4 MiB (`shmem` 1 MiB, `shmem-dist-emu` and `local` 256 KiB)
//! - `LAMELLAR_AM_INLINE` - the most remote active messages one received frame runs inline before handing the rest to the executor, default: 4096, 0 disables
//! - `LAMELLAR_NIC_NEAR` - where the PEs that share a node run, when the launcher leaves them unbound. Default (unset): `rotate` on the
//!   network backends, the node's cores split evenly among its PEs with PE 0's share starting at the NUMA domain of the network adapter
//!   instead of at core 0 (which can be on the far socket); the single-node backends (`local`, `shmem`, `shmem-dist-emu`) have no adapter
//!   and use the plain even split. A PE that is alone on its node takes the NUMA domain of the adapter (more domains only if its
//!   executor has more threads than that domain has cores) and not the whole node, so it does not migrate across sockets
//!     - possible values
//!         - `rotate` -- the default above, on any backend
//!         - `0`, `off`, `false`, `no`, `none` -- the plain even split from core 0
//!         - `1`, `domain` -- experimental: each PE takes its threads' worth of consecutive cores, nearest the adapter first
//!         - `spread` -- experimental: one core per NUMA domain of the adapter's socket in turn
//!         - `spread-node` -- experimental: one core per NUMA domain of the node in turn, alternating sockets from the adapter's. Measured no
//!           better than `rotate` for single-threaded PEs and much worse for multi-threaded ones
//! - `LAMELLAR_NIC_NUMA` - the NUMA node of the network adapter, for when `/sys/class/infiniband/*/device/numa_node` cannot be read or names the wrong adapter
//! - `LAMELLAR_PLACEMENT_REPORT` - set it (to anything) to print, on stderr, the cores each PE's executor threads were given and why
//! - `LAMELLAR_THREADS` - The number of worker threads used within a lamellar PE, counting the main thread. [`set_num_threads`](crate::LamellarWorldBuilder::set_num_threads)
//!   overrides it. A count is used as given, never reduced.
//!     - The count includes the main thread: `LAMELLAR_THREADS=4` is the main thread plus 3 worker threads.
//!     - `1` means no worker thread (the default `lamellar` executor runs as `single_thread`). Active messages sent to the
//!       PE, and tasks it spawns, then run only while its main thread is inside a blocking call (`block()`,
//!       `block_on`, `wait_all`, `barrier`, ...): a PE busy in its own computation does not serve other PEs' requests
//!       until it blocks, so their operations on it wait that long. Use 2 or more where PEs must answer each other
//!       while computing.
//!     - unset -- [std::thread::available_parallelism] (the machine's cores, not the PE's share) if available, or else 4. With
//!       8 unbound PEs on a 64-core node that is 64 polling threads per PE on 8 cores each, and the layout warning below says so
//!     - `auto` -- the cores of this PE's share of the node after placement (see `LAMELLAR_NIC_NEAR`; it follows a launcher binding
//!       and the cgroup cpuset): 8 PEs on an unbound 64-core node run 8 threads each instead of 64, and a PE alone on its node
//!       gets its whole share. When placement cannot tell the share (the node's PEs unknown and the launcher did not bind),
//!       the machine's cores, with a note on stderr. Opt-in in 0.9.x; it becomes the default in 0.10
//!     - Logical CPUs count as cores: placement does not know SMT siblings apart
//!     - Helper threads are not counted. No backend runs a progress thread of Lamellar's own (libfabric and rofi_c use manual
//!       progress driven by the executor; ucx, shmem and local too); the threads the libraries start (PMIx, UCX async, libfabric
//!       connection management, the shmem xpmem free thread) sleep nearly all the time. Measured on 2 nodes with 1 and 8
//!       PEs per node during `am_latency`: the UCX `async` thread and the `async-io` reactor 0.0-0.7% CPU each, ROFI's and
//!       PMIx's threads 0.0%, against about 100% for each executor thread
//!     - A PE the launcher bound keeps its binding, so a binding to fewer cores than the threads, or one that other PEs of the
//!       node share, makes the threads compete (barriers and gets 4-1000x slower in our tests). Launch `prterun` with
//!       `--bind-to none` (`srun --cpu-bind=none`) and let placement split the node, or bind each PE to as many cores as its
//!       threads: `--map-by ppr:N:node:PE=<threads> --bind-to core`. On SMT machines count physical cores
//!     - `LAMELLAR_LAYOUT_WARNING` - set to 0 to silence the layout warnings, printed once per node: that a PE runs more
//!       threads than the cores of its share, or (instead, when it applies) that the launcher bound a PE to cores another PE of
//!       the node shares or to fewer cores than its threads. Default: on
//! - `LAMELLAR_IDLE_SPIN_US` - default (`lamellar`) executor: how long, in microseconds, a worker thread that finds no task
//!   keeps spinning before it parks (sleeps) until a task is queued. Default: 200. `0` parks as soon as a worker finds no
//!   task; `never` (or `off`, `-1`) keeps every worker spinning, the behaviour of earlier releases.
//!     - One worker thread never parks: it keeps running the backend's receive and progress tasks, so the PE serves other
//!       PEs' requests while its main thread computes, as before. The main thread never parks either (it spins in
//!       blocking calls as before). With `LAMELLAR_THREADS=4` up to two of a PE's four cores are given back to the OS
//!       while the PE is idle or waiting, so that a busy system daemon runs there and not on the core of a thread every
//!       other PE waits for (a barrier straggler)
//!     - Polling tasks (the backend's receive loop, the batchers) do not count as work: a worker that only runs them is idle
//!     - A queued task wakes one parked worker; a parked worker also wakes on its own after `LAMELLAR_IDLE_PARK_MAX_US`
//! - `LAMELLAR_IDLE_PARK_MAX_US` - the longest a parked worker sleeps before it looks for work (and polls the backend) once
//!   more and parks again, in microseconds, at least 50. Default: 2000
//! - `LAMELLAR_HEAP_SIZE` - Specify the initial size of the Runtime "RDMAable" memory pool, in bytes or with a `K`/`M`/`G`/`T` suffix (`512M`, `4G`). Defaults to 4GB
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
//! - `LAMELLAR_RDMA_STAGING` - (libfabric, libfabric-basic, libfabric-safe-basic (both deprecated), ucx and ucx-basic backends)
//!   stage heap-backed RDMA local buffers through pre-registered memory so the provider never registers them on the
//!   fly. Default: true. Setting it to false restores the provider's on-the-fly registration (slow for UCX, and subject
//!   to MR-cache staleness with reused heap memory for libfabric).
//!     - `LAMELLAR_RDMA_STAGING_MIN` / `LAMELLAR_RDMA_STAGING_MAX` - the range of buffer sizes in bytes that are staged
//!       through the shared pool. Defaults: ucx and ucx-basic 512 B and 1 MiB (smaller buffers are copied by UCX itself;
//!       larger ones are registered by UCX for the transfer because the extra copy costs more than the registration);
//!       libfabric backends 1 B and 16 MiB (larger put sources are staged in an exact-size block of the runtime heap;
//!       larger get destinations of the libfabric backend in pieces, see below).
//!     - `LAMELLAR_RDMA_STAGING_POOL` - the most registered memory in bytes the staging pool may hold. Default: ucx and
//!       ucx-basic 256 MiB; libfabric backends half of `LAMELLAR_HEAP_SIZE`
//!     - `LAMELLAR_RDMA_STAGING_PIECE` / `LAMELLAR_RDMA_STAGING_WINDOW` / `LAMELLAR_RDMA_STAGING_MIN_PIECES` - (libfabric
//!       backend) how a get into an unregistered destination larger than `LAMELLAR_RDMA_STAGING_MAX` is staged: in pooled
//!       pieces of at most `PIECE` bytes (bytes or a `K`/`M`/`G` suffix, at most `LAMELLAR_RDMA_STAGING_MAX`; a power of
//!       two wastes nothing), `WINDOW` pieces in flight per get, each copied into the destination as soon as it lands.
//!       With `MIN_PIECES` above 1 the piece shrinks (in powers of two, not below 1 MiB) so that a get has at least that
//!       many pieces. Gets up to `LAMELLAR_RDMA_STAGING_MAX` are never split, so these settings do not affect them.
//!       Defaults: `PIECE` = `LAMELLAR_RDMA_STAGING_MAX`, `WINDOW` 2, `MIN_PIECES` 1 (off). The defaults are best for
//!       one large `get_into_buffer` at a time; a program dominated by many large `get_buffer` calls from few PEs may
//!       gain with `PIECE=4M` and `WINDOW=4` (measured 6-20% faster at 32-64 MiB per get, but 9% slower for a single
//!       64 MiB `get_into_buffer`). With many issuing PEs per node every setting runs at line rate.
//!       `LamellarWorldBuilder::with_rdma_staging_pieces` overrides the first two
//!       (`PIECE`, `WINDOW`). A non-blocking `get_into_buffer` of at least `LAMELLAR_LF_OPREG_MIN` bytes is registered
//!       for the operation instead of being staged.
//! - `LAMELLAR_LF_THREADING` - (libfabric backend) `safe` asks the provider for `FI_THREAD_SAFE` and lets it do its
//!   own locking. Default (unset or any other value): `FI_THREAD_DOMAIN`, with the backend's own lock around every
//!   provider call, which is faster for small operations.
//! - `LAMELLAR_LF_FABLOCK` - (libfabric backend) the kind of that lock: `spin` (default), `parking_lot` or `std`.
//! - `LAMELLAR_LF_OPREG_MIN` - (libfabric backend) the smallest unregistered destination, in bytes, of a
//!   non-blocking `get_into_buffer` that is registered for the one operation (the get then lands in the caller's
//!   buffer, with no copy out) instead of being staged. Default 1 MiB; 0 turns it off and every unregistered
//!   destination is staged. Pinned memory is bounded by the operations in flight.
//! - `LAMELLAR_LF_CQ_BATCH` - (libfabric backend) the most completion-queue entries one progress call reads, 1 to 64.
//!   Default 32; 1 is the behaviour before 0.9.2.
//! - `LAMELLAR_LF_BG_DEFER` - (libfabric backend) the most background progress passes in a row that are skipped while
//!   this PE keeps issuing operations. Default 0: read the completion queue on every pass.
//! - `LAMELLAR_LF_DIAG` - (libfabric backend) when set, print per-PE diagnostic counters (posts and retries,
//!   completion-queue reads, per-operation registrations) at shutdown. For debugging only.
//! - `LAMELLAR_LF_MR_RELAXED_ORDERING` - (libfabric backend) `0`, `1` or `auto`: whether the backend registers its
//!   memory with PCIe relaxed ordering (`FI_MR_RELAXED_ORDERING`; the verbs provider maps it to
//!   `IBV_ACCESS_RELAXED_ORDERING`, other providers ignore it). `auto` turns it on for the CPUs on which UCX turns it on
//!   by default (`UCX_IB_PCI_RELAXED_ORDERING=auto`): AMD EPYC Naples through Turin. On those hosts it lifts concurrent
//!   inter-node gets from many PEs per node from about 2 GB/s to line rate per node. Any other value warns and is taken
//!   as `auto`. Default: `auto`.
//!     - With relaxed ordering the NIC may write incoming data to memory in any order, so the order in which two
//!       separate puts become visible at the target is not guaranteed, even when the first put had completed before
//!       the second was issued. UCX, and so the ucx backend, also runs with relaxed ordering on these CPUs by default
//!       (the ucx backend fences small blocking puts, see `LAMELLAR_UCX_FENCE_PUT_MAX`). The data a get, an atomic or
//!       a collective returns is complete once the operation completes. Code that polls memory for a flag written by
//!       a separate put has no ordering guarantee: signal with an active message instead, or set this variable to `0`.
//! - `LAMELLAR_DEADLOCK_WARNING_TIMEOUT` - the timeout in seconds before a deadlock warning is printed. Defaults to 600, set to 0 to disable. Note this does not cause your application to terminate
//! - `LAMELLAR_AM_GROUP_BATCH_SIZE` - The maximum number of sub messages that will be sent in a single AMGroup Active Message, default: 10000
//! - `LAMELLAR_BLOCKING_CALL_WARNING` - flag used to print warnings when users call barriers on worker threads. Default: true
//! - `LAMELLAR_DROPPED_UNUSED_HANDLE_WARNING` - flag used to print warnings when users drop active message handles without awaiting, spawning, or blocking on them. Default:
//! - `LAMELLAR_UNSPAWNED_TASK_WARNING` - flag used to print warnings when users attempt to call wait_all while there are tasks that have not been spawned. Default: true
//! - `LAMELLAR_TEAM_DROP_WARNING` - flag used to print warnings when the last `LamellarWorld` handle is dropped while a team handle (`world.team()`, a sub-team) or another object created from the world (an array, a Darc, a memory region) is still alive on the PE: the world's drop waits until it is dropped, which never happens if it is dropped later on the same thread. Default: true
//! - `LAMELLAR_PANIC_ABORT` - flag: when a panic escapes a PE (a runtime thread panics, or a panic unwinds the last `LamellarWorld` handle, e.g. out of `main`) exit the process at once with status 101, so the launcher ends the whole job, instead of waiting in the collective shutdown for PEs that never arrive. A panic the program catches (`catch_unwind`, a joined thread) leaves the runtime working. Off (`0`): a panic that leaves `main` skips the collective shutdown and the process ends with status 101 once `main` has unwound; a panic on a runtime thread may be caught inside the active message or task, and one that is not ends the process with status 101 when it leaves the thread. Either way a runtime-thread panic first shuts this PE's runtime down and tells the other PEs, which then end too. A world that unwinding never drops (a static, a leaked value) does not see the panic. Default: true
//! - `LAMELLAR_BARRIER_DISSEMINATION_FACTOR` - (Experimental) The dissemination factor for the n-way barrier, default: 2
//! - `LAMELLAR_BATCH_OP_THREADS` - the number of threads used to initiate batched operations, defaults to 1/2 LAMELLAR_THREADS (it was 1/4, which left a single task packing a whole batch at 4 threads per PE)
//! - `LAMELLAR_ARRAY_INDEX_SIZE` - specify static or dynamic array index size
//!     - possible values
//!         - `static` -- constant usize indices
//!         - `dynamic` -- default, only uses as large an int as necessary to index the array, bounded by the max number of elements on any PE.
//! - `LAMELLAR_AM_SIZE_THRESHOLD` - the threshold for an activemessage (in bytes) on whether it will be sent directly or aggregated, default: 100000
//! - `LAMELLAR_SCALAR_INLINE_THRESHOLD` - the threshold (in bytes) below which a scalar (POD) array batch-op payload is inlined
//!   directly into its active message instead of being allocated from the RDMAable memory pool and fetched via a GET, default: 524288
//! - `LAMELLAR_ROFI_PROVIDER` - the libfabric provider for the rofi_c backend, and for the libfabric backend (`cxi` selects its
//!   CXI path, untested on CXI hardware; anything else its verbs path), default: the provider ROFI
//!   was built for. That is "cxi" when libfabric has the CXI provider (rdma/fi_cxi_ext.h is installed), the `rofi-cxi` feature is
//!   on (e.g. `rofi-cxi`) or `ROFI_OFI_PROVIDER=cxi` was set at build time, otherwise "verbs" ("verbs" also in a build without
//!   `enable-rofi-c`). The build itself is
//!   not changed by this setting
//! - `LAMELLAR_ROFI_DOMAIN` - the libfabric domain (device, e.g. `mlx5_0`) for the rofi_c and libfabric backends, default: "" (the first one libfabric offers)
//! - `LAMELLAR_ON_NODE_SHM_BACKING` - how the same-node segments of the UCX/libfabric backends (and the `shmem-dist-emu` backend) are
//!   backed, default: `posix` for each segment that fits (the segment size times the PEs of the node within three quarters of the
//!   `/dev/shm` capacity) and `memfd` for the rest; with the opt-in `enable-xpmem` feature, `xpmem` instead when `/dev/xpmem` is usable
//!   on the node. The `shmem` backend's symmetric heap uses `tmpfs` unless this is `xpmem` (measured slower than tmpfs for bulk
//!   remote reads)
//!     - possible values
//!         - `xpmem` -- every PE exports its own anonymous memory with xpmem and its same-node peers attach it
//!         - `memfd` -- anonymous in-memory files, mapped by the peers through `/proc/<pid>/fd` (not limited by the size of `/dev/shm`)
//!         - `posix` -- `shm_open` segments under `/dev/shm`
//!         - `off` -- no same-node shared-memory fast path for the UCX/libfabric backends: same-node PEs talk through the network
//! - `LAMELLAR_SHMEM_DIST_EMU_LAYOUT` - the layout of the `shmem-dist-emu` backend's allocations, default: `perpe` (every PE owns a
//!   segment of its own, in memfd memory, and the others attach it); `shared` puts the data of every PE of an allocation in one segment,
//!   which is slower to first-touch (the page allocation of one shared file serializes). With `perpe`,
//!   `LAMELLAR_ON_NODE_SHM_BACKING=xpmem` uses xpmem regions instead of memfd segments
//! - `LAMELLAR_SHMEM_REGION` - (`shmem` backend) the address space each PE's heap region may grow to, rounded up to a power of two, in
//!   bytes or with a `K`/`M`/`G` suffix; raise it if a PE reports running out of region. Must be identical on all PEs. Default: the largest
//!   power of two that fits every PE of the node into the mapping window, at most the built-in default
//! - `LAMELLAR_SHMEM_EXTERNAL` - (`shmem` backend, boolean) let the runtime register caller memory such as the program's `.data`/`.bss`
//!   as remotely accessible, by remapping it onto shared memory. Invasive, so off by default; `LamellarWorldBuilder::with_shmem_external` overrides it
//! - `LAMELLAR_SHMEM_STATS` - (`shmem` backend, boolean) count mailbox traffic and print the totals, default: off
//! - `LAMELLAR_ATOMIC_ARRAY_DIRECT` - (boolean) a single-element operation on an `AtomicArray` of a native atomic type whose
//!   element is on this PE, or on a PE of the same node whose memory is mapped through the on-node shared memory, is applied
//!   directly with the same CPU atomic the owning PE uses, instead of as an active message to that PE (coherent: no NIC
//!   atomics). `off` sends every such operation to the owning PE as before. Default: on
//! - `LAMELLAR_SHM_SWEEP` - (boolean) at start-up, each process (every backend but `local`) removes the stale `lamellar_*` names of
//!   earlier jobs from `/dev/shm`: only names of its own user, not modified for 30 s, whose owner is provably gone (a memfd side
//!   file whose publishing process no longer exists on the node, or a posix segment that no process of the user has open or
//!   mapped). The backends themselves remove each name as soon as every PE has mapped it, so only jobs that die during set-up
//!   leave any. Set to `0` to turn the sweep off. Default: on
//! - `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT` - (libfabric backend) what a blocking native collective (`block()` on a
//!   reduction, gather, broadcast, scatter or all-to-all handle) waits for before it returns:
//!     - `fence` (default) -- every collective, put and get this PE has issued, so the collective also fences earlier
//!       one-sided operations (the behaviour of every earlier release)
//!     - `own` -- only this collective. Faster for small collectives; earlier puts and gets may still be in flight when it
//!       returns, so a program that needs them complete calls `wait_all` (the documented fence), as on the other backends.
//!       The default may change to `own` in 0.10
//! - `LAMELLAR_ROFI_PARK_MB` - (rofi_c backend) heap MB of parked buffers (unmanaged puts) after which a put waits for the puts in flight,
//!   so memory stays bounded, default: 0 (off; parked buffers are freed by the next barrier or `wait_all`)
//! - `LAMELLAR_UCX_WORKERS` - (ucx backends) UCX workers per PE; data-path operations use worker `thread id % n`, barriers and key exchange
//!   stay on worker 0. Clamped to [1, 16], must be identical on every PE, default: clamp(threads per PE, 1, 4)
//! - `LAMELLAR_UCX_LOW_MEMORY` - (ucx backend) flag: shrink UCX's per-worker receive queues and send-buffer pools, which cost
//!   about 130 MB of resident memory per UCX worker (so per PE, about 0.5 GB with the default 4 workers) on InfiniBand
//!   (mlx5). Sets the receive queues of the rc, dc and ud transports to 256 entries (`UCX_RC_MLX5_RX_QUEUE_LEN` and the
//!   like, UCX default 4095/4096) and their send-buffer and shared-memory receive-buffer growth to 64 (`*_TX_BUFS_GROW`,
//!   `UCX_POSIX_RX_BUFS_GROW`, `UCX_SYSV_RX_BUFS_GROW`, default 1024/512); a `UCX_*` variable set in the environment keeps
//!   its value. Lamellar uses UCX for RMA and atomics only, which do not consume receive queue entries. Must be
//!   identical on every PE. `LamellarWorldBuilder::with_ucx_low_memory` overrides it. Default: off. `LAMELLAR_UCX_WORKERS=1`
//!   saves the per-worker memory another way (one worker instead of up to four), at a cost in multi-threaded RMA rates
//! - `LAMELLAR_UCX_SHARD_MODE` - (ucx backend) how data-path operations choose a worker, `<mode>[:<bytes>]`: `bulk` (default) shards transfers
//!   of at least `<bytes>` (default 0, every size) by issuing thread, `bulkget`/`bulkput` shard only gets/puts that way, `pe` always chooses by
//!   target PE. For example `bulk:65536`
//! - `LAMELLAR_UCX_FENCE_PUT_MAX` - (ucx backend) a blocking put of at most this many bytes is preceded by a `ucp_worker_fence`, so UCX does not
//!   reorder it behind earlier small puts to the same peer, default: 8, 0 turns the fence off
//! - `LAMELLAR_UCX_WARMUP` - (ucx backend, diagnostic) `0`/`off` skips the start-up warm-up, which sends one put and one atomic to every
//!   other PE on every UCX worker so that UCX wires up each lane before concurrent use. For testing whether the warm-up is still needed;
//!   must be identical on every PE, default: on
//! - `LAMELLAR_UCX_STARTUP_TIMING` - (ucx backend, diagnostic) `1`/`on` makes PE 0 print one `LAMELLAR_UCX_STARTUP` line per start-up
//!   phase to stderr, with this PE's time and the minimum and maximum over all PEs (gathered through PMI once start-up is done), and one
//!   `LAMELLAR_UCX_LANES` line with the transports UCX chose for one remote PE. Adds one barrier and one PMI exchange to start-up; must be
//!   identical on every PE, default: off
//! - `LAMELLAR_UCX_INFO` - (ucx backend) `1`/`on` makes PE 0 print the `LAMELLAR_UCX_LANES` line (the transports UCX chose for RMA,
//!   atomics and active messages to one PE on another node) at start-up. Whatever its value, PE 0 prints a `[LAMELLAR WARNING]` when
//!   UCX emulates RMA or atomics to another node with active messages, default: off
//! - `UCX_MEM_EVENTS` (UCX's own variable) - in a build with UCX and a libfabric-based backend (`libfabric*`, `rofi_c`), UCX
//!   installs memory hooks while the program loads, whichever backend runs, and they break libfabric's memory-registration
//!   cache. Starting a libfabric-based backend there fails with an error, before the fabric starts, unless `UCX_MEM_EVENTS=no`
//!   (or `UCX_MEM_MMAP_HOOK_MODE=none`, or an explicit `FI_MR_CACHE_MONITOR` / `FI_MR_CACHE_MAX_COUNT`) is in the environment
//!   the program starts with. Export it for `srun`, `prterun` and `mpirun` launches; the self-launching `#[lamellar::main]`
//!   sets it for the PEs it starts. Lamellar never changes it itself. The `ucx` backends keep UCX's hooks
//! - `LAMELLAR_UCC_OOB_INIT_BUFFER_SIZE` - bytes per PE of the buffer UCC uses to exchange its out-of-band bootstrap data, default: 16384
//! - `LAMELLAR_UCC_OOB` - (ucx backends) how UCC's out-of-band bootstrap allgather (run a few times while the world starts) moves its
//!   data; must be identical on every PE. The `tracing` target `ucc_oob` (debug level) logs every allgather (`UCC_OOB` lines: block
//!   size, bytes, seconds) and a per-PE total (`UCC_OOB_SUM`) once the world team exists. Values:
//!     - `ring` (default) -- a ring allgather over the bootstrap buffer (N-1 steps between neighbours); the buffer is twice as large
//!       as for `root`. The fastest mode measured (0.015-0.06 s of OOB time at 4-32 nodes x 16 PEs)
//!     - `root` -- every PE sends its block to PE 0 over the bootstrap buffer, and PE 0 sends the gathered buffer back to each PE in
//!       turn (serial at PE 0); the earlier default
//!     - `pmi` -- through the process manager's key-value store (PMIx or PMI-2) and its fence (on PMI-2 every value put is also a
//!       fence); no RDMA during the bootstrap. World-sized teams only: other teams fall back to `root`
//! - `LAMELLAR_CMD_BUF` - the batched command queue's buffers, `<len>[:<cnt>]`: commands per buffer and buffers per PE, default: `50000:2`
//!   (only used with `LAMELLAR_CMD_QUEUE=batched`)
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

/// `ucx_lamellae` D4: how data-path ops choose a worker. "pe" = by target PE (keeps
/// per-peer ordering); "bulk" (default) = transfers of at least `<bytes>` of `bulk:<bytes>` are
/// sharded by issuing thread, everything else stays by target PE.
fn default_ucx_shard_mode() -> String {
    "bulk".to_owned()
}

/// The order in which the default backend is picked when several are compiled in and `LAMELLAR_BACKEND` is unset.
/// `ucx` comes first: it is the recommended backend on InfiniBand, where it performed best on most fine-grained
/// operations and collectives in our scale tests. CXI/Slingshot builds normally do not compile in `ucx`, so they still pick `libfabric`.
/// The deprecated `libfabric-basic` and `libfabric-safe-basic` come last, so they are the default only in a build that
/// has no other network backend.
const DEFAULT_BACKEND_ORDER: [&str; 6] = [
    "ucx",
    "libfabric",
    "rofi_c",
    "ucx-basic",
    "libfabric-basic",
    "libfabric-safe-basic",
];

/// The first of [`DEFAULT_BACKEND_ORDER`] in `compiled` (the names from [`available_backends`]), else `local`.
fn select_default_backend(compiled: &[&str]) -> &'static str {
    DEFAULT_BACKEND_ORDER
        .iter()
        .copied()
        .find(|b| compiled.contains(b))
        .unwrap_or("local")
}

fn default_backend() -> String {
    select_default_backend(&available_backends()).to_owned()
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

/// `LAMELLAR_THREADS` unset (and `auto`, until the PE is placed): the machine's cores. The world builder decides the count it runs
/// with once the PE is placed (see [`threads`]).
fn default_threads() -> usize {
    #[cfg(doctest)]
    return 1;
    match std::thread::available_parallelism() {
        Ok(n) => n.into(),
        Err(_) => 4,
    }
}

/// Whether a `LAMELLAR_THREADS` that is unset (and no `set_num_threads`) means `auto`. Off in 0.9.x: the machine's cores, as every
/// earlier release did, and `auto` is opt-in. The one switch for the 0.10 default flip (decided: DESIGN-REVIEW 3.25 PERF-TUNE1 B1
/// and 4.1b; set it to `true` then, and update the `LAMELLAR_THREADS` docs above).
pub(crate) const AUTO_THREADS_BY_DEFAULT: bool = false;

/// `LAMELLAR_THREADS`: a number, or `auto` (the PE's share of cores after placement), which reads as the machine's cores in
/// [`Config::threads`] until the world builder places the PE.
fn deserialize_threads<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    parse_threads(&s)
        .map(|t| t.unwrap_or_else(default_threads))
        .ok_or_else(|| {
            serde::de::Error::custom(format!(
                "invalid LAMELLAR_THREADS: {s:?} (use a number of threads, or `auto` for the PE's share of cores)"
            ))
        })
}

/// `Some(Some(n))` for a thread count, `Some(None)` for `auto` (case-insensitive, surrounding whitespace ignored), `None` otherwise.
fn parse_threads(value: &str) -> Option<Option<usize>> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("auto") {
        Some(None)
    } else {
        value.parse::<usize>().ok().map(Some)
    }
}

/// How the thread count of this PE is chosen, from `LAMELLAR_THREADS` (`set_num_threads` overrides it, in the world builder).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThreadsRequest {
    /// `LAMELLAR_THREADS=<n>`
    Explicit(usize),
    /// `LAMELLAR_THREADS=auto`, or unset with [`AUTO_THREADS_BY_DEFAULT`]: the PE's share of cores after placement
    Auto,
    /// unset: the machine's cores ([`default_threads`])
    Default,
}

pub(crate) fn threads_request() -> ThreadsRequest {
    threads_request_from(std::env::var("LAMELLAR_THREADS").ok().as_deref())
}

fn threads_request_from(value: Option<&str>) -> ThreadsRequest {
    match value.map(parse_threads) {
        Some(Some(Some(n))) => ThreadsRequest::Explicit(n),
        Some(Some(None)) => ThreadsRequest::Auto,
        // unparsable values never get here: `config()` panics on them first
        None | Some(None) if AUTO_THREADS_BY_DEFAULT => ThreadsRequest::Auto,
        None | Some(None) => ThreadsRequest::Default,
    }
}

/// The thread count a PE asked for before placement (an explicit count, else the machine's cores), then the one it runs with
/// (set by the world builder once the PE is placed, before the executor starts).
static THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn set_threads(n: usize) {
    THREADS.store(n, std::sync::atomic::Ordering::Relaxed);
}

/// Worker threads per PE, including the main thread: what the world builder decided (`LAMELLAR_THREADS`, `set_num_threads` or
/// `auto`), or `config().threads` before it did. Use this rather than `config().threads`, which ignores `set_num_threads` and `auto`.
pub(crate) fn threads() -> usize {
    match THREADS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => config().threads,
        n => n,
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

fn default_am_inline() -> usize {
    4096
}

fn default_cmd_buf() -> String {
    "50000:2".to_owned()
}

/// `(commands per buffer, buffers per PE)` of the batched command queue, from `LAMELLAR_CMD_BUF=<len>[:<cnt>]`.
pub(crate) fn cmd_buf() -> (usize, usize) {
    static BUF: std::sync::OnceLock<(usize, usize)> = std::sync::OnceLock::new();
    *BUF.get_or_init(|| {
        let spec = config().cmd_buf.as_str();
        let (len, cnt) = spec.split_once(':').unwrap_or((spec, "2"));
        let parse = |v: &str| {
            v.trim()
                .parse::<usize>()
                .ok()
                .filter(|n| *n >= 1)
                .unwrap_or_else(|| {
                    panic!("LAMELLAR_CMD_BUF must be <len>[:<cnt>] with positive integers, got {spec:?}")
                })
        };
        (parse(len), parse(cnt))
    })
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
        feature = "enable-rofi-c" => { rofisys::OFI_PROVIDER.to_owned() }
        _ => { "verbs".to_owned() }
    }
}

fn default_rofi_domain() -> String {
    "".to_owned()
}

/// Whether `LAMELLAR_ON_NODE_SHM_BACKING=off` turned the same-node shared-memory fast path of the UCX/libfabric backends off.
/// Only those backends read it, so it exists only when one of them is compiled in (LI-02: dead code otherwise).
#[cfg(all(
    feature = "enable-on-node-shmem",
    any(
        feature = "enable-ucx",
        feature = "enable-ucx-basic",
        feature = "enable-libfabric",
        feature = "enable-libfabric-basic",
        feature = "enable-libfabric-safe-basic"
    )
))]
pub(crate) fn on_node_shmem_disabled() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| {
        std::env::var("LAMELLAR_ON_NODE_SHM_BACKING")
            .is_ok_and(|v| v.trim().eq_ignore_ascii_case("off"))
    })
}

/// `LAMELLAR_ATOMIC_ARRAY_DIRECT` (PERF-ATOM2): whether single-element ops on a native-atomic array run directly on this PE
/// when the element's memory is mapped here (see the module docs). Unset is on; a value that is not a boolean panics.
pub(crate) fn atomic_array_direct() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("LAMELLAR_ATOMIC_ARRAY_DIRECT") {
        Ok(value) => parse_flag(&value).unwrap_or_else(|| {
            panic!(
                "LAMELLAR_ATOMIC_ARRAY_DIRECT must be one of 1/true/on/yes or 0/false/off/no, got {value:?}"
            )
        }),
        Err(_) => true,
    })
}

/// `LAMELLAR_UCX_WARMUP` (ucx backend, UCX-EP1): whether start-up sends the warm-up put and atomic to every peer on every worker.
/// Unset is on; a value that is not a boolean panics (see [`parse_flag`]).
#[cfg(feature = "enable-ucx")]
pub(crate) fn ucx_warmup_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("LAMELLAR_UCX_WARMUP") {
        Ok(value) => parse_flag(&value).unwrap_or_else(|| {
            panic!(
                "LAMELLAR_UCX_WARMUP must be one of 1/true/on/yes or 0/false/off/no, got {value:?}"
            )
        }),
        Err(_) => true,
    })
}

/// `LAMELLAR_UCX_STARTUP_TIMING` (ucx backend, UCX-EP1): whether PE 0 prints the start-up phase times. Unset is off.
#[cfg(feature = "enable-ucx")]
pub(crate) fn ucx_startup_timing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_flag("LAMELLAR_UCX_STARTUP_TIMING"))
}

/// Parses a size in bytes: a plain number, or a number with a `K`, `M`, `G` or `T` suffix (powers of 1024; an optional trailing
/// `B` or `iB` is accepted, case-insensitive), for example `4G`, `512MiB`, `65536`.
pub fn parse_size(value: &str) -> Option<usize> {
    let lower = value.trim().to_ascii_lowercase();
    let digits = lower
        .strip_suffix("ib")
        .or_else(|| lower.strip_suffix('b'))
        .unwrap_or(&lower);
    let (number, shift) = match digits.chars().last()? {
        'k' => (&digits[..digits.len() - 1], 10),
        'm' => (&digits[..digits.len() - 1], 20),
        'g' => (&digits[..digits.len() - 1], 30),
        't' => (&digits[..digits.len() - 1], 40),
        _ => (digits, 0),
    };
    number
        .trim()
        .parse::<usize>()
        .ok()?
        .checked_mul(1usize << shift)
}

fn deserialize_size_opt<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    parse_size(&s).map(Some).ok_or_else(|| {
        serde::de::Error::custom(format!(
            "invalid size: {s} (use bytes, or a K/M/G/T suffix such as 512M or 4G)"
        ))
    })
}

/// Settings the world builder overrides after the environment was read; the builder wins over the environment, like
/// `with_lamellae` and `with_executor` do.
#[derive(Default, Debug)]
pub(crate) struct Overrides {
    pub heap_size: Option<usize>,
    pub blocking_call_warning: Option<bool>,
    pub shmem_external: Option<bool>,
    pub ucx_low_memory: Option<bool>,
    /// `LamellarWorldBuilder::with_rdma_staging_pieces`: (piece bytes, pieces in flight).
    pub rdma_staging_pieces: Option<(usize, usize)>,
}

static OVERRIDES: std::sync::OnceLock<Overrides> = std::sync::OnceLock::new();

pub(crate) fn set_overrides(overrides: Overrides) {
    let _ = OVERRIDES.set(overrides);
}

/// `LAMELLAR_HEAP_SIZE`, or the size set with `LamellarWorldBuilder::with_heap_size`.
pub(crate) fn heap_size() -> Option<usize> {
    OVERRIDES
        .get()
        .and_then(|o| o.heap_size)
        .or(config().heap_size)
}

/// `LAMELLAR_BLOCKING_CALL_WARNING`, or the flag set with `LamellarWorldBuilder::with_blocking_call_warning`.
pub(crate) fn blocking_call_warning() -> Option<bool> {
    OVERRIDES
        .get()
        .and_then(|o| o.blocking_call_warning)
        .or(config().blocking_call_warning)
}

/// `LAMELLAR_RDMA_STAGING_PIECE` and `LAMELLAR_RDMA_STAGING_WINDOW`, or the values set with
/// `LamellarWorldBuilder::with_rdma_staging_pieces` (LI14-PIECE1): (piece bytes, pieces in flight), each `None` for
/// the backend's default.
#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric"
))]
pub(crate) fn rdma_staging_pieces() -> (Option<usize>, Option<usize>) {
    match OVERRIDES.get().and_then(|o| o.rdma_staging_pieces) {
        Some((piece, window)) => (Some(piece), Some(window)),
        None => (config().rdma_staging_piece, config().rdma_staging_window),
    }
}

/// `LAMELLAR_PANIC_ABORT` (default on): a panic that escapes a PE ends the process at once, see [`Config::panic_abort`].
pub(crate) fn panic_abort() -> bool {
    config().panic_abort.unwrap_or(true)
}

/// `LAMELLAR_SHMEM_EXTERNAL`, or the flag set with `LamellarWorldBuilder::with_shmem_external`.
pub(crate) fn shmem_external() -> bool {
    OVERRIDES
        .get()
        .and_then(|o| o.shmem_external)
        .unwrap_or_else(|| env_flag("LAMELLAR_SHMEM_EXTERNAL"))
}

/// `LAMELLAR_UCX_LOW_MEMORY`, or the flag set with `LamellarWorldBuilder::with_ucx_low_memory` (UCX-THREAD-MEM1).
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
pub(crate) fn ucx_low_memory() -> bool {
    OVERRIDES
        .get()
        .and_then(|o| o.ucx_low_memory)
        .or(config().ucx_low_memory)
        .unwrap_or(false)
}

/// Parses `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT`: unset, empty or `fence` is the fencing wait (`false`), `own` the wait for
/// the collective alone (`true`); case-insensitive, surrounding whitespace ignored.
fn parse_collective_wait(value: Option<&str>) -> Result<bool, String> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("fence") => Ok(false),
        Some("own") => Ok(true),
        Some(_) => Err(format!(
            "LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT must be `fence` or `own`, got {value:?}"
        )),
    }
}

/// `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT=own` (libfabric backend, C1): a blocking native collective waits only for its own
/// completion. The default (`fence`) waits for everything this PE has issued, as every earlier release did. Read once;
/// panics on any other value, so a typo is not silently taken for the default.
#[allow(dead_code)] // read only by the libfabric backend, feature-gated out of other builds
pub(crate) fn libfabric_collective_wait_own() -> bool {
    static OWN: OnceLock<bool> = OnceLock::new();
    *OWN.get_or_init(|| {
        parse_collective_wait(config().libfabric_collective_wait.as_deref())
            .unwrap_or_else(|e| panic!("{e}"))
    })
}

/// LF-COLL2: `LAMELLAR_LIBFABRIC_COLL_MANUAL` (libfabric backend), read through [`libfabric_coll_manual`].
#[allow(dead_code)] // read only by the libfabric backend, feature-gated out of other builds
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CollManual {
    /// Unset: the backend's default choice (`libfabric_lamellae::fabric::collective_prefer_manual`).
    Default,
    /// Exactly these collectives run as the runtime's put/get ("Manual") algorithms, at every size: a bit mask over the
    /// `CollectiveOpKind` indices of `collective_avail` (bit 0 barrier ... bit 8 gather). `none` is the empty mask, so
    /// every collective the provider has stays on it (the behaviour before LF-COLL2).
    Mask(u32),
}

/// LF-COLL2: `LAMELLAR_LIBFABRIC_COLL_MANUAL` (libfabric backend) chooses which memory region and array collectives
/// run as the runtime's put/get ("Manual") algorithms instead of the libfabric collective provider: unset for the
/// default choice; `none` for the provider wherever it has the collective; or a list, separated by `,`, `:`, `+` or
/// spaces, of `barrier`, `broadcast`, `alltoall`, `allreduce`, `allgather`, `reducescatter`, `reduce`, `scatter`,
/// `gather`, or `all`, which run as Manual at every size (the others on the provider). Read once; panics on an unknown
/// name, so a typo is not silently taken for the default.
#[allow(dead_code)] // read only by the libfabric backend, feature-gated out of other builds
pub(crate) fn libfabric_coll_manual() -> CollManual {
    static MODE: OnceLock<CollManual> = OnceLock::new();
    *MODE.get_or_init(|| {
        parse_coll_manual(
            std::env::var("LAMELLAR_LIBFABRIC_COLL_MANUAL")
                .ok()
                .as_deref(),
        )
        .unwrap_or_else(|e| panic!("{e}"))
    })
}

/// The parser of [`libfabric_coll_manual`]: `None` (unset) or only whitespace is [`CollManual::Default`].
#[allow(dead_code)]
pub(crate) fn parse_coll_manual(value: Option<&str>) -> Result<CollManual, String> {
    const NAMES: [&str; 9] = [
        "barrier",
        "broadcast",
        "alltoall",
        "allreduce",
        "allgather",
        "reducescatter",
        "reduce",
        "scatter",
        "gather",
    ];
    let names: Vec<String> = value
        .unwrap_or("")
        .split([',', ':', '+', ' '])
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        return Ok(CollManual::Default);
    }
    let mut mask = 0u32;
    for name in &names {
        match name.as_str() {
            "none" => {}
            "all" => mask |= (1 << NAMES.len()) - 1,
            n => match NAMES.iter().position(|x| *x == n) {
                Some(i) => mask |= 1 << i,
                None => {
                    return Err(format!(
                        "LAMELLAR_LIBFABRIC_COLL_MANUAL: unknown collective {n:?} (expected none, all or a list of {})",
                        NAMES.join(", ")
                    ));
                }
            },
        }
    }
    Ok(CollManual::Mask(mask))
}

/// The one rule for boolean environment variables: `1`, `true`, `on`, `yes` are on; `0`, `false`, `off`, `no` and the
/// empty string are off (case-insensitive, surrounding whitespace ignored); anything else is not a boolean.
pub fn parse_flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" | "" => Some(false),
        _ => None,
    }
}

/// Reads the boolean environment variable `name` with the rule of [`parse_flag`]; unset is off. Panics on a value that
/// is not a boolean, so a typo is not silently taken for "off" (or "on").
pub fn env_flag(name: &str) -> bool {
    match std::env::var(name) {
        Ok(value) => parse_flag(&value).unwrap_or_else(|| {
            panic!("{name} must be one of 1/true/on/yes or 0/false/off/no, got {value:?}")
        }),
        Err(_) => false,
    }
}

/// Default of `LAMELLAR_IDLE_SPIN_US`: how long an idle worker thread of the default executor spins before it parks.
pub(crate) const DEFAULT_IDLE_SPIN_US: u64 = 200;
/// Default of `LAMELLAR_IDLE_PARK_MAX_US`: the longest a parked worker thread sleeps before it looks for work again.
pub(crate) const DEFAULT_IDLE_PARK_MAX_US: u64 = 2000;

/// `LAMELLAR_IDLE_SPIN_US` (IDLE-PARK1): `None` means "never park" (the behaviour before 0.9.x idle parking: idle worker
/// threads spin for good); `Some(d)` parks an idle worker after `d` without work (`0`: as soon as it finds none).
fn parse_idle_spin(value: Option<&str>) -> Result<Option<std::time::Duration>, String> {
    let v = value.map(|v| v.trim().to_ascii_lowercase());
    match v.as_deref() {
        None | Some("") => Ok(Some(std::time::Duration::from_micros(
            DEFAULT_IDLE_SPIN_US,
        ))),
        Some("never" | "off" | "spin" | "-1") => Ok(None),
        Some(s) => s
            .parse::<u64>()
            .map(|us| Some(std::time::Duration::from_micros(us)))
            .map_err(|_| {
                format!(
                    "LAMELLAR_IDLE_SPIN_US must be a number of microseconds or `never`, got {value:?}"
                )
            }),
    }
}

/// `LAMELLAR_IDLE_PARK_MAX_US`: at least 50 us, so a parked worker cannot turn into a busy loop of timed sleeps.
fn parse_idle_park_max(value: Option<u64>) -> std::time::Duration {
    std::time::Duration::from_micros(value.unwrap_or(DEFAULT_IDLE_PARK_MAX_US).max(50))
}

/// The idle policy of the default (`lamellar`) executor's worker threads, `(spin, park_max)`: an idle worker spins for
/// `spin` and then parks until work is queued or `park_max` has passed; `spin == None` never parks. Read once; panics on
/// a value of `LAMELLAR_IDLE_SPIN_US` that is neither a number nor `never`, so a typo is not taken for the default.
pub(crate) fn idle_policy() -> (Option<std::time::Duration>, std::time::Duration) {
    static POLICY: OnceLock<(Option<std::time::Duration>, std::time::Duration)> = OnceLock::new();
    *POLICY.get_or_init(|| {
        let spin =
            parse_idle_spin(config().idle_spin_us.as_deref()).unwrap_or_else(|e| panic!("{e}"));
        (spin, parse_idle_park_max(config().idle_park_max_us))
    })
}

fn deserialize_bool_or_int_to_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    parse_flag(&s).map(Some).ok_or_else(|| {
        serde::de::Error::custom(format!(
            "invalid boolean value: {s} (use 1/true/on/yes or 0/false/off/no)"
        ))
    })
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
    /// [1, 16]. Must be identical on every PE. Default: clamp(threads per PE, 1, 4)
    #[serde(default = "default_ucx_workers")]
    pub ucx_workers: Option<usize>,

    /// `ucx_lamellae` D4: worker selection rule, `<mode>[:<bytes>]`. "bulk" (default): transfers of at least
    /// `<bytes>` (default 0, every size) are sharded by issuing thread; "bulkget"/"bulkput" shard only
    /// gets/puts that way; "pe": always by target PE. For example `bulk:65536`.
    #[serde(default = "default_ucx_shard_mode")]
    pub ucx_shard_mode: String,

    /// UCX-THREAD-MEM1: `LAMELLAR_UCX_LOW_MEMORY`, shrink UCX's per-worker receive queues and send-buffer pools (see the
    /// module docs). Default: off
    #[serde(deserialize_with = "deserialize_bool_or_int_to_bool", default)]
    pub ucx_low_memory: Option<bool>,

    /// flag used to print warnings when users call barriers on worker threads. Default: true
    #[serde(deserialize_with = "deserialize_bool_or_int_to_bool", default)]
    pub blocking_call_warning: Option<bool>,

    /// flag used to print warnings when users drop active message handles without awaiting, spawning, or blocking on them. Default: true
    #[serde(deserialize_with = "deserialize_bool_or_int_to_bool", default)]
    pub dropped_unused_handle_warning: Option<bool>,

    /// flag used to print warnings when users attempt to call wait_all while there are tasks that have not been spawned. Default: true
    #[serde(deserialize_with = "deserialize_bool_or_int_to_bool", default)]
    pub unspawned_task_warning: Option<bool>,

    /// TEAM-DROP-WARN1: flag used to print warnings when the last `LamellarWorld` handle is dropped while a team handle
    /// (`world.team()`, a sub-team) or another object holding the world team (an array, a Darc, a memory region) is
    /// still alive on the PE, which makes the world's drop wait for it. Default: true
    #[serde(deserialize_with = "deserialize_bool_or_int_to_bool", default)]
    pub team_drop_warning: Option<bool>,

    /// When a panic escapes a PE (a runtime thread panics, or a panic unwinds the last `LamellarWorld` handle, e.g. out of `main`) the
    /// process exits at once with status 101, so the launcher ends the whole job. A panic the program catches (`catch_unwind`, a joined
    /// thread) leaves the runtime working. Off: a panic that leaves `main` skips the collective shutdown and the process ends with
    /// status 101 once `main` has unwound; a runtime-thread panic that is not caught inside its active message or task ends the
    /// process with status 101 when it leaves the thread. Either way a runtime-thread panic first shuts this PE's runtime down and
    /// tells the other PEs, which then end too. A world that unwinding never drops (a static, a leaked value) does not see the panic.
    /// Default: true
    #[serde(deserialize_with = "deserialize_bool_or_int_to_bool", default)]
    pub panic_abort: Option<bool>,

    /// The lamellae backend to use (`LAMELLAR_BACKEND`; the values are listed at the top of this module).
    /// Unset: the first compiled-in network backend in the order ucx, libfabric, rofi_c, ucx-basic, then the deprecated
    /// libfabric-basic and libfabric-safe-basic; `local` when no network backend is compiled in.
    #[serde(default = "default_backend")]
    pub backend: String, //rofi,shmem,local

    /// The executor (thread scheduler) to use, default: 'lamellar' unless the (deprecated) tokio feature is turned on
    #[serde(default = "default_executor")]
    pub executor: String, //lamellar,tokio,smol

    /// The batcher to use, default: 'auto' (stream on shmem, adaptive otherwise)
    #[serde(default = "default_batcher")]
    pub batcher: String,
    #[serde(default = "default_threads", deserialize_with = "deserialize_threads")]
    pub threads: usize,
    pub batch_op_threads: Option<usize>, //number of threads used to process array batch ops sending
    #[serde(deserialize_with = "deserialize_size_opt", default)]
    pub heap_size: Option<usize>,
    #[serde(default = "default_heap_mode")]
    pub heap_mode: HeapMode,
    #[serde(default = "default_array_dynamic_index")]
    pub array_index_size: IndexType,

    /// `shmem` backend: the address space each PE's heap region may grow to, rounded up to a power of two (accepts
    /// `K`/`M`/`G` suffixes). Raise it when the runtime reports that a PE ran out of region. Must be identical on all PEs.
    /// Default: the largest power of two that lets all PEs of the node fit the mapping window, at most the built-in default
    #[serde(deserialize_with = "deserialize_size_opt", default)]
    pub shmem_region: Option<usize>,

    /// Staged bytes beyond which the adaptive batcher's producer sends the buffer itself instead of waiting on the
    /// in-flight flusher; also the typical frame size under load. Default: 4 MiB (shmem 1 MiB, shmem-dist-emu and
    /// local 256 KiB)
    pub adaptive_high_water: Option<usize>,

    /// The most remote active messages one received frame runs inline, before handing the rest to the executor.
    /// 0 disables. Default: 4096
    #[serde(default = "default_am_inline")]
    pub am_inline: usize,

    /// libfabric backend (C1): what a blocking native collective waits for, `fence` (default: every collective, put and
    /// get this PE has issued) or `own` (only this collective). Read through [`libfabric_collective_wait_own`].
    #[serde(default)]
    pub libfabric_collective_wait: Option<String>,

    /// rofi_c backend: heap MB of parked buffers (unmanaged puts) after which a put waits for the puts in flight, so
    /// memory stays bounded. Default: 0 (off: parked buffers are freed by the next barrier or `wait_all`)
    #[serde(default)]
    pub rofi_park_mb: usize,

    /// The batched command queue's buffers, `<len>[:<cnt>]`: commands per buffer and buffers per PE. Default: `50000:2`.
    /// Used only by `LAMELLAR_CMD_QUEUE=batched`; read through [`cmd_buf`].
    #[serde(default = "default_cmd_buf")]
    pub cmd_buf: String,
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
    /// libfabric backend: the largest piece, in bytes, of a get into an unregistered destination larger than
    /// `LAMELLAR_RDMA_STAGING_MAX` (LI-14). Accepts `K`/`M`/`G` suffixes; capped at `LAMELLAR_RDMA_STAGING_MAX`.
    /// Default: `LAMELLAR_RDMA_STAGING_MAX`
    #[serde(deserialize_with = "deserialize_size_opt", default)]
    pub rdma_staging_piece: Option<usize>,
    /// libfabric backend: pieces in flight per such get (at least 1). Default: 2
    #[serde(default)]
    pub rdma_staging_window: Option<usize>,
    /// libfabric backend: the fewest pieces such a get is split into; the piece shrinks in powers of two, not below
    /// 1 MiB, to reach it. Default: 1 (off: every piece is `LAMELLAR_RDMA_STAGING_PIECE` bytes)
    #[serde(default)]
    pub rdma_staging_min_pieces: Option<usize>,
    #[serde(default = "default_ucc_oob_init_buffer_size")]
    pub ucc_oob_init_buffer_size: usize,

    /// Default executor: microseconds an idle worker thread spins before it parks, or `never`. Read through
    /// [`idle_policy`]. Default: 200
    #[serde(default)]
    pub idle_spin_us: Option<String>,
    /// Default executor: the longest, in microseconds, a parked worker thread sleeps before it looks for work again
    /// (at least 50). Read through [`idle_policy`]. Default: 2000
    #[serde(default)]
    pub idle_park_max_us: Option<u64>,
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

#[cfg(test)]
mod tests {
    use super::{
        AUTO_THREADS_BY_DEFAULT, CollManual, DEFAULT_IDLE_PARK_MAX_US, DEFAULT_IDLE_SPIN_US,
        ThreadsRequest, available_backends, default_backend, parse_coll_manual,
        parse_collective_wait, parse_flag, parse_idle_park_max, parse_idle_spin, parse_size,
        parse_threads, select_default_backend, threads_request_from,
    };
    use std::time::Duration;

    #[test]
    fn coll_manual_values() {
        assert_eq!(parse_coll_manual(None), Ok(CollManual::Default));
        assert_eq!(parse_coll_manual(Some(" ")), Ok(CollManual::Default));
        assert_eq!(parse_coll_manual(Some("none")), Ok(CollManual::Mask(0)));
        assert_eq!(parse_coll_manual(Some("all")), Ok(CollManual::Mask(0x1ff)));
        assert_eq!(
            parse_coll_manual(Some("AllGather+broadcast")),
            Ok(CollManual::Mask(0b1_0010))
        );
        assert_eq!(
            parse_coll_manual(Some("allreduce, gather:barrier")),
            Ok(CollManual::Mask(0b1_0000_1001))
        );
        assert!(parse_coll_manual(Some("allgather,bcast")).is_err());
    }

    #[test]
    fn idle_spin_values() {
        let def = Some(Duration::from_micros(DEFAULT_IDLE_SPIN_US));
        assert_eq!(parse_idle_spin(None), Ok(def));
        assert_eq!(parse_idle_spin(Some(" ")), Ok(def));
        assert_eq!(parse_idle_spin(Some("0")), Ok(Some(Duration::ZERO)));
        assert_eq!(
            parse_idle_spin(Some("50")),
            Ok(Some(Duration::from_micros(50)))
        );
        for never in ["never", "NEVER", " off ", "spin", "-1"] {
            assert_eq!(parse_idle_spin(Some(never)), Ok(None), "{never:?}");
        }
        for bad in ["1.5", "-2", "100us", "on"] {
            assert!(parse_idle_spin(Some(bad)).is_err(), "{bad:?}");
        }
        assert_eq!(
            parse_idle_park_max(None),
            Duration::from_micros(DEFAULT_IDLE_PARK_MAX_US)
        );
        assert_eq!(parse_idle_park_max(Some(0)), Duration::from_micros(50));
        assert_eq!(
            parse_idle_park_max(Some(10_000)),
            Duration::from_micros(10_000)
        );
    }

    #[test]
    fn default_backend_puts_deprecated_last() {
        let pick = |compiled: &[&str]| select_default_backend(compiled);
        // always compiled in, never the default
        assert_eq!(pick(&["shmem", "shmem-dist-emu", "local"]), "local");
        assert_eq!(pick(&[]), "local");
        // the non-deprecated order: ucx, libfabric, rofi_c, ucx-basic
        let all = [
            "rofi_c",
            "libfabric-basic",
            "libfabric",
            "libfabric-safe-basic",
            "ucx-basic",
            "ucx",
            "shmem",
            "local",
        ];
        assert_eq!(pick(&all), "ucx");
        assert_eq!(pick(&["rofi_c", "libfabric", "ucx-basic"]), "libfabric");
        assert_eq!(pick(&["rofi_c", "ucx-basic"]), "rofi_c");
        assert_eq!(pick(&["ucx-basic", "ucx"]), "ucx");
        assert_eq!(pick(&["ucx-basic"]), "ucx-basic");
        // a deprecated backend is never picked over a non-deprecated one
        for other in ["libfabric", "rofi_c", "ucx", "ucx-basic"] {
            for dep in [
                &["libfabric-basic"][..],
                &["libfabric-safe-basic"],
                &["libfabric-basic", "libfabric-safe-basic"],
            ] {
                let mut c = dep.to_vec();
                c.push(other);
                assert_eq!(pick(&c), other, "{c:?}");
            }
        }
        // and only when nothing else is compiled in
        assert_eq!(
            pick(&["libfabric-basic", "libfabric-safe-basic", "local"]),
            "libfabric-basic"
        );
        assert_eq!(
            pick(&["libfabric-safe-basic", "local"]),
            "libfabric-safe-basic"
        );
        // this build
        assert_eq!(default_backend(), pick(&available_backends()));
    }

    #[test]
    fn default_backend_prefers_ucx_over_libfabric() {
        let pick = |compiled: &[&str]| select_default_backend(compiled);
        // in the order available_backends lists them, and reversed
        assert_eq!(pick(&["libfabric", "ucx", "shmem", "local"]), "ucx");
        assert_eq!(pick(&["ucx", "libfabric"]), "ucx");
        assert_eq!(pick(&["rofi_c", "libfabric", "ucx"]), "ucx");
        // without ucx (e.g. a CXI build) libfabric is still the default
        assert_eq!(pick(&["libfabric", "ucx-basic", "local"]), "libfabric");
    }

    #[test]
    fn threads_take_a_count_or_auto() {
        assert_eq!(parse_threads("4"), Some(Some(4)));
        assert_eq!(parse_threads(" 16 "), Some(Some(16)));
        assert_eq!(parse_threads("auto"), Some(None));
        assert_eq!(parse_threads(" AUTO "), Some(None));
        for bad in ["", "four", "-1", "auto4"] {
            assert_eq!(parse_threads(bad), None, "{bad:?}");
        }
        assert_eq!(threads_request_from(Some("4")), ThreadsRequest::Explicit(4));
        assert_eq!(threads_request_from(Some("auto")), ThreadsRequest::Auto);
        let unset = if AUTO_THREADS_BY_DEFAULT {
            ThreadsRequest::Auto
        } else {
            ThreadsRequest::Default
        };
        assert_eq!(threads_request_from(None), unset);
    }

    #[test]
    fn collective_wait_defaults_to_the_fence() {
        for fence in [None, Some(""), Some("fence"), Some(" FENCE ")] {
            assert_eq!(parse_collective_wait(fence), Ok(false), "{fence:?}");
        }
        for own in [Some("own"), Some("Own"), Some(" own ")] {
            assert_eq!(parse_collective_wait(own), Ok(true), "{own:?}");
        }
        // anything else is an error, not silently the default
        for bad in [Some("1"), Some("true"), Some("owned"), Some("none")] {
            assert!(parse_collective_wait(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn flags_follow_one_rule() {
        for on in ["1", "true", "TRUE", "on", "On", "yes", " yes "] {
            assert_eq!(parse_flag(on), Some(true), "{on:?}");
        }
        for off in ["0", "false", "off", "no", "NO", "", "  "] {
            assert_eq!(parse_flag(off), Some(false), "{off:?}");
        }
        // anything else is not a boolean: a typo must not silently mean on or off (before: `2` was on, `false`-like words weren't)
        for bad in ["2", "enable", "y", "maybe", "-1"] {
            assert_eq!(parse_flag(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn sizes_take_plain_bytes_and_binary_suffixes() {
        assert_eq!(parse_size("65536"), Some(65536));
        assert_eq!(parse_size(" 512 "), Some(512));
        assert_eq!(parse_size("4K"), Some(4 << 10));
        assert_eq!(parse_size("512m"), Some(512 << 20));
        assert_eq!(parse_size("4G"), Some(4 << 30));
        assert_eq!(parse_size("1T"), Some(1 << 40));
        assert_eq!(parse_size("4GiB"), Some(4 << 30));
        assert_eq!(parse_size("256MB"), Some(256 << 20));
        assert_eq!(parse_size("64B"), Some(64));
        assert_eq!(parse_size("0"), Some(0));
        // not sizes
        for bad in ["", "G", "4X", "four", "-4", "1.5G", "4 G G"] {
            assert_eq!(parse_size(bad), None, "{bad:?}");
        }
        // overflow is reported, not wrapped
        assert_eq!(parse_size("99999999999999999T"), None);
    }
}
