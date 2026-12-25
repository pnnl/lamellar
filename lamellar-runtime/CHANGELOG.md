# Changelog

This file lists the user-visible changes to the `lamellar` runtime crate. Work-item IDs in parentheses (for example
`UCX-STAB1`) refer to the project's internal tracking and to the commit messages that carry the details and the test
results.

## 0.9.2 — Stability and Performance (2026-12-24)

A stability and performance release, mostly for the network backends. Nothing in it removes or changes public API (some
items are deprecated, see Deprecated): a correct 0.9 program compiles, with Rust 1.100 or later, and behaves as
before. Where a hang, a crash or a silent wrong result used to happen, the run now completes, or it stops with a clear
error. This section lists the changes since 0.9.1.

The fixes were tested on a 32-node InfiniBand cluster (2 to 32 nodes at 16 PEs x 4 threads per node) and, for
start-up, teardown and AM latency, at 512 and 1024 PEs on a larger production cluster.

The repository and release tag also carry three experimental crates, each with its own CHANGELOG: `lamellar-solvers`
and `lamellar-lseda`, published on crates.io as 0.1.0 (their APIs may still change in 0.2), and `lamellar-pde`, which
stays in the repository only until its API is final.

### Fixed

- **UCX: an allocation handle that owned its worker freed the worker before its remote keys.** When an allocation
  handle was the last owner of its UCX worker, the worker was destroyed before the handle's remote keys, and
  `ucp_rkey_destroy` then wrote into the freed worker's memory pool. `UcxAlloc` and `UcxBasicAlloc` now drop their
  remote keys first.
- **UCX: an allocation handle that outlived the world deferred the UCC context teardown past the endpoint close.**
  Allocation handles held the UCC team, and through it the UCC context, whose out-of-band all-gather uses the
  endpoints. Handles now hold a weak reference to the team: the world owns every team, a freed sub-allocation
  destroys its own team as before, and the teardown destroys what is left, then the context, while the endpoints are
  still open.
- **UCX start-up hang with `LAMELLAR_UCX_STARTUP_TIMING` under PMI-1/PMI-2.** With timing on, only PE 0 asked for
  the node count, which is a collective under PMI-1 and PMI-2. That put PE 0 two PMI fences behind the other PEs, so
  start-up hung at every size under `srun --mpi=pmi2`. Every PE now makes the call (EP-START1).
