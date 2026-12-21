# Installing and using the ROFI and libfabric backends

This guide covers Lamellar's two libfabric-based network backends, `rofi_c` and `libfabric`, on the
`runtime/hardening-0.9` branch: prerequisites, building, the libfabric providers (InfiniBand verbs and HPE Slingshot
CXI), using the branch from your own application, launching, run-time settings and troubleshooting. For the UCX and
single-node backends see the [main README](../README.md).

## Which backend

**On InfiniBand (verbs), the recommended backend is `ucx`** (see the [main README](../README.md)); it is also the
default when several backends are compiled in. **Of the two libfabric-based backends in this guide, `libfabric` is
recommended over `rofi_c`.** CXI (Slingshot) is not yet tested with the `libfabric` backend in this release.

| Backend | Cargo feature | `LAMELLAR_BACKEND` | What it is |
|---|---|---|---|
| `libfabric` | `enable-libfabric` | `libfabric` | The current libfabric backend, **recommended over `rofi_c`** (see [Performance: ucx, libfabric and rofi_c](#performance-ucx-libfabric-and-rofi_c-on-infiniband)). Verified on InfiniBand (verbs). It is the backend intended to support CXI (Slingshot), but CXI is not yet tested with it in this release. |
| `rofi_c` | `enable-rofi-c` (or `rofi-pmix`, `rofi-cxi`) | `rofi_c` | The legacy backend on the C ROFI library, bug fixes only. Has a CXI build (`rofi-cxi`). CXI (Slingshot) results are pending for both `rofi_c` and `libfabric` in this release; `libfabric` is the backend intended to support CXI. |

`libfabric-basic` and `libfabric-safe-basic` are deprecated (removed in 0.10); use `enable-libfabric` instead.

You can compile in several backends (`--features enable-rofi-c,enable-libfabric`) and pick one at run time with
`LAMELLAR_BACKEND=<name>`. Without it, the first compiled-in one of `ucx`, `libfabric`, `rofi_c`, `ucx-basic` is used (the deprecated
`libfabric-basic` and `libfabric-safe-basic` only when no other network backend is compiled in).

Providers: both backends support `verbs` and `cxi`. Other libfabric providers (`tcp`, `shm`, ...) are not supported or
tested as the network provider.

## Performance: ucx, libfabric and rofi_c on InfiniBand

**Recommendations:**
- **On InfiniBand (verbs), use `ucx`.** It is the default when several backends are compiled in.
- **Of the two libfabric-based backends, use `libfabric` rather than `rofi_c`.**
- **CXI (Slingshot) is not yet tested with the `libfabric` backend in this release.** Nothing below measures CXI.

All three backends were measured in one same-node A/B on InfiniBand. The tables below come from that A/B, and they
include every row where the recommended backend is equal or slower.

**`ucx` on InfiniBand.** Compared with `libfabric`:
- **Faster:**
  - single blocking puts up to 512 B (equal at 4 KiB), active messages and AM-routed array operations: 1.10-1.28x on
    2 nodes, 1.12-1.34x on 4;
  - 8 B put/get throughput: 1.4-1.7x;
  - the barrier: 1.31x (2 nodes), 1.27x (4 nodes);
  - small collectives: 2.5-2.6x on 2 nodes, 3.0-3.6x on 4;
  - `fetch_add`, `load` and blocking atomics.
- **Equal:** aggregated AM bandwidth and the application kernels. Every range overlaps.
- **Slower:**
  - unmanaged NIC atomics (`add_unmanaged`, `store_unmanaged`): libfabric is about 2.5-3x faster;
  - atomic operations that UCX emulates with a compare-and-swap loop (for example `fetch_mul`): libfabric is about 3.7x
    faster;
  - gets of 4 KiB and larger: libfabric is 4-25% faster, and about 10% faster at bulk sizes;
  - bulk puts: libfabric is about 0.4% faster.

**`libfabric` vs `rofi_c`.**
- **Where `libfabric` is faster:**
  - small-message put/get throughput: 3-3.9x;
  - most network atomics: 1.3-7.4x, including `load` since `libfabric` reads with a NIC atomic (see the note under the
    network-atomics table);
  - the barrier: 1.07x (2 nodes), 1.36x (4 nodes);
  - most collectives: 1.03-1.21x.
- **Where `rofi_c` is faster:**
  - blocking atomics on element types that always travel as active messages: 4-7%;
  - `sum_all` at 32 KiB: 15%;
  - on 4 nodes, single P2P active messages, `put_buffer` into an `AtomicArray` and `batch_store` on an `UnsafeArray`: 3-5%.
- **Equal:** on 2 nodes, single point-to-point latencies; and the application kernels.

Beyond performance:
- `libfabric` is the maintained backend; `rofi_c` is legacy and gets bug fixes only.
- `libfabric` checks for completion errors while it waits. ROFI holds its lock across waits, only prints a failed
  barrier, and searches its memory regions linearly (see [Known issues](#known-issues)).
- `libfabric` and `rofi_c` link the same bundled libfabric 2.8.0.

### Method

- **Code:** commit `60f1f0de` of `runtime/hardening-0.9`.
- **Bundled libraries:** UCX 1.20.0 (vendored, with Lamellar's patches) and libfabric 2.8.0, the latter with the
  `verbs` provider under `ofi_rxm`. Stable Rust 1.100.0.
- **Build:** one build with all three backends, `cargo build --profile release-dev --features enable-ucx,enable-rofi-c,rofi-pmix,enable-libfabric`,
  with the examples named below. The bale kernels come from `lamellar-benchmarks/bale` with `lamellar` path-patched to
  the same checkout, the same features, and a `release-dev` profile (opt 3, no LTO).
- **Hardware:** two (and four) 64-core x86 nodes (2 sockets x 32 cores, AMD EPYC 7543, 16 NUMA domains, 256 GB), one
  InfiniBand HCA per node (ConnectX-6, mlx5) with the link at **100 Gb/s (2X HDR)**, not HDR's full 200 Gb/s.
  Read the bandwidth figures against 100 Gb/s per node. Exclusive allocation.
- **Layout:** 1 PE per node, 4 worker threads per PE. With more worker threads than a PE has cores to spare, threads get
  preempted, and fine-grained latency gets several times worse.
- **Launch:** self-launch under `prterun`, `<example> [args] -- --nodes 2 --pes 2 --pes-per-node 1 --threads-per-pe 4`.
  - The launcher runs `prterun --map-by ppr:1:node --bind-to none`.
  - The `--threads-per-pe 4` flag is the same setting as `LAMELLAR_THREADS=4` under `srun`.
- **Environment:**
  - `LAMELLAR_BACKEND=ucx`, `libfabric` or `rofi_c`.
  - `LAMELLAR_ROFI_PROVIDER=verbs` (read by `libfabric` and `rofi_c`), `LAMELLAR_HEAP_MODE=static`, `LAMELLAR_HEAP_SIZE=8GB`.
  - `FI_PROVIDER` and `UCX_TLS` are not set. With `UCX_TLS` unset, UCX picked the `rc_mlx5` transport for RMA, atomics
    and active messages (checked with `UCX_PROTO_INFO=y`).
  - `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT` is at its default (`fence`).
- **Reps:** 10 runs per backend on the same nodes.
  - Every benchmark ran all backends back to back within a rep, and the order rotated every rep.
  - Every timed run exited 0: 525 on 2 nodes and 90 on 4 nodes.
- **Reading the tables:**
  - Values are the median, with the [min-max] over the 10 runs in brackets.
  - "X vs Y" is the speedup of X over Y (Y/X for times, X/Y for rates), so above 1 means X is faster. It is followed by
    which backend is faster when the two ranges are **disjoint**.
  - "no" means the ranges overlap, so there is no evidence of a difference.

### Results, 2 nodes x 1 PE

Small one-sided put/get:
- `put_latency`: p50 of `put_buffer(...).block()` from PE 0 to PE 1.
- `put_bw`/`get_bw`: a stream of unmanaged puts/gets of one size, then `wait_all`.
- `get_small`: 1M unmanaged 8 B gets per round.

| Operation | Size | ucx | libfabric | rofi_c | ucx vs libfabric | libfabric vs rofi_c |
|---|---|---|---|---|---|---|
| `put_buffer` UnsafeArray, p50 µs | 8 B | 4.12 [4.04-4.20] | 4.52 [4.47-4.74] | 4.57 [4.45-4.76] | 1.10, **ucx faster** | 1.01, no |
| `put_buffer` UnsafeArray, p50 µs | 64 B | 4.03 [3.90-4.37] | 4.57 [4.52-4.66] | 4.65 [4.50-5.20] | 1.14, **ucx faster** | 1.02, no |
| `put_buffer` UnsafeArray, p50 µs | 512 B | 4.04 [3.96-4.17] | 4.86 [4.77-4.90] | 4.60 [4.47-4.78] | 1.20, **ucx faster** | 0.95, no |
| `put_buffer` UnsafeArray, p50 µs | 4 KiB | 5.37 [5.30-5.46] | 5.26 [5.23-5.34] | 5.42 [5.37-5.58] | 0.98, no | 1.03, **libfabric faster** |
| `put_buffer` AtomicArray, p50 µs | 8 B | 26.8 [26.5-27.2] | 33.4 [33.2-34.1] | 33.1 [32.8-34.2] | 1.25, **ucx faster** | 0.99, no |
| `put_buffer` AtomicArray, p50 µs | 64 B | 26.9 [26.6-27.8] | 33.2 [33.0-33.5] | 33.2 [32.0-33.6] | 1.24, **ucx faster** | 1.00, no |
| `put_buffer` AtomicArray, p50 µs | 512 B | 28.0 [27.7-29.1] | 34.3 [33.9-34.6] | 34.2 [33.3-34.6] | 1.23, **ucx faster** | 0.99, no |
| `put_buffer` AtomicArray, p50 µs | 4 KiB | 37.6 [37.1-38.7] | 43.4 [43.2-43.7] | 43.5 [43.3-44.4] | 1.16, **ucx faster** | 1.00, no |
| `put_bw`, MB/s | 8 B | 25.5 [24.9-25.6] | 15.3 [14.0-15.3] | 4.16 [4.06-4.21] | 1.67, **ucx faster** | 3.67, **libfabric faster** |
| `put_bw`, MB/s | 4 KiB | 8799 [8675-8846] | 7807 [7201-7848] | 2392 [2381-2428] | 1.13, **ucx faster** | 3.26, **libfabric faster** |
| `get_bw`, MB/s | 8 B | 21.9 [21.3-22.1] | 15.5 [15.4-15.6] | 4.32 [4.28-4.37] | 1.41, **ucx faster** | 3.60, **libfabric faster** |
| `get_bw`, MB/s | 4 KiB | 7641 [6995-7678] | 7974 [7936-7998] | 2684 [2648-2739] | 0.96, **libfabric faster** | 2.97, **libfabric faster** |
| `get_small`, Mgets/s | 8 B | 3.29 [3.26-3.30] | 2.30 [2.26-2.31] | 0.591 [0.579-0.608] | 1.43, **ucx faster** | 3.90, **libfabric faster** |

Active messages:
- `am_latency`: p50 µs of `exec_am_pe(...).block()` from PE 0 to PE 1, and of `exec_am_all` to the neighbour.
- `put_latency` AM rows: p50 µs of a one-element `batch_store`/`batch_fetch_add(...).block()`.
- `am_bw`: MB/s.

| Operation | Size | ucx | libfabric | rofi_c | ucx vs libfabric | libfabric vs rofi_c |
|---|---|---|---|---|---|---|
| `exec_am_pe` P2P, p50 µs | 8 B | 23.1 [22.9-23.4] | 28.9 [28.7-29.1] | 28.6 [28.5-29.0] | 1.25, **ucx faster** | 0.99, no |
| `exec_am_pe` P2P, p50 µs | 4 KiB | 25.1 [24.9-25.3] | 30.3 [30.0-30.6] | 29.9 [29.7-30.7] | 1.21, **ucx faster** | 0.99, no |
| `exec_am_all` to neighbour, p50 µs | 8 B | 27.2 [27.0-27.5] | 32.9 [32.6-33.7] | 34.2 [33.7-34.6] | 1.21, **ucx faster** | 1.04, **libfabric faster** |
| `exec_am_all` to neighbour, p50 µs | 4 KiB | 29.1 [28.6-30.5] | 34.6 [34.4-35.1] | 36.1 [35.6-37.0] | 1.19, **ucx faster** | 1.04, **libfabric faster** |
| `batch_store` UnsafeArray, p50 µs | 8 B | 25.5 [25.4-25.7] | 31.8 [31.3-32.3] | 31.6 [31.1-33.0] | 1.24, **ucx faster** | 0.99, no |
| `batch_store` AtomicArray, p50 µs | 8 B | 25.9 [25.7-26.1] | 32.1 [31.9-32.7] | 33.6 [33.0-33.9] | 1.24, **ucx faster** | 1.04, **libfabric faster** |
| `batch_fetch_add` AtomicArray, p50 µs | 8 B | 47.1 [46.7-48.1] | 59.1 [58.0-61.1] | 61.6 [60.3-65.1] | 1.26, **ucx faster** | 1.04, no |
| `batch_fetch_add` UnsafeArray, p50 µs | 8 B | 46.9 [46.2-49.3] | 60.0 [57.9-61.2] | 59.6 [58.8-62.9] | 1.28, **ucx faster** | 0.99, no |
| `am_bw`, MB/s | 8 B | 11.1 [10.8-11.6] | 11.4 [11.2-11.8] | 11.4 [11.0-11.6] | 0.97, no | 1.00, no |
| `am_bw`, MB/s | 4 KiB | 3450 [3352-3573] | 3456 [3334-3504] | 3401 [3248-3479] | 1.00, no | 1.02, no |

Network atomics (`network_atomics`, `NetworkAtomicArray<usize>` with 16384 ops from PE 0 to random elements, half of
them remote):
- The rows without "blocking" are µs per op amortized: the ops are spawned, then `wait_all`. The blocking rows are the
  per-op latency of `.block()`.
- How each backend carries the ops:
  - `rofi_c` uses NIC atomics for all of these.
  - `libfabric` uses NIC atomics for all of these. Before the LF-LOAD1 fix it sent `load` as an active message with a
    CPU atomic; the two `load` rows below give the fixed numbers (see the note under the table).
  - `ucx` uses NIC atomics, but emulates `mul` with a compare-and-swap loop.
- The last row uses an element type with no NIC atomic support, so every op is an active message.

| Operation | Size | ucx | libfabric | rofi_c | ucx vs libfabric | libfabric vs rofi_c |
|---|---|---|---|---|---|---|
| `fetch_add`, µs/op | 8 B | 1.01 [0.941-1.07] | 1.19 [1.18-1.21] | 5.23 [4.92-5.62] | 1.18, **ucx faster** | 4.39, **libfabric faster** |
| `add_unmanaged`, µs/op | 8 B | 0.702 [0.697-0.718] | 0.276 [0.274-0.286] | 2.05 [2.03-2.07] | 0.39, **libfabric faster** | 7.43, **libfabric faster** |
| `store_unmanaged`, µs/op | 8 B | 0.901 [0.892-0.906] | 0.309 [0.304-0.334] | 2.08 [2.06-2.15] | 0.34, **libfabric faster** | 6.73, **libfabric faster** |
| `compare_exchange`, µs/op | 8 B | 4.22 [4.12-4.33] | 4.16 [4.09-4.39] | 6.34 [5.85-6.71] | 0.99, no | 1.53, **libfabric faster** |
| `load`, µs/op | 8 B | 0.945 [0.929-0.970] | 1.31 [1.30-1.33]\* | 5.78 [4.84-5.92] | 1.39, **ucx faster**\* | 4.41, **libfabric faster**\* |
| `fetch_mul`, µs/op | 8 B | 4.41 [4.34-4.69] | 1.19 [1.18-1.21] | 5.14 [4.79-5.66] | 0.27, **libfabric faster** | 4.30, **libfabric faster** |
| `blocking_fetch_add`, µs | 8 B | 2.54 [2.50-2.61] | 2.86 [2.84-2.88] | 4.41 [4.32-4.52] | 1.13, **ucx faster** | 1.54, **libfabric faster** |
| `blocking_load`, µs | 8 B | 2.35 [2.28-2.38] | 2.03 [1.99-2.14]\* | 4.70 [4.62-4.78] | 0.86, **libfabric faster**\* | 2.32, **libfabric faster**\* |
| `blocking_fetch_add` on an AM-only element type, µs | 8 B | 27.4 [25.4-30.6] | 32.5 [30.9-34.2] | 30.3 [29.8-30.9] | 1.19, **ucx faster** | 0.93, **rofi_c faster** |

\* After the LF-LOAD1 fix (libfabric `load` uses the NIC fetch-atomic read). The libfabric values come from a separate
2-node A/B with the same setup, 10 interleaved runs per side: `load` 4.52 -> 1.31 µs/op, `blocking_load` 33.6 -> 2.03 µs.
The ratios against `ucx` and `rofi_c` compare runs from different sessions; the next three-way run will replace them.

Barrier and collectives (`coll_latency`: mean µs over 5000 barriers, and `sum_all`/`gather_all` on a
SharedMemoryRegion; the example has no broadcast):

| Operation | Size | ucx | libfabric | rofi_c | ucx vs libfabric | libfabric vs rofi_c |
|---|---|---|---|---|---|---|
| barrier, µs | - | 2.25 [2.24-2.28] | 2.96 [2.93-2.97] | 3.16 [3.08-3.21] | 1.31, **ucx faster** | 1.07, **libfabric faster** |
| `sum_all`, µs | 8 B | 1.81 [1.71-1.87] | 4.72 [4.64-4.79] | 4.92 [4.90-5.00] | 2.61, **ucx faster** | 1.04, **libfabric faster** |
| `sum_all`, µs | 4 KiB | 6.50 [6.46-6.61] | 7.88 [7.82-8.08] | 9.53 [9.10-9.77] | 1.21, **ucx faster** | 1.21, **libfabric faster** |
| `sum_all`, µs | 32 KiB | 13.5 [12.8-13.9] | 28.2 [27.6-28.9] | 24.0 [23.7-25.8] | 2.09, **ucx faster** | 0.85, **rofi_c faster** |
| `gather_all`, µs | 8 B | 1.85 [1.77-1.86] | 4.59 [4.45-4.61] | 4.83 [4.75-4.91] | 2.49, **ucx faster** | 1.05, **libfabric faster** |
| `gather_all`, µs | 4 KiB | 3.75 [3.72-3.90] | 6.06 [5.98-6.35] | 6.97 [6.90-7.21] | 1.62, **ucx faster** | 1.15, **libfabric faster** |
| `gather_all`, µs | 32 KiB | 9.59 [9.40-10.1] | 12.6 [12.5-15.4] | 13.1 [12.9-14.4] | 1.31, **ucx faster** | 1.04, no |

Mid-size and bulk bandwidth (MB/s as the examples report them):

| Operation | Size | ucx | libfabric | rofi_c | ucx vs libfabric | libfabric vs rofi_c |
|---|---|---|---|---|---|---|
| `put_bw`, MB/s | 64 KiB | 11727 [11726-11728] | 11770 [11769-11771] | 11736 [11731-11737] | 1.00, **libfabric faster** | 1.00, **libfabric faster** |
| `put_bw`, MB/s | 1 MiB | 11727 [11726-11728] | 11773 [11772-11773] | 11771 [11770-11771] | 1.00, **libfabric faster** | 1.00, **libfabric faster** |
| `put_bw`, MB/s | 64 MiB | 11726 [11720-11728] | 11773 [11771-11773] | 11773 [11772-11773] | 1.00, **libfabric faster** | 1.00, no |
| `get_bw`, MB/s | 64 KiB | 10553 [10548-10567] | 11773 [11773-11774] | 11773 [11772-11774] | 0.90, **libfabric faster** | 1.00, no |
| `get_bw`, MB/s | 1 MiB | 10550 [10542-10564] | 11773 [11773-11774] | 11773 [11772-11773] | 0.90, **libfabric faster** | 1.00, no |
| `get_bw`, MB/s | 64 MiB | 10548 [10544-10564] | 11773 [11772-11774] | 11773 [11772-11773] | 0.90, **libfabric faster** | 1.00, no |
| `am_bw`, MB/s | 64 KiB | 9687 [8518-10759] | 8754 [7457-10013] | 9774 [9375-10621] | 1.11, no | 0.90, no |
| `am_bw`, MB/s | 1 MiB | 8660 [5806-9527] | 7441 [5230-9277] | 9001 [7212-9904] | 1.16, no | 0.83, no |
| `am_bw`, MB/s | 64 MiB | 3479 [3434-3493] | 3493 [3477-3513] | 3485 [3471-3494] | 1.00, no | 1.00, no |

Application kernels:
- `histo` is the runtime example: the timed phase of 1M random `batch_add` per PE on an `AtomicArray`.
- The others are the bale benchmarks, as global MUPS (higher is better) or s per iteration (lower is better), averaged
  over iterations 2 and later.
- Arguments: AM variants `--local-size 1000000 --local-updates 200000 --iterations 3`; array variants
  `--local-size 1000000 --local-updates 20000000 --iterations 5 --array-distribution block`; randperm `--local-size 100000`
  (push-dart) and `--local-size 4000000` (AtomicArray).

| Operation | Size | ucx | libfabric | rofi_c | ucx vs libfabric | libfabric vs rofi_c |
|---|---|---|---|---|---|---|
| `histo` example, ms | 8 B updates | 26.4 [24.6-34.9] | 25.6 [25.3-26.0] | 24.7 [23.0-26.1] | 0.97, no | 0.96, no |
| bale `histo` safe-am, MUPS | 8 B updates | 1.67 [1.65-1.75] | 1.73 [1.68-1.77] | 1.61 [1.58-1.65] | 0.97, no | 1.07, **libfabric faster** |
| bale `histo` AtomicArray, MUPS | 4 B updates | 233 [205-240] | 235 [223-242] | 235 [232-239] | 0.99, no | 1.00, no |
| bale `index_gather` safe-am, MUPS | 8 B gathers | 1.14 [1.08-1.15] | 1.14 [1.10-1.17] | 1.13 [1.11-1.16] | 1.00, no | 1.01, no |
| bale `index_gather` ReadOnlyArray, MUPS | 4 B gathers | 155.4 [141.9-165.5] | 164.2 [158.5-168.6] | 160.8 [154.9-164.8] | 0.95, no | 1.02, no |
| bale `randperm` push-dart, s/iter | 100k per PE | 0.298 [0.295-0.309] | 0.307 [0.301-0.313] | 0.304 [0.294-0.311] | 1.03, no | 0.99, no |
| bale `randperm` AtomicArray, s/iter | 4M per PE | 0.439 [0.428-0.449] | 0.450 [0.433-0.467] | 0.412 [0.400-0.443] | 1.03, no | 0.91, no |

### Results, 4 nodes x 1 PE (collectives and latency)

Same build, settings and method; point-to-point rows go from PE 0 to the last PE.

| Operation | Size | ucx | libfabric | rofi_c | ucx vs libfabric | libfabric vs rofi_c |
|---|---|---|---|---|---|---|
| barrier, µs | - | 5.62 [5.60-6.16] | 7.12 [7.02-7.20] | 9.66 [9.57-9.71] | 1.27, **ucx faster** | 1.36, **libfabric faster** |
| `sum_all`, µs | 8 B | 2.81 [2.77-2.84] | 8.32 [8.23-8.43] | 8.59 [8.50-8.83] | 2.96, **ucx faster** | 1.03, **libfabric faster** |
| `sum_all`, µs | 4 KiB | 7.07 [7.02-7.09] | 14.5 [14.1-14.8] | 15.0 [14.7-15.2] | 2.05, **ucx faster** | 1.03, no |
| `gather_all`, µs | 8 B | 2.74 [2.73-2.78] | 9.95 [9.80-10.2] | 11.3 [11.0-11.5] | 3.63, **ucx faster** | 1.14, **libfabric faster** |
| `gather_all`, µs | 4 KiB | 8.90 [8.79-9.02] | 15.2 [15.0-15.8] | 16.8 [16.6-17.1] | 1.71, **ucx faster** | 1.10, **libfabric faster** |
| `exec_am_all` to neighbour, p50 µs | 8 B | 43.0 [42.8-43.6] | 56.8 [56.4-57.1] | 60.8 [60.3-61.1] | 1.32, **ucx faster** | 1.07, **libfabric faster** |
| `exec_am_all` to neighbour, p50 µs | 4 KiB | 44.1 [43.9-44.5] | 57.3 [56.8-57.5] | 62.2 [61.6-62.7] | 1.30, **ucx faster** | 1.09, **libfabric faster** |
| `exec_am_pe` P2P, p50 µs | 8 B | 23.8 [23.6-24.2] | 30.9 [30.8-31.3] | 29.6 [28.9-30.1] | 1.30, **ucx faster** | 0.96, **rofi_c faster** |
| `exec_am_pe` P2P, p50 µs | 4 KiB | 25.7 [25.6-26.0] | 32.1 [31.8-32.4] | 30.7 [30.2-31.4] | 1.25, **ucx faster** | 0.95, **rofi_c faster** |
| `put_buffer` UnsafeArray, p50 µs | 8 B | 4.12 [4.03-4.39] | 4.62 [4.54-4.73] | 4.63 [4.55-4.67] | 1.12, **ucx faster** | 1.00, no |
| `put_buffer` UnsafeArray, p50 µs | 4 KiB | 5.70 [5.51-5.80] | 5.51 [5.42-5.54] | 5.62 [5.57-5.87] | 0.97, no | 1.02, **libfabric faster** |
| `put_buffer` AtomicArray, p50 µs | 8 B | 27.6 [27.2-28.5] | 35.5 [35.2-35.7] | 34.2 [33.4-35.1] | 1.29, **ucx faster** | 0.96, **rofi_c faster** |
| `put_buffer` AtomicArray, p50 µs | 4 KiB | 38.3 [38.0-38.8] | 45.3 [45.1-45.6] | 45.0 [44.4-45.4] | 1.18, **ucx faster** | 0.99, no |
| `batch_store` UnsafeArray, p50 µs | 8 B | 26.2 [25.9-26.6] | 34.0 [33.6-34.2] | 32.8 [32.0-33.5] | 1.30, **ucx faster** | 0.97, **rofi_c faster** |
| `batch_store` AtomicArray, p50 µs | 8 B | 26.5 [26.3-26.9] | 34.6 [34.2-34.8] | 34.5 [33.7-35.5] | 1.30, **ucx faster** | 1.00, no |
| `batch_fetch_add` AtomicArray, p50 µs | 8 B | 48.3 [47.6-50.5] | 64.7 [64.0-65.4] | 65.8 [62.3-66.2] | 1.34, **ucx faster** | 1.02, no |
| `batch_fetch_add` UnsafeArray, p50 µs | 8 B | 47.7 [47.2-50.3] | 64.1 [63.1-65.0] | 63.2 [60.4-63.9] | 1.34, **ucx faster** | 0.99, no |

### When another backend may be the better choice

- **`libfabric` instead of `ucx` on InfiniBand:**
  - workloads dominated by unmanaged NIC atomics, or by atomic operations that UCX emulates (`mul`, `div` and the
    like): about 2.5-3.7x here;
  - bulk gets: about 10%.
- **`rofi_c` instead of `libfabric`:**
  - blocking atomics on AM-only element types;
  - single blocking active messages and some AM-routed array operations on 4 nodes (3-5%).
- **CXI (Slingshot):**
  - CXI is not yet tested with the `libfabric` backend in this release.
  - `libfabric` is the backend intended to support CXI, pending that testing, and nothing here measures CXI
    performance.
  - `rofi_c` has a CXI build (`rofi-cxi`). See [The libfabric backend on CXI](#the-libfabric-backend-on-cxi).

## Prerequisites

- Linux, Rust (install with `rustup`; the repository's `rust-toolchain.toml` picks the version), a C compiler, `make`,
  `cmake`, `perl`, clang/libclang.
- For the bundled libfabric (the default, linked statically): the rdma-core libraries `libibverbs` and `librdmacm`,
  plus `libnuma` and `libuuid`.
- With a shared system libfabric (`OFI_DIR`, below), only what that libfabric itself needs: a Slingshot vendor
  libfabric does not require rdma-core.

Full list: [NATIVE_DEPENDENCIES.md](../../NATIVE_DEPENDENCIES.md).

## Get the source

```bash
git clone https://github.com/pnnl/lamellar.git
cd lamellar
git checkout runtime/hardening-0.9
cd lamellar-runtime          # all cargo commands below run here
```

## Build from the checkout

```bash
cargo build --profile release-dev --features enable-rofi-c,enable-libfabric --example hello_world_am
```

This builds the bundled libfabric 2.8.0, the ROFI C library, and the example with both backends. Binaries land in
`target/release-dev/examples/`. The first build also compiles PMIx and PRRTE (for the `prterun` launcher) and takes a
few minutes.

**A plain build of the checkout uses the branch's own ROFI and libfabric bindings.** The `[patch.crates-io]` section
at the bottom of `lamellar-runtime/Cargo.toml` points `rofisys` (the crate that builds ROFI) at
`communication_frameworks/rofi-sys`, `lamellar-libfabric-sys` at `communication_frameworks/libfabric-sys`,
`lamellar-libfabric-src` (the bundled libfabric 2.8.0) at `communication_frameworks/libfabric-src` and `lamellar-libfabric`
at `communication_frameworks/libfabric`. These carry ROFI fixes, a link fix and the libfabric 2.8.0 update, which are not
on crates.io yet. To check:

```bash
cargo tree --features enable-rofi-c,enable-libfabric -i rofisys | head -1
cargo tree --features enable-rofi-c,enable-libfabric -i lamellar-libfabric-sys | head -1
cargo tree --features enable-rofi-c,enable-libfabric -i lamellar-libfabric-src | head -1
# each line ends in a path inside your checkout, e.g. (.../communication_frameworks/rofi-sys)
```

A version with no path means the crates.io copy is in use (for `rofisys` 0.5.2, the ROFI of lamellar 0.9.1 without the
branch's fixes).

### Feature modifiers for `rofi_c`

| Feature | Effect |
|---|---|
| `enable-rofi-c` | ROFI with a PMI-1 client: works under `srun --mpi=pmi2`, not under `prterun`. |
| `rofi-pmix` | ROFI with a PMIx client: for `prterun` (the default self-launcher) and `srun --mpi=pmix`. |
| `rofi-cxi` | ROFI built for the `cxi` provider; fails the build early if the libfabric has no `rdma/fi_cxi_ext.h`. |
| `rofi-shared` | link ROFI and libfabric as shared libraries. |

Each switches `rofi_c` on by itself, and they combine freely (for example `rofi-pmix,rofi-cxi`).

## Choosing the libfabric

### Bundled (default)

The bundled libfabric 2.8.0 is compiled and linked statically; `rofi_c` uses the same one. Its `configure` compiles
every provider it finds on the build host (on an InfiniBand host: verbs, rxm, tcp, shm, ..., but not `cxi` unless the
Slingshot development files are installed).

### An installed libfabric (`OFI_DIR`, `OFI_LINK`)

Set `OFI_DIR` to the libfabric install prefix (libraries in `lib/` or `lib64/`). If it has `libfabric.so`, that is
linked shared; `OFI_LINK=static` or `OFI_LINK=shared` forces one. A shared libfabric must be on `LD_LIBRARY_PATH` at
run time on every node. A shared link names no rdma-core or helper libraries: `libfabric.so` records its own
dependencies. A static link adds `librdmacm`, `libibverbs`, `libatomic`, `libnuma` and `libuuid`.

The bindings are tested with libfabric 1.22 and 2.3 to 2.8.

### CXI (Slingshot)

On Slingshot, use the vendor libfabric through `OFI_DIR`. The bundled one gets `cxi` only if the build host has the
Slingshot development files, and its static link does not add `libcxi` and its dependencies.

```bash
fi_info --version; fi_info -p cxi        # "fi_getinfo: -61 (No data available)" means no cxi
export OFI_DIR=<prefix of that libfabric>  # often provided by a module; load it first
export LD_LIBRARY_PATH=$OFI_DIR/lib64:$OFI_DIR/lib:$LD_LIBRARY_PATH
cargo build --profile release-dev --features rofi-cxi,enable-libfabric --example hello_world_am
```

Not yet tested on CXI hardware.

> **ROFI's provider.** ROFI is compiled for one provider: `cxi` with the `rofi-cxi` feature, else the value of
> `ROFI_OFI_PROVIDER=verbs|cxi|auto` at build time, else `cxi` if the libfabric has `rdma/fi_cxi_ext.h`, else `verbs`.
> That provider is the default of `LAMELLAR_ROFI_PROVIDER` at run time. A `ROFI_DIR` library keeps the provider it was
> configured with.

### A ROFI you built yourself (`ROFI_DIR`)

Build ROFI from the branch's copy (it has a generated `configure`; no autotools needed) against the same libfabric that
Lamellar links, passed with `OFI_DIR`:

```bash
export OFI_DIR=/path/to/libfabric/prefix          # has include/rdma/fabric.h and lib/libfabric.so
mkdir -p /tmp/rofi-build && cd /tmp/rofi-build
PKG_CONFIG_PATH=$OFI_DIR/lib/pkgconfig \
  /path/to/lamellar/communication_frameworks/rofi-sys/rofi/configure \
    --prefix=/path/to/rofi --with-ofi=$OFI_DIR --with-ofi-provider=verbs CFLAGS=-O3
make -j 8 && make install
cd /path/to/lamellar/lamellar-runtime
ROFI_DIR=/path/to/rofi cargo build --profile release-dev --features enable-rofi-c,enable-libfabric --example hello_world_am
export LD_LIBRARY_PATH=/path/to/rofi/lib:$OFI_DIR/lib:$LD_LIBRARY_PATH     # at run time, on every node
```

- `--with-ofi-provider` is `verbs` or `cxi`.
- Without `PKG_CONFIG_PATH` (or `--with-ofi-version=<x.y.z>`), `configure` fails with `syntax error: operand expected`.
- Without `LD_LIBRARY_PATH` the program stops at once: `error while loading shared libraries: librofi.so.0`.

## Using the branch from your own application

The `[patch.crates-io]` in `lamellar-runtime/Cargo.toml` applies only to builds inside the checkout. An application
that depends on this branch needs the same patches in **its own** `Cargo.toml`, or it gets the crates.io versions:

```toml
[dependencies]
lamellar = { git = "https://github.com/pnnl/lamellar", branch = "runtime/hardening-0.9", features = ["enable-rofi-c", "enable-libfabric"] }

[patch.crates-io]
rofisys = { git = "https://github.com/pnnl/lamellar", branch = "runtime/hardening-0.9" }
lamellar-libfabric-sys = { git = "https://github.com/pnnl/lamellar", branch = "runtime/hardening-0.9" }
lamellar-libfabric-src = { git = "https://github.com/pnnl/lamellar", branch = "runtime/hardening-0.9" }
lamellar-libfabric = { git = "https://github.com/pnnl/lamellar", branch = "runtime/hardening-0.9" }
```

The same holds when `lamellar` is a path into a checkout (`lamellar = { path = "/path/to/lamellar/lamellar-runtime", ... }`):
add the patches, either the `git` lines above or path lines such as
`rofisys = { path = "/path/to/lamellar/communication_frameworks/rofi-sys" }`,
`lamellar-libfabric-sys = { path = "/path/to/lamellar/communication_frameworks/libfabric-sys" }`,
`lamellar-libfabric-src = { path = "/path/to/lamellar/communication_frameworks/libfabric-src" }` and
`lamellar-libfabric = { path = "/path/to/lamellar/communication_frameworks/libfabric" }`.
Check with `cargo tree -i rofisys`, `cargo tree -i lamellar-libfabric-sys` and `cargo tree -i lamellar-libfabric-src` in
your application. Without the `lamellar-libfabric-src` line the build uses the crates.io copy, which bundles libfabric
2.7.0; without the `lamellar-libfabric` line, `lamellar-libfabric` 0.1.2 from crates.io does not compile against the
2.8.0 headers.

## Launching

### `srun` directly

Each process sees it is a Slurm task and launches nothing:

```bash
cd target/release-dev/examples
LAMELLAR_BACKEND=rofi_c    srun --mpi=pmi2 --kill-on-bad-exit=1 -N 2 -n 2 ./hello_world_am
LAMELLAR_BACKEND=libfabric srun --mpi=pmi2 --kill-on-bad-exit=1 -N 2 -n 2 ./hello_world_am
```

Pass `--kill-on-bad-exit=1`, or the other PEs wait indefinitely when one panics. `srun --mpi=list` shows the PMI
plugins your Slurm offers.

### Self-launch

Programs using `#[lamellar::main]` (all examples do) can be run once inside an allocation; they re-run themselves under
`prterun` (default) or `srun` (`LAMELLAR_LAUNCHER=srun`). Launcher options go after the second `--`:

```bash
./hello_world_am -- --pes 2 --pes-per-node 1 --lamellae libfabric
LAMELLAR_LAUNCHER=srun ./hello_world_am -- --pes 2 --pes-per-node 1 --lamellae rofi_c --mpi=pmi2
```

| Build | `srun --mpi=pmi2` | `prterun` (default self-launch) |
|---|---|---|
| `enable-libfabric` | works | works |
| `enable-rofi-c` | works | fails: `this PMI-1 client cannot join that job ... try rofi-pmix instead` |
| `rofi-pmix` | use `srun --mpi=pmix` (not yet verified) | works |

On a shared login node, set `export TMPDIR=/tmp/$USER; mkdir -p -m 700 $TMPDIR` before using `prterun`: a stale session
directory of another user can make a launch fail.

> **What self-launch sets.** Unless you set them, a self-launched job gets `FI_OFI_RXM_USE_SRX=1` (without it rxm keeps
> about 2 MiB per connection) and `FI_MR_CACHE_MAX_SIZE` (the launching node's memory). With `srun` directly nothing is
> set: set `FI_OFI_RXM_USE_SRX=1` yourself for large PE counts.

## Environment variables

| Variable | Default | Meaning |
|---|---|---|
| `LAMELLAR_BACKEND` | first compiled in | backend to use |
| `LAMELLAR_ROFI_PROVIDER` | the provider ROFI was built for, else `verbs` | libfabric provider, `verbs` or `cxi`; both backends read it |
| `LAMELLAR_ROFI_DOMAIN` | the first domain | libfabric device, e.g. `mlx5_0`, `cxi0` |
| `LAMELLAR_LAUNCHER` | `prterun` | `srun` to self-launch with `srun` |
| `LAMELLAR_THREADS` | cores available to the PE | worker threads per PE |
| `LAMELLAR_HEAP_SIZE` | `4G` | registered memory pool per PE |
| `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT` | `fence` | see below |
| `LAMELLAR_LF_MR_RELAXED_ORDERING` | `auto` | see below |
| `ROFI_WAIT_TIMEOUT_MS` | unset | see below |

Full list: `lamellar-runtime/src/env_var.rs`. Build-time only: `OFI_DIR`, `OFI_LINK`, `ROFI_DIR`, `ROFI_OFI_PROVIDER`.

### Do not set `FI_PROVIDER=verbs`

`FI_PROVIDER=verbs` also filters out `off_coll`, libfabric's collective provider, which Lamellar needs. Start-up then
fails with `Error creating CQ: -38`, exit 101. Lamellar prints a `[LAMELLAR WARNING]` when the value filters `off_coll`
out. Choose the provider with `LAMELLAR_ROFI_PROVIDER` and leave `FI_PROVIDER` unset, or keep `off_coll` in it:
`FI_PROVIDER="verbs,off_coll"`.

### `ROFI_WAIT_TIMEOUT_MS`: a deadline for ROFI's waits

By default ROFI waits forever, so when a PE dies, a get or atomic in flight to it may never complete and the other PEs
hang. With `ROFI_WAIT_TIMEOUT_MS=<ms>` set on every PE, a blocking ROFI wait gives up after that long without progress
(the clock restarts whenever an operation completes; at barriers it counts from when the PE starts waiting, so a
partner later than the deadline is taken for failed). After a timeout ROFI is failed on that PE for good, `rofi_c`
panics (`rofi_c_wait failed with error code: -110`, or `ROFI failed on this PE`), and the PE exits 101. Treat the job as
failed.

Use it for failure tests and long runs where a hang costs more than a lost job, with a value well above the longest
transfer or barrier wait (for example `30000` to `60000`). Unset, empty or `0` means no deadline. A non-number prints
`ROFI_WAIT_TIMEOUT_MS="abc" is not a number of milliseconds; ignored`; that warning also shows the branch's ROFI is
linked. Only `rofi_c` reads it.

> **What the deadline covers in a Lamellar program** (measured on InfiniBand, 2 to 4 PEs on 4 nodes,
> `ROFI_WAIT_TIMEOUT_MS=5000`, one PE killed, launcher keeping the other PEs running):
> - **A PE with ROFI operations in flight to the dead PE** (a get, a put it waits for, an atomic) panics about 5 s after
>   the kill with `rofi_c: ROFI failed on this PE (wait deadline ROFI_WAIT_TIMEOUT_MS ran out; a peer has probably
>   failed)`.
> - **A PE waiting in Lamellar's own waits** (`world.barrier()`, `wait_all`, a handle's `.block()` waiting for an
>   active-message reply) reads memory that its peers write and posts nothing to the dead PE, so no ROFI wait is
>   involved. Once such a wait has lasted the deadline, the PE checks that every other PE still answers (one small get
>   each, itself bounded by the deadline) and repeats the check every deadline while it waits. A dead PE fails the
>   check, so these PEs panic within about twice the deadline of starting to wait (measured: 8.8 to 10.5 s after the
>   kill), with `[LAMELLAR ERROR] barrier on PE 1: PE 3 did not answer a liveness check (...)`. A PE that is only late
>   (load imbalance, skew) answers the check, so a long wait alone is not taken for a failure.
> - **The launcher usually ends the job first.** `prterun` ends the job 2 to 3 s after a PE dies. The deadline matters
>   mostly under launchers that keep the other PEs running (`srun` without `--kill-on-bad-exit`).
> - **Cost when set:** the waits keep time with a helper thread that sleeps between ticks (one tick every deadline / 50,
>   at most 100 ms) instead of reading the clock, plus one lock per `.block()` that has to wait. Measured on InfiniBand
>   (2 nodes x 1 PE, 4 threads per PE, 10 runs each), active-message `.block()` and barrier latencies with the deadline
>   set are within run-to-run noise of those without it.
> - Unset, none of this runs: Lamellar's waits behave and cost exactly as before.

Full description: `communication_frameworks/rofi/README.md`, "Peer failure and the wait deadline".

### `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT`

What a blocking native collective on the `libfabric` backend (`block()` on a reduction, gather, broadcast, scatter or
all-to-all) waits for:

- `fence` (default): every collective, put and get this PE has issued, as in every earlier release.
- `own`: only that collective. 5-20% lower latency for small collectives in 2-node runs; call `wait_all` when you need
  earlier puts and gets complete.

Any other value panics at the first blocking collective, so a typo is not taken for the default. Awaited and spawned
collectives are not affected; other backends ignore it. The default may change to `own` in 0.10.

### `LAMELLAR_LF_MR_RELAXED_ORDERING`: PCIe relaxed ordering

Whether the `libfabric` backend registers its memory with PCIe relaxed ordering (`FI_MR_RELAXED_ORDERING`, which the
verbs provider turns into `IBV_ACCESS_RELAXED_ORDERING`; other providers ignore it):

- `auto` (default): on for the AMD CPUs that UCX identifies as EPYC Naples, Rome, Milan, Genoa or Turin, off
  otherwise. This is the rule UCX uses for its own default, `UCX_IB_PCI_RELAXED_ORDERING=auto`, so both backends
  now behave the same on these hosts.
- `1`: on. `0`: off, as in earlier releases.
- Any other value prints a `[LAMELLAR WARNING]` and is taken as `auto`.

The effective setting is logged once at debug level. `rofi_c` does not read this variable.

Why: on AMD EPYC hosts without relaxed ordering, concurrent RDMA reads from 8 or more PEs per node reach only about
1-2.5 GB/s per node, against line rate (about 12 GB/s on HDR) with it. `ib_read_bw` shows the same collapse, so the
limit is the host's PCIe write ordering, not Lamellar or libfabric.

What it changes: with relaxed ordering the NIC may write incoming data to memory in any order. The order in which two
separate puts become visible at the target is then not guaranteed, even when the first had completed before the
second was issued. The ucx backend has the same property. The data that a get, an atomic or a collective returns is
complete once the operation completes. A program that polls memory for a flag written by a separate put after its data
has no ordering guarantee: signal with an active message instead, or run with `LAMELLAR_LF_MR_RELAXED_ORDERING=0`.

## The libfabric backend on CXI

The `libfabric` backend has a CXI path, a port of C ROFI's CXI build. It compiles but is not yet tested on CXI
hardware. CXI (Slingshot) results are pending for both `libfabric` and `rofi_c` (built with `rofi-cxi`).

- Build with `enable-libfabric` against a libfabric with `cxi` (no extra feature) and run with
  `LAMELLAR_ROFI_PROVIDER=cxi` (and `LAMELLAR_ROFI_DOMAIN=cxi0` if needed). With `rofi_c` built for CXI in the same
  binary, `cxi` is already the default.
- At start-up PE 0 prints `[LAMELLAR WARNING] libfabric backend on provider family Cxi ...`.

> **What differs from verbs.** C ROFI's CXI `fi_getinfo` hints plus `FI_THREAD_SAFE` and `FI_DELIVERY_COMPLETE`;
> memory regions bound to the endpoint and enabled; RMA and atomics address offsets into the remote region; no libfabric
> collectives (keys go through PMI, barriers and collectives use puts and gets).

## Checking what a build uses

| Question | Command |
|---|---|
| Which ROFI and libfabric bindings were built | `cargo tree -i rofisys`, `cargo tree -i lamellar-libfabric-sys`, `cargo tree -i lamellar-libfabric-src` (a checkout path means the branch's copy) |
| Which shared libraries a binary loads | `ldd <binary> \| grep -E 'fabric\|rofi\|pmix'` (no `libfabric.so` line: libfabric is linked statically) |
| Which providers the linked libfabric registers | `FI_LOG_LEVEL=info <launch command> 2>&1 \| grep 'registering provider' \| sort -u` |
| Which providers an installed libfabric has | `fi_info --version; fi_info -p cxi` (or `-p verbs`) |

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| `this PMI-1 client cannot join that job ... try rofi-pmix instead` | `enable-rofi-c` under `prterun`: build with `rofi-pmix`, or launch with `srun --mpi=pmi2`. |
| `Error creating CQ: -38`, exit 101 | `FI_PROVIDER` filters out `off_coll`; unset it (see above). |
| `Error querying libfabric providers: -61`, exit 101 | The requested provider is not in the linked libfabric (for example `LAMELLAR_ROFI_PROVIDER=cxi` without `cxi`). Check with `FI_LOG_LEVEL=info`. |
| `error while loading shared libraries: libfabric.so...` or `librofi.so.0` | Add the `OFI_DIR` or `ROFI_DIR` library directory to `LD_LIBRARY_PATH` on every node. |
| ROFI `configure`: `syntax error: operand expected` | Set `PKG_CONFIG_PATH=$OFI_DIR/lib/pkgconfig` or pass `--with-ofi-version`. |
| Build fails at link with `-libverbs` / `-lrdmacm` not found | A static libfabric needs rdma-core; install it, or use a shared libfabric through `OFI_DIR`. |
| `rofi-cxi` build stops early | The libfabric has no `rdma/fi_cxi_ext.h`; point `OFI_DIR` at a libfabric with `cxi`. |
| `prterun` launch fails on a login node | Set a private `TMPDIR` (see [Self-launch](#self-launch)). |
| Other PEs hang after one dies | Use `srun --kill-on-bad-exit=1`; for `rofi_c`, `ROFI_WAIT_TIMEOUT_MS` (see its coverage above). |
| `cargo tree -i rofisys` shows no path | The crates.io ROFI is in use; add the `[patch.crates-io]` lines. |

For more detail, add `FI_LOG_LEVEL=warn` to the run.

## Known issues

- **ROFI's lock is held across waits.** Other threads' ROFI calls on a PE wait behind a thread that waits, so `rofi_c`
  scales worse with threads per PE than `libfabric` on fine-grained traffic. Unchanged in 0.9.x.
- **The wait deadline is off by default.** With it set, a PE whose peer died ends within about twice the deadline (see
  the box above). After a timeout `rofi_barrier` can only abort. The other backends have no deadline yet.
- **CXI is not yet tested on hardware** on either backend. On CXI, ROFI keeps its bounded sleeping wait (the polling
  wait is verbs only).
- **A failed ROFI barrier is only printed**: the PE still leaves the barrier; returning the error needs a `rofi.h`
  change, planned for 0.10.
- **ROFI searches its memory regions linearly on every operation.**
- **InfiniBand error counters grow by 64-128 per `rofi_c` run**, consistent with rxm's receive queues being flushed at
  teardown, not a fault.
- `rofi_wait` covers operations whose issue happens before the call; this matters only for programs that call ROFI
  directly.

The full list of ROFI findings and fixes is in `communication_frameworks/rofi/ROFI.md`.

## Verified on

InfiniBand verbs (mlx5), Slurm, 2 nodes x 1 PE: the plain checkout build and the `cargo tree` checks; `hello_world_am`
and `network_atomics` on `rofi_c` and `libfabric` under `srun --mpi=pmi2` and `prterun` self-launch; the
`LAMELLAR_LAUNCHER=srun`, `FI_PROVIDER`, `ROFI_WAIT_TIMEOUT_MS` and `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT` behaviour
described above; `ROFI_DIR` with a ROFI built by `configure`; `rofi-pmix` under `prterun`; `OFI_DIR` with an installed
shared libfabric 2.7.0, and a static bundled build; an application depending on the branch with and without the
patches. The deadline box comes from kill tests on 2 to 4 nodes.

Not yet tested: anything on CXI hardware, a bundled libfabric with `cxi`, `rofi-pmix` under `srun --mpi=pmix`.
