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
| `libfabric` | `enable-libfabric` | `libfabric` | The current libfabric backend, **recommended over `rofi_c`** (see [Performance: libfabric vs rofi_c](#performance-libfabric-vs-rofi_c)). Verified on InfiniBand (verbs). It is the backend intended to support CXI (Slingshot), but CXI is not yet tested with it in this release. |
| `rofi_c` | `enable-rofi-c` (or `rofi-pmix`, `rofi-cxi`) | `rofi_c` | The legacy backend on the C ROFI library, bug fixes only. Has a CXI build; on Slingshot, use it until `libfabric` is validated there. |

`libfabric-basic` and `libfabric-safe-basic` are deprecated (removed in 0.10); use `enable-libfabric` instead.

You can compile in several backends (`--features enable-rofi-c,enable-libfabric`) and pick one at run time with
`LAMELLAR_BACKEND=<name>`. Without it, the first compiled-in one of `ucx`, `libfabric`, `rofi_c`, `ucx-basic` is used (the deprecated
`libfabric-basic` and `libfabric-safe-basic` only when no other network backend is compiled in).

Providers: both backends support `verbs` and `cxi`. Other libfabric providers (`tcp`, `shm`, ...) are not supported or
tested as the network provider.

## Performance: libfabric vs rofi_c

**Recommendation: of the two libfabric-based backends, use `libfabric` rather than `rofi_c`.** On InfiniBand (verbs),
the recommended backend overall is `ucx`. This section compares only `libfabric` with `rofi_c`. The recommendation
rests on two things:

1. **Performance on fine-grained one-sided access, network atomics and collectives**, the operations Lamellar cares about most:
   - On `libfabric`, the throughput of streams of small one-sided puts and gets is about 3x higher, and network atomics
     are 1.35-6.9x faster. The latency of a single blocking put is the same on both.
   - The barrier is 1.06x faster on 2 nodes and 1.30x faster on 4.
   - Collectives of 4 KiB are about 1.1x faster. Small collectives are equal on 2 nodes and up to 1.17x faster on 4.
   - Bulk bandwidth is equal to within 0.3%.
   - The bale application kernels (histogram, index-gather, random permutation) are equal: every range overlaps.
2. **Robustness and maintenance:**
   - `libfabric` is the maintained backend; `rofi_c` is legacy and gets bug fixes only.
   - `libfabric` checks for completion errors while it waits. ROFI holds its lock across waits, only prints a failed
     barrier, and searches its memory regions linearly (see [Known issues](#known-issues)).
   - Both backends link the same bundled libfabric 2.8.0, so the libfabric version itself is not a difference.

**`libfabric` is not faster at everything.** `rofi_c` is ahead by 2-4% on 2 nodes and 3-9% on 4 nodes for a single
active-message round trip (`exec_am_pe`), and for the array operations that travel as active messages: `batch_store`,
`batch_fetch_add`, and `put_buffer` into an `AtomicArray`. It is also ahead by 4% on the runtime's `histo` example and
on a 512 B `UnsafeArray` put. The tables below include every one of these rows.

This comparison covers only the two libfabric-based backends. It gives no `ucx` numbers, because `ucx` was not part
of this same-node A/B.

### Method

- **Code:** commit `71faada2` of `runtime/hardening-0.9`. Both backends use the bundled libfabric 2.8.0 with the
  `verbs` provider (under `ofi_rxm`). Stable Rust 1.100.0.
- **Build:** one build for both backends, `cargo build --profile release-dev --features enable-rofi-c,rofi-pmix,enable-libfabric`,
  with the examples named below. The bale kernels come from `lamellar-benchmarks/bale` with `lamellar` path-patched to
  the same checkout, the same features, and a `release-dev` profile (opt 3, no LTO).
- **Hardware:** two (and four) 64-core x86 nodes (2 sockets x 32 cores), one InfiniBand HCA per node (mlx5), exclusive
  allocation.
- **Layout:** 1 PE per node, 4 worker threads per PE. With more worker threads than a PE has cores to spare, threads get
  preempted, and fine-grained latency gets several times worse.
- **Launch:** self-launch under `prterun`, `<example> [args] -- --nodes 2 --pes 2 --pes-per-node 1 --threads-per-pe 4`.
  - The launcher runs `prterun --map-by ppr:1:node --bind-to none`.
  - The `--threads-per-pe 4` flag is the same setting as `LAMELLAR_THREADS=4` under `srun`.
- **Environment:**
  - `LAMELLAR_BACKEND=libfabric` or `rofi_c`.
  - `LAMELLAR_ROFI_PROVIDER=verbs` (both backends read it), `LAMELLAR_HEAP_MODE=static`, `LAMELLAR_HEAP_SIZE=8GB`.
  - `FI_PROVIDER` is not set. `LAMELLAR_LIBFABRIC_COLLECTIVE_WAIT` is at its default (`fence`).
- **Reps:** 10 runs per backend on the same nodes.
  - Every benchmark ran both backends back to back within a rep, and the order alternated every rep.
  - All 300 runs on 2 nodes and 60 on 4 nodes exited 0.
- **Reading the tables:**
  - Values are the median, with the [min-max] over the 10 runs in brackets.
  - "libfabric speedup" is rofi_c/libfabric for times and libfabric/rofi_c for rates, so above 1 means `libfabric` is
    faster.
  - A difference counts only when the two ranges are **disjoint**. "no" means the ranges overlap, so there is no
    evidence of a difference.

### Results, 2 nodes x 1 PE

Small one-sided put/get (`put_latency`: p50 of `put_buffer(...).block()` from PE 0 to PE 1; `put_bw`/`get_bw`: a
stream of unmanaged puts/gets of one size, then `wait_all`; `get_small`: 1M unmanaged 8 B gets per round):

| Operation | Size | libfabric | rofi_c | libfabric speedup | Disjoint |
|---|---|---|---|---|---|
| `put_buffer` UnsafeArray, p50 µs | 8 B | 4.60 [4.55-4.72] | 4.53 [4.42-4.59] | 0.98 | no |
| `put_buffer` UnsafeArray, p50 µs | 64 B | 4.66 [4.61-4.78] | 4.70 [4.56-4.82] | 1.01 | no |
| `put_buffer` UnsafeArray, p50 µs | 512 B | 4.91 [4.85-5.04] | 4.71 [4.64-4.82] | 0.96 | **yes, rofi_c faster** |
| `put_buffer` UnsafeArray, p50 µs | 4 KiB | 5.53 [5.49-5.67] | 5.61 [5.48-5.97] | 1.02 | no |
| `put_buffer` AtomicArray, p50 µs | 8 B | 34.5 [34.3-34.9] | 33.2 [32.7-34.8] | 0.96 | no |
| `put_buffer` AtomicArray, p50 µs | 64 B | 34.4 [34.2-34.9] | 33.1 [32.8-33.2] | 0.96 | **yes, rofi_c faster** |
| `put_buffer` AtomicArray, p50 µs | 512 B | 35.5 [35.0-35.9] | 34.3 [34.0-34.9] | 0.97 | **yes, rofi_c faster** |
| `put_buffer` AtomicArray, p50 µs | 4 KiB | 44.6 [44.3-45.1] | 43.5 [43.2-44.0] | 0.98 | **yes, rofi_c faster** |
| `put_bw`, MB/s | 8 B | 15.2 [14.8-15.3] | 4.06 [3.99-4.15] | 3.75 | yes, libfabric faster |
| `put_bw`, MB/s | 4 KiB | 7786 [7678-7893] | 2455 [2418-2520] | 3.17 | yes, libfabric faster |
| `get_bw`, MB/s | 8 B | 15.1 [15.0-15.1] | 4.69 [4.63-4.74] | 3.21 | yes, libfabric faster |
| `get_bw`, MB/s | 4 KiB | 7814 [7727-7836] | 2762 [2736-2782] | 2.83 | yes, libfabric faster |
| `get_small`, Mgets/s | 8 B | 2.25 [2.10-2.26] | 0.704 [0.691-0.717] | 3.19 | yes, libfabric faster |

Active messages (`am_latency`: p50 µs of `exec_am_pe(...).block()` PE 0 to PE 1, and `exec_am_all` to the neighbour;
`put_latency` AM rows: p50 µs of a one-element `batch_store`/`batch_fetch_add(...).block()`; `am_bw`: MB/s):

| Operation | Size | libfabric | rofi_c | libfabric speedup | Disjoint |
|---|---|---|---|---|---|
| `exec_am_pe` P2P, p50 µs | 8 B | 29.8 [29.6-30.1] | 28.8 [28.7-29.1] | 0.97 | **yes, rofi_c faster** |
| `exec_am_pe` P2P, p50 µs | 4 KiB | 31.0 [30.8-31.1] | 29.9 [29.6-30.1] | 0.97 | **yes, rofi_c faster** |
| `exec_am_all` to neighbour, p50 µs | 8 B | 33.8 [33.2-33.9] | 33.8 [33.5-35.0] | 1.00 | no |
| `exec_am_all` to neighbour, p50 µs | 4 KiB | 35.4 [35.1-35.6] | 35.5 [35.3-36.0] | 1.00 | no |
| `batch_store` UnsafeArray, p50 µs | 8 B | 32.7 [32.5-33.0] | 31.6 [31.3-32.2] | 0.97 | **yes, rofi_c faster** |
| `batch_store` AtomicArray, p50 µs | 8 B | 33.3 [32.8-33.6] | 33.2 [32.9-34.3] | 1.00 | no |
| `batch_fetch_add` AtomicArray, p50 µs | 8 B | 60.8 [60.3-63.6] | 61.6 [60.9-64.5] | 1.01 | no |
| `batch_fetch_add` UnsafeArray, p50 µs | 8 B | 60.5 [59.7-63.4] | 60.1 [58.9-62.3] | 0.99 | no |
| `am_bw`, MB/s | 8 B | 11.3 [10.9-11.8] | 11.4 [11.2-11.7] | 0.99 | no |
| `am_bw`, MB/s | 4 KiB | 3118 [3055-3475] | 3106 [3017-3503] | 1.00 | no |

Network atomics (`network_atomics`, `NetworkAtomicArray<usize>` with 16384 ops from PE 0 to random elements, half of
them remote):
- The rows without "blocking" are µs per op amortized: the ops are spawned, then `wait_all`.
- `blocking_fetch_add` is the per-op latency of `fetch_add(...).block()`.
- Both backends use NIC atomics for these ops, with one exception: `libfabric` sends `load` as an active message with a
  CPU atomic.

| Operation | Size | libfabric | rofi_c | libfabric speedup | Disjoint |
|---|---|---|---|---|---|
| `fetch_add`, µs/op | 8 B | 1.17 [1.16-1.19] | 5.69 [5.36-6.09] | 4.84 | yes, libfabric faster |
| `add_unmanaged`, µs/op | 8 B | 0.293 [0.290-0.299] | 2.01 [1.99-2.03] | 6.85 | yes, libfabric faster |
| `compare_exchange`, µs/op | 8 B | 4.25 [4.21-4.50] | 6.27 [5.94-6.70] | 1.48 | yes, libfabric faster |
| `load`, µs/op | 8 B | 4.41 [4.37-4.50] | 5.95 [5.69-6.24] | 1.35 | yes, libfabric faster |
| `blocking_fetch_add`, µs | 8 B | 2.99 [2.97-3.01] | 4.51 [4.47-4.67] | 1.51 | yes, libfabric faster |

Barrier and collectives (`coll_latency`: mean µs over 5000 barriers, and `sum_all`/`gather_all` on a
SharedMemoryRegion; the example has no broadcast):

| Operation | Size | libfabric | rofi_c | libfabric speedup | Disjoint |
|---|---|---|---|---|---|
| barrier, µs | - | 3.24 [3.22-3.29] | 3.45 [3.40-3.57] | 1.06 | yes, libfabric faster |
| `sum_all`, µs | 8 B | 4.83 [4.80-4.96] | 4.82 [4.78-4.92] | 1.00 | no |
| `sum_all`, µs | 4 KiB | 8.09 [8.00-8.28] | 9.21 [8.92-9.48] | 1.14 | yes, libfabric faster |
| `gather_all`, µs | 8 B | 4.75 [4.67-4.86] | 4.72 [4.63-4.87] | 1.00 | no |
| `gather_all`, µs | 4 KiB | 6.38 [6.25-6.62] | 6.92 [6.69-7.32] | 1.09 | yes, libfabric faster |

Mid-size and bulk bandwidth (MB/s as the examples report them; both backends reach the link's limit):

| Operation | Size | libfabric | rofi_c | libfabric speedup | Disjoint |
|---|---|---|---|---|---|
| `put_bw` | 64 KiB | 11770 [11769-11771] | 11737 [11733-11737] | 1.00 | yes, libfabric faster (0.3%) |
| `put_bw` | 1 MiB | 11773 [11772-11773] | 11770 [11770-11771] | 1.00 | yes, libfabric faster (<0.1%) |
| `put_bw` | 64 MiB | 11772 [11770-11773] | 11772 [11772-11773] | 1.00 | no |
| `get_bw` | 64 KiB | 11773 [11772-11774] | 11772 [11772-11774] | 1.00 | no |
| `get_bw` | 1 MiB | 11774 [11772-11774] | 11773 [11772-11773] | 1.00 | no |
| `get_bw` | 64 MiB | 11773 [11772-11774] | 11773 [11772-11773] | 1.00 | no |
| `am_bw` | 64 KiB | 7237 [6187-10289] | 7162 [6005-9071] | 1.01 | no |
| `am_bw` | 1 MiB | 8774 [5381-9514] | 7790 [5836-9346] | 1.13 | no |
| `am_bw` | 64 MiB | 3489 [3476-3499] | 3490 [3473-3497] | 1.00 | no |

Application kernels:
- `histo` is the runtime example: the timed phase of 1M random `batch_add` per PE on an `AtomicArray`.
- The others are the bale benchmarks, as global MUPS (higher is better) or s per iteration (lower is better), averaged
  over iterations 2 and later.
- Arguments: AM variants `--local-size 1000000 --local-updates 200000 --iterations 3`; array variants
  `--local-size 1000000 --local-updates 20000000 --iterations 5 --array-distribution block`; randperm `--local-size 100000`
  (push-dart) and `--local-size 4000000` (AtomicArray).

| Operation | Size | libfabric | rofi_c | libfabric speedup | Disjoint |
|---|---|---|---|---|---|
| `histo` example, ms | 8 B updates | 26.0 [25.7-29.4] | 25.0 [23.7-25.4] | 0.96 | **yes, rofi_c faster** |
| bale `histo` safe-am, MUPS | 8 B updates | 1.72 [1.67-1.75] | 1.63 [1.58-1.68] | 1.05 | no |
| bale `histo` AtomicArray, MUPS | 4 B updates | 227 [213-233] | 232 [225-237] | 0.98 | no |
| bale `index_gather` safe-am, MUPS | 8 B gathers | 1.13 [1.10-1.17] | 1.14 [1.11-1.16] | 1.00 | no |
| bale `index_gather` ReadOnlyArray, MUPS | 4 B gathers | 163 [158-169] | 159 [151-167] | 1.03 | no |
| bale `randperm` push-dart, s/iter | 100k per PE | 0.308 [0.296-0.312] | 0.297 [0.289-0.306] | 0.96 | no |
| bale `randperm` AtomicArray, s/iter | 4M per PE | 0.458 [0.441-0.494] | 0.424 [0.407-0.461] | 0.93 | no |

### Results, 4 nodes x 1 PE (collectives and latency)

Same build, settings and method; point-to-point rows go from PE 0 to the last PE.

| Operation | Size | libfabric | rofi_c | libfabric speedup | Disjoint |
|---|---|---|---|---|---|
| barrier, µs | - | 6.79 [6.69-6.83] | 8.80 [8.57-9.04] | 1.30 | yes, libfabric faster |
| `sum_all`, µs | 8 B | 7.96 [7.80-8.04] | 8.16 [7.98-8.35] | 1.03 | no |
| `sum_all`, µs | 4 KiB | 14.0 [13.8-14.3] | 14.8 [14.6-15.2] | 1.06 | yes, libfabric faster |
| `gather_all`, µs | 8 B | 9.23 [9.12-9.42] | 10.8 [10.5-11.0] | 1.17 | yes, libfabric faster |
| `gather_all`, µs | 4 KiB | 14.6 [14.4-14.8] | 16.0 [15.6-16.2] | 1.09 | yes, libfabric faster |
| `exec_am_all` to neighbour, p50 µs | 8 B | 56.9 [56.2-57.3] | 58.9 [58.6-59.5] | 1.03 | yes, libfabric faster |
| `exec_am_all` to neighbour, p50 µs | 4 KiB | 57.5 [57.1-58.0] | 60.2 [59.8-60.9] | 1.05 | yes, libfabric faster |
| `exec_am_pe` P2P, p50 µs | 8 B | 31.1 [30.7-31.9] | 28.3 [27.8-28.9] | 0.91 | **yes, rofi_c faster** |
| `exec_am_pe` P2P, p50 µs | 4 KiB | 32.3 [32.2-32.8] | 29.4 [29.1-30.2] | 0.91 | **yes, rofi_c faster** |
| `put_buffer` UnsafeArray, p50 µs | 8 B | 4.56 [4.44-4.63] | 4.43 [4.33-4.56] | 0.97 | no |
| `put_buffer` UnsafeArray, p50 µs | 4 KiB | 5.32 [5.25-5.37] | 5.45 [5.35-5.85] | 1.02 | no |
| `put_buffer` AtomicArray, p50 µs | 8 B | 35.7 [35.1-36.0] | 32.7 [31.9-34.3] | 0.92 | **yes, rofi_c faster** |
| `put_buffer` AtomicArray, p50 µs | 4 KiB | 45.5 [45.0-46.5] | 43.0 [42.3-44.0] | 0.95 | **yes, rofi_c faster** |
| `batch_store` UnsafeArray, p50 µs | 8 B | 34.0 [33.8-34.6] | 31.4 [31.0-31.9] | 0.92 | **yes, rofi_c faster** |
| `batch_store` AtomicArray, p50 µs | 8 B | 34.5 [34.3-35.2] | 32.8 [32.4-34.0] | 0.95 | **yes, rofi_c faster** |
| `batch_fetch_add` AtomicArray, p50 µs | 8 B | 62.5 [61.9-64.5] | 60.5 [59.0-61.0] | 0.97 | **yes, rofi_c faster** |
| `batch_fetch_add` UnsafeArray, p50 µs | 8 B | 62.5 [61.2-64.5] | 59.7 [57.3-60.7] | 0.95 | **yes, rofi_c faster** |

### When `rofi_c` may still be the better choice

- **Single active-message round-trip latency** is 2-4% (2 nodes) to 9% (4 nodes) lower on `rofi_c`, and so is the
  latency of AM-routed array operations. A workload dominated by blocking one-at-a-time AMs may run slightly faster on
  `rofi_c`. Aggregated AM traffic (`am_bw`, the bale kernels) shows no difference.
- **CXI (Slingshot):** CXI is not yet tested with the `libfabric` backend in this release. `libfabric` is the backend
  intended to support CXI, pending that testing, and nothing here measures CXI performance. `rofi_c` has a CXI build
  (`rofi-cxi`). See [The libfabric backend on CXI](#the-libfabric-backend-on-cxi).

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

## The libfabric backend on CXI

The `libfabric` backend has a CXI path, a port of C ROFI's CXI build. It compiles but is not yet tested on CXI
hardware; until it is, use `rofi_c` built with `rofi-cxi` on Slingshot.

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