- **UCX deadlocks in barriers at teardown.** The world barriers and `pmi_barrier` blocked in a bare PMI fence without
  progressing UCX. With AM-emulated RMA (RC and UD with more peers than RC's endpoint cap, as at 512 PEs) a peer still
  flushing its teardown flags waited forever, and 4 of 8 runs hung at 32 nodes. They now progress the workers while
  they wait (UCX-TEARDOWN2).
- **Team `drop_barrier` deadlock without worker threads.** The team drop barrier spun without making progress and
  relied on the runtime's worker threads to progress the network. With `LAMELLAR_THREADS=1` and RC+UD it hung. It now
  calls `flush_all()` while it waits, on every backend (UCX-TEARDOWN2).
- **UCX out-of-band waits make progress (F1).** A UCX flush returns at once, without progressing anything, when
  nothing is outstanding. The UCC bootstrap waits and `Worker::wait_all` relied on that flush for progress, so with
  AM-emulated RMA a peer's request was never served and start-up could deadlock. These waits now progress UCX
  (UCX-HARD1).
- **UCX flushes progress every worker.** With several UCX workers, `wait_all` and `wait_rma` waited on the workers one
  at a time. The others made no progress meanwhile, which stalled peers whose emulated operations targeted them. All
  flushes are now issued together, and every worker is progressed until they complete (UCX-HARD1 F7, UCX-HARD2).
- **Other UCX hardening.** Unmanaged atomics now keep their operand alive until UCX has read it: before, it could be
  freed while still in use, and the swap reply was misaligned (F3). A pending flush request is freed when its state is
  dropped (F9). Teardown closes all endpoints at once and waits for the closes (F8) (UCX-HARD1).
- **Stale or reordered messages on the put-based and eager command queues.** Under PCIe relaxed ordering, a
  completed put's data could become visible after the flag that follows it. An eager slot could also show an older
  round's flag again. The receiver then ran a stale message, which could lead to a use-after-free and heap aborts
  (about 6 failures in 200 ucx runs). Flags now carry a sequence number and a checksum of the data, and the receiver
  waits until both match (UCX-STAB1).
- **`array_ops` example at large PE counts.** It printed whole arrays from every PE and could stall the put queue. It
  now prints them only up to 4 PEs (UCX-STAB1, PUTQ-HANG1).
- **Memory leaks in the PMI layer.** PMIx `get` and `put` leaked the values and key strings handed to and from PMIx,
  and PMI-1/PMI-2 leaked their key strings. Per call, a PMIx get fell from about 2.9 KB to about 1 KB (the rest is
  inside the PMIx library), and a PMI-2 get from 32 B to about 0. A non-string PMIx value is now an error instead of
  a null dereference (PMI-LEAK1).
- **UCX world teardown frees the on-node shared-memory heaps in parallel.** Before, the freeing of the heaps on a
  node was serialized. Each PE now closes its peers' segments first and its own last, so the heaps on a node are
  freed in parallel: world drop at 2 nodes x 16 PEs fell from 5.8 s to 3.0 s (UCX-TEARDOWN-MR1).
- **A dropped, unpolled AM handle no longer leaks the Darcs in its result.** If an `AmHandle`, `MultiAmHandle` or
  task-group handle received its result and was then dropped without being polled, the Darc references serialized
  in that result were never given back, so the owner's Darc drop never finished. They are now released
  (AMH-DROP1).
- **`gather_all` and the other gathers on an array with uneven local lengths.** On a Block or Cyclic array whose
  length is not a multiple of the PE count, a gather where each PE passed its own `num_elems_local()` silently lost
  elements or returned padding. Such arrays now take the checked put/get path, so a length mismatch panics on every
  PE with both descriptions instead of returning wrong data (LI-08).
- **A PE started with only `LAMELLAR_PE_ID` and `LAMELLAR_NUM_PES` counts as launched.** Before, it re-executed
  itself under the bundled launcher and started a whole new job per PE (LI-10).
- **PMI-1 job id.** The PMI-1 backend no longer takes the job id from `PMI_ID` (a per-rank id on some launchers) or
  `PMIX_APPNUM` (the same for every job), so all ranks agree on it and on the shared-memory segment names built from
  it (PMI-JOBID1).
- **ucx-basic start-up race and teardown barriers.** The `ucx-basic` backend had the same bare PMI barriers as `ucx`:
  at teardown, and at start-up between the warm-up puts and the initial allocations. They now progress the worker
  while they wait (UCX-BASIC-PROG1).
- **libfabric world teardown no longer stalls about 7 s in `fi_close(domain)`.** Memory of allocations dropped during
  teardown is now released after the domain and fabric close, so the verbs MR cache deregisters pages that are still
  mapped. World drop at 2 nodes x 16 PEs fell from 8.9-9.2 s to 1.9-2.0 s (LF-TEARDOWN1).
- **ucx-basic flush and request clean-up.** A pending flush is freed when its state or its request is dropped
  (UCX-HARD2).
- **A memory registration that fails on one PE fails the collective on every PE.** When one PE could not allocate
  or register memory during a collective allocation or registration, it panicked (ucx) or returned early on its own
  (libfabric, rofi_c), and the other PEs waited in the key exchange forever. Every PE now takes part in the exchange: a
  PE that failed sends a failed-entry marker, and every PE of the collective releases what it registered and returns
  the error (the `try_*` calls, such as `try_register_external_shared_mem_region`). `alloc_shared_mem_region` and the
  array constructors, which have no fallible form, abort on every PE with the message, where before one PE panicked
  and the others hung (REG-ERR1).
- **An operation no longer runs twice when its handle is polled and then blocked on or spawned.** A handle polled
  once before it was ready (a manual `poll`, `select!`, a timeout wrapper) and then `block()`ed on or `spawn()`ed
  posted its operation a second time on every network backend: an atomic on a `SharedMemoryRegion` or
  `NetworkAtomicArray` was applied twice, a get read twice, a `put` could free its staging buffer while the network
  still read it, and a collective posted twice gave wrong results or hung. `block()` on an array `fetch_add`,
  `compare_exchange` or `load` handle that had already returned its value from `poll` ran the operation again on every
  backend. Each operation is now posted exactly once per handle (OP-REPOST1).
- **Dropping an in-flight operation no longer frees memory the network still writes.** A `fetch_*` or
  `compare_exchange` handle dropped after its first poll (on `ucx`, `ucx-basic` and the libfabric-basic backends), an
  RDMA get handle dropped after it started (`get`, `get_buffer`, `get_into_buffer`, on `ucx`, `ucx-basic`, `rofi_c`
  and the libfabric-basic backends), and a native `libfabric` collective future dropped before it finished freed
  buffers the network could still write; on ucx this corrupted the heap. The drop now waits for that one operation,
  or, for a libfabric collective, keeps its buffers until it completes (LF-BASICDROP1, UCX-DROP1, NET-1,
  LF-COLLDROP1).
- **Atomic subtract on floating-point values.** The network backends negated a float operand by flipping bytes, so
  an `f64` `atomic_sub(2.5)` from 100 gave 98.25 instead of 97.5 (memory-region `atomic_sub`/`atomic_fetch_sub`,
  `NetworkAtomicArray` and `UnsafeArray` sub on backends with float atomics; wrong since 0.9.1). The operand is now
  negated once per operation (AUDIT-ATOMSUB1).
- **Darc drop and conversion.** A Darc that a running active message still held could be freed on the other PEs when
  every PE dropped its own copy (C1). A Darc returned from a remote active message was counted twice, so its drop
  never finished (C3). A Darc handle that arrives after its Darc was freed now panics with a message instead of
  resolving to whatever lives at that address (C2). `wait_all` no longer waits for live `WeakDarc`s, which hung it,
  and a Darc made by `WeakDarc::upgrade` and dropped while the Darc was being freed no longer hangs (DARC-WAIT1,
  DARC-UPG1). The counters are read atomically (C6), and remotely written Darc, team and barrier words are polled
  atomically (DARC-REVIEW1, CORE-9).
- **`GlobalRwDarc` conversions and locks.** A lock taken right after `into_globalrw` could crash the lock-owner PE
  (`invalid darc inner ptr`, SIGSEGV) or hang: the conversion now returns only once every PE has the lock in place
  (GRWD-DROP1). `into_darc` or `into_localrw` right after a lock guard's drop no longer hangs at one thread per PE
  (GRWD-T1).
- **libfabric waits.** A blocking put, get or `wait_all` could wait for good while other threads kept issuing
  operations; it now finishes once its own operations are done (T-23). A wait on a failed operation no longer spins
  forever: libfabric panics with the decoded completion error, and with `ROFI_WAIT_TIMEOUT_MS` set a wait on a dead
  peer ends with an error that names it (T-10, AUDIT-LFWAIT1).
- **libfabric local memory descriptors.** An RDMA operation whose local buffer was registered in a different
  allocation than the one written or read got the wrong descriptor and failed with a local protection error, which
  panicked the PE: `LocalLockArray::get_buffer` from 4 KiB, `put_buffer` from a `SharedMemoryRegion` into an array
  from 4 KiB, and `get_into_buffer` into a `SharedMemoryRegion`-backed buffer from 512 B (LF-LLGB1).
- **UCX endpoint creation no longer hangs on some Linux kernels.** The bundled UCX 1.20.0 waited forever in
  `ucp_ep_create`, and with it world creation, on kernels that send the netlink end-of-dump marker in the same
  datagram as the last routes (Ubuntu 5.15.0-198 and the linux-azure 5.15.0-1123 and later kernels), whenever `tcp` or
  a RoCE device was among the UCX transports. The bundled UCX carries the upstream fix (openucx/ucx PR 12182, in UCX
  1.24); a system UCX given with `UCX_DIR` is unchanged (UCX-NETLINK1).
- **UCX start-up with `UCX_TLS=rc_verbs,ud_verbs`.** With plain-verbs RC, UCX emulates Lamellar's atomics with active
  messages, and the start-up warm-up stopped driving UCX too early, so 5 of 24 start-ups hung on 2 nodes. It now
  keeps driving UCX until every PE has finished the warm-up (UCX-RCV1). When no enabled UCX transport can reach a
  peer, the panic now names both PEs, the UCX status, `UCX_TLS`, `UCX_NET_DEVICES` and settings that work, instead
  of a bare `Err(Unreachable)` (UCX-TLS1).
- **UCX and libfabric in one program.** With UCX and a libfabric-based backend compiled in, UCX's load-time memory
  hooks hide unmaps from libfabric's MR cache. A PE started by `srun`, `prterun` or `mpirun` without
  `UCX_MEM_EVENTS=no` used to hit a short panic when the fabric opened; the world builder now stops first with an
  error that explains the problem and gives the exports for each launcher. The built-in launcher already sets the
  variable, and `ucx` runs are unaffected (UCX-LF-COEXIST1).
- **Linking a shared system libfabric no longer needs rdma-core.** The libfabric backends added `-lrdmacm -libverbs`
  and other libraries to the link even for a shared `libfabric.so`, which failed on hosts without rdma-core
  development files, such as Slingshot systems with the vendor libfabric. They are now added only for a static
  libfabric, as in the default bundled build (LINK-SHARED1).
- **Array transfers and ranges are checked.** `put_buffer`, `get_buffer` and `get_into_buffer` past the end of an
  array or sub-array panic on the calling thread on every array type and distribution; before, some were silently
  clamped (a get returned zeros, a put wrote nothing) and Cyclic ones panicked in a handler on a runtime thread.
  Zero-length transfers and arrays work. An inverted range such as `10..5` in `sub_array` or `sub_region` panics in
  every build profile; release builds used to create a sub-array of length 2^64 - 5. A sub-array converted to a
  generic `AtomicArray` no longer indexes past its lock table (ARR-5, ARR-6, ARR-6b, ARR-11, ARR-12, ARR-12c, ARR-13).
- **One-sided iterators.** Iterators over an empty array yield nothing instead of panicking (ARR-12b). `skip` and
  `step_by` on buffered one-sided iterators yield the right elements (ARR-OS1). `skip(n).chunks(k)` and
  `step_by(s).chunks(k)` cut their chunks from the skipped or stepped elements, `chunks(k).step_by(s)` and
  `chunks(k).skip(n)` yield the right chunks, and `zip` through `into_stream()` no longer drops an item (ARR-SKCH1).
  `step_by` on more than 2^24 local elements no longer skips one.
- **`compare_exchange_epsilon` on atomic arrays.** The element and iterator forms retried against the caller's value
  instead of the observed one, so a stored value within epsilon but not equal looped forever (ARR-7). On signed
  types the distance could come out negative and swap wrongly; it is now unsigned, and an epsilon of 0 or less never
  swaps, as the documentation says (ARR-10).
- **Barrier with several threads per PE.** A thread waiting for its turn gave up after
  `LAMELLAR_DEADLOCK_WARNING_TIMEOUT` and ran its barrier out of order, which could hang a peer. It now warns and
  keeps waiting (CORE-11).
- **Sub-team active messages ran with the parent team.** Inside an AM sent on a sub-team, `lamellar::team` was the
  parent team (a 2-PE sub-team of a 3-PE world reported 3 PEs) (BE-AM1).
- **`#[lamellar::main]` with a `main` that returns `Result`** now compiles, including `std::result::Result` and
  `anyhow::Result` return types (LCH-6).
- **The single-thread executor with the program's own threads.** A `std::thread` of the program that spawns tasks or
  sends AMs and waits for them with `wait_all` no longer hangs while the main thread is busy (SCHED-ST1). The "calling
  ... from within an async context" warnings no longer fire on the program's own threads, where with
  `runtime-warnings-panic` they were panics (SCHED-WARN1).
- **Panics.** A panic hook the program installed before building the world still runs, and the standard panic
  message is printed as well as Lamellar's (H-17). A panic the program catches leaves the runtime working. An uncaught
  panic on the main thread with `LAMELLAR_PANIC_ABORT=0` ends the PE with 101 instead of hanging in shutdown. For a
  panic on a runtime thread, the panic shutdown now runs: it tells the other PEs, which end too, where in 0.9.0 its
  lookup always failed and the job was left to the launcher (PANIC-SHUT1).
- **Shared-memory segments.** Segment names carry a per-job token, so two jobs started at once on one node without a
  launcher job id no longer pick the same names and hang (T-22). A killed or aborted job no longer leaves `lamellar_*`
  names in `/dev/shm`: every name is removed as soon as all PEs have mapped it, and at start-up each process removes
  its own user's stale names whose owner is gone (`LAMELLAR_SHM_SWEEP=0` turns that off) (SHM-LEAK1). The posix
  segment creator never adopts a pre-existing object, and attachers check its owner and mode, so another local user
  can no longer pre-create a segment and get access to a job's on-node memory (NET-2).
- **The `local` backend frees its allocations**; a long-running program that allocated in a loop grew without bound
  (T-16).
- **rofi_c and the bundled ROFI.** A failed RDMA operation no longer makes later waits hang or leaves ROFI's lock
  held, completion errors are reported (a sign error ignored them), an unusable provider at start-up returns an error
  instead of a segmentation fault, and ROFI calls during or after shutdown return an error. The backend's `wait_all`
  and per-thread waits panic with the ROFI error instead of going on as if the data had arrived (ROFI-B2). On one PE,
  RMA and atomics to the PE's own memory work (ROFI-B3). Put and get check the remote window, as on the other backends
  (ROFI-OOB1). Memory registration and the atomic queries run under ROFI's lock, and an unrelated operation's error no
  longer ends a barrier early (ROFI-B1, ROFI-R17). The operand of an unmanaged atomic is kept until a wait completes
  it (T-23).
- **Clear errors instead of undefined behaviour.** Out of memory in a memory-region allocation aborts with a message
  instead of a null write. An active-message reply to a PE above 65,535 panics with a message instead of being
  misrouted. A serialized Darc decoded as a different item type, and a type-erased byte array converted back to an
  `UnsafeArray<T>` of the wrong element size or alignment, are refused (H-2, H-5). An active message whose serialized
  size changes while it is sent (its data mutated by another thread) is sent with the size it has and warns once per
  AM type, instead of panicking or sending stale bytes (BE-AM2).
- **Memory-safety review of the unsafe code.** Shared views instead of `&mut` over memory that other PEs write,
  uninitialised storage instead of zeroed `T` for network results and scratch, unaligned reads of `ArrayOps`
  operands, and documented `# Safety` contracts, across the backends, arrays, memory regions, Darcs and the scheduler.
  No behaviour change for correct programs (BE-ATOM2, BE-BUF1, BE-COLL1, BE-COLL4, BE-DARC1, BE-MR1, BE-UA1 and
  others; H-25, MR-ATOM-ZERO).
- **Batched array operations** no longer divide by zero when `LAMELLAR_BATCH_OP_THREADS=0` or the task cap exceeds the
  batch length (PERF-BATCH1).
- **lamellar-openshmem: collectives on a `SHMEM_SYMMETRIC_VA` heap on the single-node backends.** With
  `SHMEM_SYMMETRIC_VA` on the `shmem` and `shmem-dist-emu` backends, the symmetric heap is an external registration,
  which has no runtime memory-region collectives, so a reduction, broadcast or gather panicked inside the C shim and
  aborted the program (also with lamellar 0.9.1 from crates.io). The shim now uses its own pull-based collectives
  there; `ucx`, `libfabric` and the non-VA heap are unchanged. In this repository the shim builds against the in-tree
  runtime, with its own `ci/local-checks.sh`, and its README now states the OpenSHMEM 1.4 subset it implements, the
  Rust versions (1.95 for the published crate, 1.100 inside this repository) and the bundled libfabric 2.8.0.

### Changed

- **Idle worker threads park after a bounded spin (default executor).** A worker thread that has run no task for
  `LAMELLAR_IDLE_SPIN_US` (default 200 µs) sleeps until a task is queued, or for at most `LAMELLAR_IDLE_PARK_MAX_US`
  (default 2 ms) before it looks again. One worker per PE never parks and keeps polling the network, so a computing PE
  still serves the others; the main thread is unchanged. The backends' polling tasks no longer count as work. Before,
  every thread of every PE spun, so with all cores of a node in use a busy system daemon preempted a PE thread, and a
  preempted thread on a barrier's critical path stalled every PE for 120-250 ms. `LAMELLAR_IDLE_SPIN_US=never` restores
  the old behaviour (IDLE-PARK1).
- **Division or remainder by zero on an on-node `AtomicArray` element panics on the calling thread.** With the
  direct path for single-element operations, a `div`/`rem` (or `fetch_div`/`fetch_rem`) by zero on an element of this
  PE or a same-node PE now panics where it is called, instead of in the owning PE's active message. Elements on other
  nodes, and runs with `LAMELLAR_ATOMIC_ARRAY_DIRECT=off`, behave as before (PERF-ATOM2).
- **Minimum supported Rust version: 1.100** (was 1.95). Cargo's MSRV-aware resolver keeps older toolchains on 0.9.1.
- **Default backend order.** When several network backends are compiled in and `LAMELLAR_BACKEND` is unset, the first
  of `ucx`, `libfabric`, `rofi_c`, `ucx-basic` is used, then the deprecated `libfabric-basic` and
  `libfabric-safe-basic`, else `local`. Before, `libfabric` and `rofi_c` came ahead of `ucx`, and the libfabric-basic
  backends ahead of `ucx` and `ucx-basic`. Only builds with `enable-ucx` and `enable-libfabric` (or `enable-rofi-c`)
  both compiled in change; `LAMELLAR_BACKEND=libfabric` restores the old choice (T-27).
- **Two start-up warnings about thread placement, once per node.** The thread count is now decided after the PE is
  placed, and the oversubscription warning compares it with the PE's share of the node, not with the whole machine:
  8 unbound PEs on a 64-core node, each starting 64 threads by default, now warn (PERF-TUNE1). When a launcher bound a
  PE to fewer cores than its threads, or to cores another PE of the node shares (a plain `prterun --np N --host ...`,
  or `--map-by ppr:N:node` without `--bind-to`), a warning names the cores and the fix: `--bind-to none`
  (`srun --cpu-bind=none`) or `--map-by ppr:N:node:PE=<threads> --bind-to core`. Barriers and gets were 4-1000x slower
  under such bindings in our tests (PLACE-BIND1). `LAMELLAR_LAYOUT_WARNING=0` silences both. `set_num_threads` now
  also sizes the share of a PE alone on its node, as `LAMELLAR_THREADS` did.
- **Polling a handle to `Ready` and then awaiting or blocking on it panics** with "handle already completed and its
  output was taken", where before it re-ran the operation, returned an empty value or panicked with an internal
  message, depending on the backend. This covers memory-region handles and the array handles that return a value;
  handles whose result is `()` still return at once. Code that polls by hand must keep the value the `Ready` poll
  returned (OP-REPOST1).
- **Into-buffer reductions require `buffer.len() == len`** on every array type and `SharedMemoryRegion`, and panic
  otherwise; the old `AtomicArray` docs allowed a longer buffer. For `_at_pe` only the root checks (BE-COLL5).
- **Mismatched collectives are detected.** A put/get collective on a memory region or array whose operation, length
  or ticket differs between PEs, or that only some PEs dropped, now panics on every PE with both sides' details
  instead of hanging or returning wrong values. It costs about 0.3 µs per collective (H-14).
- **`block_on` futures run only on the calling thread** (default and single-thread executors). Before, a woken
  `block_on` future could resume on a worker thread, which is undefined behaviour for a future holding an `Rc`, a
  `RefCell` borrow or a `MutexGuard` across an `.await`, and a panic could unwind past a future that was still queued.
  Work a `block_on` body does between awaits is no longer stolen by idle workers. A panic in another task that the
  waiting thread ran, and that nothing caught, now ends the process with the world's panic shutdown (BE-SCHED1).
- **`WeakDarc::upgrade` returns `None` in two more cases:** for a `WeakDarc` taken before its Darc was converted with
  `into_localrw`, `into_globalrw` or `into_darc`, which used to upgrade to a Darc of the wrong type (CORE-1), and once
  the drop of that Darc has started on this PE, which used to give a Darc the distributed drop did not see
  (DARC-UPG2). A `WeakDarc` is 8 bytes larger.
- **A Darc drop or conversion that waits a long time only warns.** After `LAMELLAR_DEADLOCK_WARNING_TIMEOUT` it names
  the Darc, the state it waits for and the PEs that have not reached it, repeats that, and keeps waiting; it used to
  start a restart round that each PE decided on alone (DARC-REVIEW1).
- **`GlobalLockArray` collective guard.** `Deref` on a `collective_write_local_data()` guard panics while a collective
  issued through that guard is still running, which raced with it (BE-GLC1).
- **`FI_PROVIDER` without `off_coll`.** A provider list that filters out libfabric's `off_coll` provider (for example
  `FI_PROVIDER=verbs`) now prints a warning at start-up on the `libfabric` and `rofi_c` backends, with the fix
  (`FI_PROVIDER="verbs,off_coll"`); start-up still fails as before (OFI-ENV1).
