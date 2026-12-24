# Changelog

This file lists the user-visible changes to the `lamellar` runtime crate. Work-item IDs in parentheses (for example
`UCX-STAB1`) refer to the project's internal tracking and to the commit messages that carry the details and the test
results.

## Unreleased (0.9.x point release)

A stability release for the network backends, mostly UCX. Nothing in it changes the public API: a correct 0.9 program
compiles and behaves as before. Where a hang, a crash or a silent wrong result used to happen, the run now completes,
or it stops with a clear error.

The fixes were tested on a 32-node InfiniBand cluster (2 to 18 nodes at 16 PEs x 4 threads per node) and, for
start-up, teardown and AM latency, at 512 and 1024 PEs on a larger production cluster.

The repository and release tag also carry two experimental crates, `lamellar-solvers` and `lamellar-pde`, each with
its own CHANGELOG. They are not published on crates.io until their APIs are final.

### Fixed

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
  teardown were faster at that scale. When several backends are compiled in, the default order is unchanged: UCX
  first, which CUDA support needs (BACKEND-GUIDE2).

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

### Added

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
- **`ci/prog-check`.** A source check for UCX waits that do not progress the network, run by `ci/local-checks.sh`
  (LINT-PROG1). The clippy ratchet now also runs per network backend (ucx, ucx-basic, libfabric, rofi-c).
- **New examples and diagnostics:** `startup_teardown_probe` (world build and teardown time per PE), `ro_order_stress`
  (put ordering under relaxed ordering), `lfbw_get` (concurrent gets), `unmanaged_atomic_drop_stress`,
  `pmi_leak_check` (feature `pmi`), and opt-in libfabric counters (`LAMELLAR_LF_DIAG=1`) (UCX-HARD1, UCX-RO1, LF-BW1,
  PMI-LEAK1). The `am_latency`, `coll_latency` and `rdma_op_latency` benchmarks gain environment knobs for target PE,
  message-size and iteration caps; their defaults are unchanged (BE-CMP1).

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
- **libfabric active-message latency no longer grows with the PE count.** Every allocation and sub-allocation used
  to copy a per-PE table of remote regions, several times per message: about 1 µs per PE per round trip. They now
  share one table. A single-target 8 B AM now takes about 25 µs at 2 to 64 PEs on 2 nodes (before: 29 µs at 2 PEs,
  88 µs at 64 PEs) and about 32 µs at 512 PEs (before: about 570 µs) (AM-LAT-LF1).
- **Local `batch_load` is about 2.5x faster.** On an `UnsafeArray` or `ReadOnlyArray`, when every index is local, the
  values are copied directly instead of going through active messages to the calling PE: 100k indices take about
  0.4 ms instead of 1.0 ms (LI-07).
- **Darc state waits send finished counts only when there are some.** `wait_on_state` no longer swaps every PE's
  count and clones the team Darc on every spin; no measurable change in the Darc benchmarks (P4, DARC-REVIEW1).
- **The command-queue checksum costs about 3-4.5% at 4 KB.** 4 KB AMs on the `put` and `puteager` queues take about
  1.3-1.4 µs longer, on ucx and libfabric. Small messages and the default `get` queue are unchanged (UCX-STAB1).
- **Barriers are 6-8% faster on UCX** (`rdma_op_latency` and `coll_latency` barrier, 2 nodes, release tree against
  0.9 hardening; INTEG1).

### Known issues

- The `libfabric-basic` and `libfabric-safe-basic` backends still copy the per-PE region table, so their AM latency
  still grows with the PE count. They are to be consolidated into the main libfabric backend (LF-CONSOL1).
- Under PMI-1/PMI-2, a failed key-value put skips its fence, and the topology queries ignore that error. Such a
  failure would leave that PE's fences out of step with the others (PMI-FENCE-DESYNC1).
- On the `ucx-basic` backend, a flush that completes with an error is still reported as success (F4). The `ucx`
  backend is fixed.
- A local `batch_load` that ends with one remote index checks every index before it falls back to the active-message
  path, so 100k local indices plus a final remote one take 31-40% longer than before. An early remote index is not
  affected (LI-07-PERF1, under review).
- One PE per core (64 PEs x 1 thread per node) is untested and not recommended. Use about 16 PEs x 4 threads per
  node (PE-LAYOUT2).
- Inside this repository, the runtime builds the `pmi`, ROFI, libfabric and UCX sys crates from the checkout
  (`[patch.crates-io]`), because their fixes are not published yet. They have to be published before a crates.io
  release. In particular, `pmi` 0.1.4 must carry both the leak fixes (PMI-LEAK1) and the job-id fix (PMI-JOBID1).