- **libfabric `NetworkAtomicArray::load` uses the NIC's atomic read.** A capability query always failed, so every load
  went through an active message while stores and fetch operations used the provider (LF-LOAD1).
- **The bundled libfabric is 2.8.0** (was 2.7.0). Fine-grained remote gets are 9-20% faster on `libfabric` and 5-15%
  on `rofi_c` (2 nodes, verbs). Lamellar's patch for large RxM collective transfers is kept; an `OFI_DIR` libfabric
  is unaffected.
- **Smaller behaviour changes.** `step_by(0)` panics (it was already broken). Debug builds only: `block_on` on the
  tokio executor from a thread that drives async tasks panics with a Lamellar message saying to `.await` instead.
  ROFI is supported on Linux only; its unused macOS code was removed.
- **`LAMELLAR_UCC_OOB` defaults to `ring`.** The UCC bootstrap allgather is now a ring instead of a gather through the
  team's first PE. It was the fastest mode from 4 to 32 nodes, and world build at 32 nodes took 7.8 s, against 8.0 s
  for `root` and 10.3 s for `pmi`. Ring mode doubles the registered bootstrap buffer, to about 16 MiB per PE at 512
  PEs. An unknown value warns and uses `ring` (UCX-OOB1).
- **libfabric relaxed ordering is `auto`.** `LAMELLAR_LF_MR_RELAXED_ORDERING` takes `0`, `1` or `auto`, and the
  default is `auto`: on for the AMD CPUs where UCX also turns it on (Naples to Turin), off elsewhere. With RO on,
  flag writes go through a second, strict-order registration of each region, so a flag can never pass the data it
  guards. This adds no network operation per message (LF-RO1, LF-RO2).
- **`drop_barrier` calls `flush_all()`.** The team drop barrier now progresses the network on every backend, not only
  on UCX (UCX-TEARDOWN2).
- **Fewer dependencies.** The `shared_memory` crate (unmaintained since 2022) is replaced by a small internal wrapper
  over `shm_open`/`mmap`, which checks ownership on the mapped object itself (DEPS-SHM1). The optional `tokio`
  dependency now enables only `rt-multi-thread`, not `full`, so a program that uses `tokio::time` or `tokio::net`
  enables those features itself, as it must anyway (DEPS-TOKIO1).

- **Backend guidance: UCX and libfabric are two supported, comparable backends.** Choose between them by
  circumstance (fabric, launcher, CUDA needs) rather than treating one as the default choice. At 512 PEs (32 nodes x
  16 PEs) the libfabric single-target AM latency (p50) was 32 µs against 37 µs for UCX, and libfabric start-up and
  teardown were faster at that scale. When several backends are compiled in, UCX stays first in the default order
  (see the default backend order above), which CUDA support needs (BACKEND-GUIDE2).

- **Documentation: `AtomicArray` or `NetworkAtomicArray`.** An `AtomicArray` runs every operation on a remote element
  as an active message on the owner PE, so that it stays coherent with the owner's local accesses on every backend
  (network-device atomics, as on InfiniBand ConnectX adapters, are not coherent with CPU atomics). This has been so since
  0.9.0 and is not new in this release, but in 0.8 `AtomicArray::new` used network atomics whenever the backend had them,
  and the 0.9.0 notes did not say that this changed. A blocking remote `fetch_add` on an `AtomicArray<u64>` took about
  50-85 µs with `ucx` on InfiniBand (1-2 nodes, 16 PEs x 4 threads per node), and about 36 µs to a PE on another node
  with this release's faster single-element operations (see Performance), against about 5 µs on a
  `NetworkAtomicArray<u64>`. Codes that mostly do single-element remote atomics on counters, flags or slot reservations,
  waiting for each one, should use `NetworkAtomicArray` (same operation API; `NetworkAtomicArray::new` or
  `into_network_atomic()`); with many operations in flight at once, `AtomicArray`'s aggregated messages stay faster. Its
  restrictions: built-in integer element types only; on `ucx` only the 32- and 64-bit types have device atomics
  (`min`, `max`, `mul`, `div`, `rem` and the shifts are emulated with a compare-and-swap loop; operations on 8- and
  16-bit types panic); where the device is the atomic domain, the owner's own updates, the `local_data()` accessors and
  batched operations also go through the device, one element at a time, so data mostly updated by its owner or in
  batches is faster in an `AtomicArray` (a random million-index `batch_add` per PE was 200 times slower on a
  `NetworkAtomicArray` with `ucx` at 2 nodes); plain writes (`put`, raw local slices) must not be mixed with atomic updates
  of the same elements. On `libfabric` over `verbs;ofi_rxm`, `ucx` with `UCX_ATOMIC_MODE=cpu`, `rofi_c` over `verbs`
  and the single-node `shmem` backend, the atomics are coherent with the CPU and local operations stay CPU atomics.
  The `AtomicArray` and `NetworkAtomicArray` API docs and the `array` module docs ("Choosing between AtomicArray and
  NetworkAtomicArray") describe the choice (PERF-ATOM1).
- **`LAMELLAR_THREADS` documentation.** The count includes the main thread; with 1 there is no worker thread, so
  active messages sent to the PE run only while its main thread is inside a blocking call (LI-05).

### Deprecated

All of these still work as before and are to be removed in 0.10.

- **The `libfabric-basic` and `libfabric-safe-basic` backends** (`Backend::LibfabricBasic`,
  `Backend::LibfabricSafeBasic`, features `enable-libfabric-basic` and `enable-libfabric-safe-basic`): slower than
  `libfabric` on every measured workload. Starting one prints a one-time warning. Use `libfabric`.
- **The `lamellar2` and `lamellar3` executors** (`ExecutorType::LamellarWorkStealing2` and `3`): experimental,
  unmaintained and slower than the default `lamellar` executor in most configurations. Selecting one by
  `LAMELLAR_EXECUTOR` prints a one-time warning.
- **The tokio executor** (`ExecutorType::Tokio`): a one-time warning is printed when it is selected, or when the
  `tokio-executor` feature makes it the default. From tokio code, keep the default executor, `.await` Lamellar
  handles, and make blocking calls from `spawn_blocking`.
- **`LamellarArrayReduce`** (no implementors) and `AtomicArray`'s `*_all_in_place` methods (not implemented; the
  `NetworkAtomicArray` and `UnsafeArray` ones work).

### Added

- **`RuntimeWarning::LiveAllocsAtUcxTeardown`.** Reports UCX allocation handles that are still alive at the UCX
  teardown. It never panics; `LAMELLAR_TEAM_DROP_WARNING=0` silences it.
- **`LAMELLAR_UCC_OOB` modes.** `ring` (the default), `root` (the old gather through the team's first PE) and `pmi`
  (through the PMI key-value store; world-sized teams only, other teams use `root`) (UCX-OOB1).
- **A clear abort for failed UCX operations.** After a transport error (for example "Transport retry count
  exceeded"), every thread used to panic with a bare `EndpointTimeout`. Now one message names the operation, the PE,
  the peer or worker, the UCX status, the transport lanes and the relevant UCX settings, and then the process aborts. A
  flush that completes with an error is reported, not taken as success (UCX-ERR1).
- **UCX start-up diagnostics.** `LAMELLAR_UCX_STARTUP_TIMING=1` prints per-phase start-up times (PE 0's time, and
  the minimum and maximum over PEs). `LAMELLAR_UCX_INFO=1` prints the transport lanes. `LAMELLAR_UCX_WARMUP=0` skips
  the start-up warm-up (default on). PE 0 warns when UCX has to emulate RMA or atomics with active messages
  (UCX-EP1, UCX-EP2).
- **Model checks of the runtime protocols.** The `verification/` directory has Stateright, SPIN and loom models of
  the Darc drop, conversion and lock protocols, and a Stateright model of UCX start-up and teardown progress, with
  their bounds, state counts and run times (VERIFY-DARC1, VERIFY-UCX1).
- **`LAMELLAR_THREADS=auto`:** each PE runs one thread per core of its share of the node, as placement gives it (the
  launcher's binding, or the node's cores divided among its PEs). The default is unchanged (PERF-TUNE1).
- **`LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT=own`:** a blocking collective on the `libfabric` backend waits only for its own
  completion, instead of for every operation the PE has in flight (the default, `fence`). Small `sum_all` and
  `gather_all` were 5-20% faster with it on 2 nodes; with `own`, call `wait_all()` for earlier puts and gets.
- **libfabric on the CXI (HPE Slingshot) provider, untested on CXI hardware.** With `LAMELLAR_ROFI_PROVIDER=cxi` the
  `libfabric` backend runs on CXI, reading what differs from the provider at run time. The runtime README has the
  checklist we would like testers to run.
- **`ROFI_WAIT_TIMEOUT_MS`, a wait deadline on `rofi_c`.** A dead peer ends the job instead of hanging it: every
  blocking ROFI wait gives up after that long without progress, and Lamellar's own waits (`barrier`, `wait_all`,
  `.block()`) check that the other PEs still answer, then panic naming the one that does not. Unset, nothing changes
  (ROFI-B2, ROFI-B2-LAM1).
- **`ci/local-checks.sh`,** the pre-release checks (formatting, builds, tests, lints, clippy ratchets, cargo-deny) as a
  script for a workstation, a cluster node or a VM; the GitHub workflows run only when started by hand.
- **`ci/prog-check`.** A source check for UCX waits that do not progress the network, run by `ci/local-checks.sh`
  (LINT-PROG1). The clippy ratchet now also runs per network backend (ucx, ucx-basic, libfabric, rofi-c).
- **New examples and diagnostics:** `startup_teardown_probe` (world build and teardown time per PE), `ro_order_stress`
  (put ordering under relaxed ordering), `lfbw_get` (concurrent gets), `unmanaged_atomic_drop_stress`,
  `pmi_leak_check` (feature `pmi`), and opt-in libfabric counters (`LAMELLAR_LF_DIAG=1`) (UCX-HARD1, UCX-RO1, LF-BW1,
  PMI-LEAK1). The `am_latency`, `coll_latency` and `rdma_op_latency` benchmarks gain environment knobs for target PE,
  message-size and iteration caps; their defaults are unchanged (BE-CMP1).
- **A warning when the world is dropped while team handles are alive.** When the last `LamellarWorld` handle is
  dropped while a team handle (a `world.team()` clone, a sub-team) or another object created from the world is still
  alive on the PE, the world's teardown waits for it, which hangs if that object is only dropped later on the same
  thread. The world now names the live handles before its collective teardown, and warns again when the wait passes
  `LAMELLAR_DEADLOCK_WARNING_TIMEOUT`. `LAMELLAR_TEAM_DROP_WARNING=0` silences both; with the `runtime-warnings-panic`
  feature the first warning panics, so the hang becomes an exit. Teardown itself is unchanged (TEAM-DROP-WARN1).
- **`LAMELLAR_UCX_LOW_MEMORY`: smaller UCX receive queues (opt-in).** Each UCX worker holds about 130 MB of resident
  memory on mlx5 InfiniBand, mostly receive queues, so about 0.5 GB per PE with the default 4 workers.
  `LAMELLAR_UCX_LOW_MEMORY=1`, or `LamellarWorldBuilder::with_ucx_low_memory(true)`, sets the rc, dc and ud receive
  queues to 256 entries and the send- and receive-buffer pool growth to 64; a `UCX_*` variable set in the environment
  keeps its value. It must be the same on every PE. With 4 workers, resident memory per PE fell from 1014 MB to 658 MB,
  with no measurable slowdown over 40 metrics on 2 nodes and on a 16-node subset. Caveat: Lamellar uses UCX for RMA and
  atomics only, which take no receive-queue entries; a program that adds heavy UCX active-message traffic of its own,
  or that runs with AM-emulated RMA, may be slower with it. `ucx` backend only; the default is unchanged
  (UCX-THREAD-MEM1).

### Performance

- **Single-element `AtomicArray` operations are 2-3x faster to other nodes and about 100x faster on the node.**
  - *Ops to another PE.* A single `fetch_*`, `load`, `swap` or `compare_exchange` on one element of a built-in
    scalar type used to return its result through a one-sided memory region: an RDMA get by the caller, a release
    message, and an owner task polling until the release arrived. The result now comes back in the operation's AM
    reply. A `fetch_add` on 2 nodes x 16 PEs to a PE on the other node went from 79 µs to 36 µs on UCX, and from 119 µs
    to 42 µs on libfabric. This covers every array type that sends single ops as AMs.
  - *Ops on the node.* On a native `AtomicArray` (integer element types), an op on an element of this PE, or of a
    same-node PE whose memory the backend maps through its on-node shared memory, now runs directly. It uses the same
    CPU atomic the owning PE uses, taking about 0.5 µs instead of 55-67 µs.
  - *Coherence.* It is unchanged: both paths use the owner's CPU atomics, and no NIC atomics are used.
  - *Turning it off.* `LAMELLAR_ATOMIC_ARRAY_DIRECT=off` disables the direct path.
  - *Unchanged.* Batch operations, generic (lock-based) atomic arrays and sub-team arrays (PERF-ATOM2).
- **libfabric broadcast, small all-gathers and large all-reduces are much faster.** libfabric's collective provider runs every
  all-gather as a ring of `P - 1` dependent steps and every broadcast as a scatter followed by that ring, and its
  all-reduce sends the whole buffer in every round. Memory region and array collectives on the libfabric backend now
  choose by operation, size and team size:
  - small all-gathers (up to 4 KiB in all, 2 KiB on teams under 16 PEs, and up to 64 B per PE on teams of 16 PEs or
    more) run as one bitwise-OR all-reduce over the zero-padded result, `log2 P` rounds, with the same bits;
  - every broadcast, all-reduces from 16 KiB per PE (not in-place ones), and larger all-gathers on teams of up to 64
    PEs (up to 128 PEs for up to 1 KiB per PE) run as the runtime's own put/get algorithms. The all-reduce keeps the
    provider's recursive-doubling order, so float results are the same bits;
  - larger all-gathers on larger teams stay on the provider's ring: the put/get all-gather does `P` gets per PE, and
    at 256 and 512 PEs it was up to 1.5x slower than the ring (LF-COLL3);
  - the put/get all-gather now issues its loads together instead of one PE after another (on every backend that uses
    it).

  At 2 nodes x 16 PEs: `gather_all` 8 B 141 -> 33 µs, `broadcast` 152 -> 41 µs, `sum_all` 32 KiB 633 -> 160 µs,
  `gather_all` 32 KiB 2.4 -> 1.3 ms. At 32 nodes x 16 PEs: `gather_all` 8 B 3.6 -> 0.3 ms and 64 B 3.6 -> 2.3 ms,
  `broadcast` 3.6 -> 0.3 ms, `sum_all` 32 KiB 2.9 -> 1.3 ms; larger all-gathers as before. `LAMELLAR_LIBFABRIC_COLL_MANUAL=none` restores the provider's algorithms, and a
  list (for example `allgather,broadcast`) forces the put/get algorithm for those collectives. Two behaviour changes
  for the collectives that now take the put/get path: a blocking one no longer also waits for this PE's earlier puts
  and gets, as the libfabric provider path did in its default `fence` mode (`wait_all` is the documented fence); and
  dropping one part-way through (polled, then dropped before it completes) is the put/get path's documented error
  (H-14): later collectives on that array or region panic, where the provider path tolerated it (LF-COLL2).

- **libfabric active-message latency grows only slightly with the PE count.** Every allocation and sub-allocation used
  to copy a per-PE table of remote regions, several times per message: about 1 µs per PE per round trip. They now
  share one table. A single-target 8 B AM now takes about 25 µs at 2 to 64 PEs on 2 nodes (before: 29 µs at 2 PEs,
  88 µs at 64 PEs) and about 32 µs at 512 PEs (before: about 570 µs) (AM-LAT-LF1).
- **libfabric gets are faster, small and large.** The backend opens its domain with `FI_THREAD_DOMAIN` and serializes
  its own libfabric calls under one process-wide lock (a spin lock by default; `LAMELLAR_LF_FABLOCK=parking_lot` or
  `std` selects another), so a thread posting an operation no longer contends with the receive loop's completion reads
  on the provider's endpoint lock. A get into an unregistered destination of at least `LAMELLAR_LF_OPREG_MIN` bytes
  (default 1 MiB; 0 always stages) registers the destination for that one operation, so the data lands in place
  without a staging copy. Completion-queue reads take up to `LAMELLAR_LF_CQ_BATCH` entries at a time (default 32). On
  2 nodes over verbs, `rdma_op_latency` get went from 3.56 to 3.43 µs and put from 3.17 to 3.04 µs; with 32 gets in
  flight, an 8 B get took 1.77 µs instead of 2.74 µs and 4 KiB gets reached 2.33 GB/s instead of 1.36 GB/s; a single
  4 MiB get reached 11.3 GB/s instead of 6.1 GB/s. `LAMELLAR_LF_THREADING=safe` restores `FI_THREAD_SAFE`
  (LF-GET-SMALL1).
- **Large libfabric gets into unregistered memory use bounded staging, and a multi-PE `get_buffer` lands once.** A
  staged get larger than `LAMELLAR_RDMA_STAGING_MAX` (16 MiB on libfabric) used to take one exact-size block of the
  runtime heap, or, when the heap could not supply one, went straight into the unregistered buffer. It now goes
  through pooled staging blocks of at most `LAMELLAR_RDMA_STAGING_MAX` bytes, two in flight, each copied out as soon as
  its piece completes. A large get from this PE or a same-node PE is a plain copy. `get_buffer` over a range on several
  PEs builds its result once, at its final size: for a 512 MiB result at 2 nodes x 1 PE, peak memory fell from 1022 MiB
  to 512 MiB. `LAMELLAR_RDMA_STAGING_PIECE`, `LAMELLAR_RDMA_STAGING_WINDOW` and
  `LAMELLAR_RDMA_STAGING_MIN_PIECES` (or `LamellarWorldBuilder::with_rdma_staging_pieces`) tune the piece size and the
  pieces in flight; the defaults are unchanged (LI-14, LI14-PIECE1).
- **`batch_load` reads local elements directly.** On an `UnsafeArray` or `ReadOnlyArray`, the leading run of indices
  stored on the calling PE is copied straight from the local data, after a vectorized per-distribution locality
  check, and only the rest of the batch goes through active messages. 100k local indices take about 0.1 ms instead of
  1.0-1.3 ms. With one remote index at the end they take about 0.16 ms instead of 1.0-1.3 ms. Batches that start with a
  remote index are unchanged (LI-07, LI-07-PERF1, LI07-COMBINE1).
- **Darc state waits send finished counts only when there are some.** `wait_on_state` no longer swaps every PE's
  count and clones the team Darc on every spin; no measurable change in the Darc benchmarks (P4, DARC-REVIEW1).
- **Reductions on atomic arrays are about 24x faster.** `sum`, `prod`, `max`, `min` and the bit reductions on
  `AtomicArray` and `NetworkAtomicArray` look up each PE's local data once instead of once per element:
  `AtomicArray<usize>::sum()` over 50 M elements went from 1.13 s to 0.047 s on 2 nodes. Results are identical
  (ARRAY-SUM1).
- **`GlobalLockArray` element operations with many in flight no longer slow down quadratically.** Lock requests wait
  in arrival order on the lock owner and are woken when granted, instead of re-polling: 5000 spawned adds per PE on
  2 nodes went from 5.5 ms to about 50 µs per operation. Every element operation still takes the global write lock
  (GLA-SLOW1).
- **libfabric collectives and capability checks.** All-reduce and all-gather results are no longer zero-filled first
  (`gather_all` of 256 KiB about 30% faster), and the provider's atomic and collective capabilities are cached per
  process (array batch operations 1-2% faster). The failed-operation check in counter waits reads the error counter
  every 64 polls, keeping the barrier at its earlier speed (LFWAIT1-COST1).
- **rofi_c active messages and blocking waits.** The runtime's small internal puts no longer wait for remote
  completion when ROFI sent them inline: AM round trips 15-30% faster, barrier about 20% faster at 4 threads per PE
  (2 nodes, verbs). ROFI's blocking waits poll the completion counters instead of sleeping in 10 ms waits, which added
  25-60% to every blocking operation on verbs (ROFI-R18).
- **Batched array operations split into fewer tasks.** A batch of 1000 or more elements was split into a fixed number
  of tasks (32 of 31 indices at 64 threads per PE); it is now split by work, one task per 250 elements up to the cap:
  a 1000-index 1-PE `batch_add` took 137 µs instead of 848 µs (PERF-BATCH1).
- **The command-queue checksum costs about 3-4.5% at 4 KB.** 4 KB AMs on the `put` and `puteager` queues take about
  1.3-1.4 µs longer, on ucx and libfabric. Small messages and the default `get` queue are unchanged (UCX-STAB1).
- **Barriers are 6-8% faster on UCX** (`rdma_op_latency` and `coll_latency` barrier, 2 nodes, release tree against
  0.9 hardening; INTEG1).

### Known issues

- **An object that outlives the world keeps the program from exiting.** An array, Darc, memory region or team that
  outlives the world (in a `static`, leaked, or held by a thread that is not joined) keeps the world team alive, and
  the program hangs at exit. Drop distributed objects before the world; see the README section "Shutdown: drop
  distributed objects before the world". To be fixed in 0.10.
- The `libfabric-basic` and `libfabric-safe-basic` backends still copy the per-PE region table, so their AM latency
  still grows with the PE count. They are to be consolidated into the main libfabric backend (LF-CONSOL1).
- Under PMI-1/PMI-2, a failed key-value put skips its fence, and the topology queries ignore that error. Such a
  failure would leave that PE's fences out of step with the others (PMI-FENCE-DESYNC1).
- On the `ucx-basic` backend, a flush that completes with an error is still reported as success (F4). The `ucx`
  backend is fixed.
- One PE per core (64 PEs x 1 thread per node) is untested and not recommended. Use about 16 PEs x 4 threads per
  node (PE-LAYOUT2).
- Inside this repository, the runtime builds the `pmi`, ROFI, libfabric and UCX sys crates from the checkout
  (`[patch.crates-io]`). A crates.io build of `lamellar` 0.9.2 uses the versions published with it: `pmi` 0.1.4
  (with the leak and job-id fixes, PMI-LEAK1 and PMI-JOBID1), `rofisys` 0.5.3, `ucx-sys` 0.1.3, and
  `lamellar-libfabric-src`, `lamellar-libfabric-sys` and `lamellar-libfabric` 0.2.0.
