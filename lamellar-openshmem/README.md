# lamellar-openshmem

An OpenSHMEM 1.4 subset as a C API on top of the [Lamellar](https://crates.io/crates/lamellar) runtime (what is not
implemented is listed under [API coverage](#current-limitations)). C/C++ OpenSHMEM programs that stay within the subset
build unmodified against a generated `shmem.h` and run on any Lamellar backend (libfabric, UCX, shared memory),
including programs that use global/static data as remote targets.

Tested: on Lamellar 0.9.x (the in-tree runtime), the backends `libfabric` (the primary one; 2 nodes, 16 PEs per node,
`LAMELLAR_THREADS=4`), `ucx` (the same layout), and `shmem` and `shmem-dist-emu` (1 node). The CTest suite and every
test program pass on all four; see [Testing and benchmarking](#testing-and-benchmarking).

This crate is versioned on its own (not with `lamellar`): version 0.2.2 builds against `lamellar` 0.9.2, the version in
`Cargo.toml`. Inside this repository it builds against the in-tree `lamellar-runtime` (a path dependency, with the
runtime's own `[patch.crates-io]` lines), so its tests exercise the runtime it is checked out with; `ci/local-checks.sh`
runs them.

The design rule for this crate is that **the shim stays thin**: it maps SHMEM calls onto runtime operations
(RMA, atomics, collectives, progress) and holds as little logic of its own as possible. Where the runtime is slow
or missing something, the fix belongs in the runtime (see [Runtime changes](#runtime-changes)).

## Contents

1. [Quick start](#quick-start)
2. [Building and installing](#building-and-installing)
3. [Usage](#usage)
4. [Backends](#backends)
5. [Configuration](#configuration)
6. [Supported features](#supported-features)
7. [Current limitations](#current-limitations)
8. [Performance](#performance)
9. [Testing and benchmarking](#testing-and-benchmarking)
10. [Runtime changes](#runtime-changes)
11. [Future plans](#future-plans)
12. [Repository layout](#repository-layout)

## Quick start

> **`cargo install lamellar-openshmem` does not work**: the crate has no binary targets. It is a library
> (`libshmem.so`, `libshmem.a`, and a Rust `rlib` that exports the C ABI); install it with `cargo cinstall` as
> below. `cargo install lamellar-openshmem-tools` installs only the compiler wrappers and `oshrun`, which need an
> installed `libshmem`.

```bash
cargo install cargo-c                                              # once; provides `cargo cinstall`
cargo cinstall --release --prefix $HOME/shmem --features ucx   # libshmem.so/.a, shmem.h, shmem.pc, CMake package
cargo install --path lamellar-openshmem-tools --root $HOME/shmem                   # shmemcc, oshcc, shmemcxx, oshcxx, oshrun, shmemrun
export PATH=$HOME/shmem/bin:$PATH

shmemcc hello.c -o hello
LAMELLAR_BACKEND=ucx oshrun -N 2 --pes-per-node 4 ./hello      # inside a Slurm allocation
```

Without a checkout, the same install works from crates.io in two steps (the second runs `cargo cinstall` for you and
needs cargo-c):

```bash
cargo install lamellar-openshmem-tools --root $HOME/shmem
$HOME/shmem/bin/lamellar-openshmem-install --features ucx      # prefix defaults to $HOME/shmem
```

Pick the backend with the Cargo features at install time and `LAMELLAR_BACKEND` at run time (see [Backends](#backends)).

## Building and installing

Prerequisites: Rust 1.95 or newer for the published crate, which builds against `lamellar` 0.9.1 from crates.io
(`rustup update`; `lamellar-openshmem-install` checks this first). A build inside this repository uses the in-tree
runtime, which needs Rust 1.100 (its `rust-version`; Cargo enforces it); the checkout pins 1.100.0 in
`rust-toolchain.toml`, and that is the toolchain the tests use. Also: a C compiler, Python 3 (it generates `include/shmem.h`, which is also checked in), and for
the network backends the vendored libfabric/UCX/PMIx build dependencies already used by the Lamellar workspace (see
[`NATIVE_DEPENDENCIES.md`](https://github.com/pnnl/lamellar/blob/master/NATIVE_DEPENDENCIES.md)). For installing and for the tests you also need [cargo-c](https://github.com/lu-zero/cargo-c)
and CMake 3.20 or newer. The libfabric and ROFI backends also need libclang (your distribution's package, or `LIBCLANG_PATH`
set to the directory that holds `libclang.so`) because their bindings are generated at build time. cargo-c needs a recent Rust and, to build, OpenSSL 3 headers (or
`cargo install cargo-c --features vendored-openssl`).

Installation is done with cargo:

```bash
cargo cinstall --release --prefix <prefix> [--features <backend features>]   # the library
cargo install --path lamellar-openshmem-tools --root <prefix>                                # the compiler wrappers and launcher
```

`cargo cinstall` installs `lib/libshmem.so` (with its soname links), `lib/libshmem.a`, `include/shmem.h`,
`lib/pkgconfig/shmem.pc` and the CMake package `share/cmake/LamellarShmem/LamellarShmemConfig.cmake`. The wrappers go to
`<prefix>/bin`.

Backends are Cargo features. `lamellar-openshmem-install --list-features` prints the ones that `--features` accepts, read from the
library the install would build:

| Cargo feature | Backends it builds (`LAMELLAR_BACKEND`) | Notes |
|---|---|---|
| none (default) | `shmem-dist-emu`, `shmem` | single node; no PMIx and no network libraries, started by `oshrun` without a launcher service |
| `ucx` | `ucx-basic`, `ucx` | both UCX backends |
| `ucx-shared` | `ucx-basic`, `ucx` | the same, with UCX as shared libraries copied next to `libshmem.so` |
| `libfabric` | `libfabric-safe-basic`, `libfabric-basic`, `libfabric` | all three libfabric backends, libfabric linked statically (builds `libshmem.a`); `libfabric` is the recommended one, `libfabric-safe-basic` and `libfabric-basic` are deprecated (see below) |
| `libfabric-shared` | the same three | libfabric as `libfabric.so`, which `libshmem.so` needs; copied next to it |
| `rofi` | `rofi_c` | the ROFI C library over libfabric/verbs |

A transport feature always builds every backend of that transport; there is no way to pick one of them. Features combine
(`--features ucx,libfabric-shared`).

`libfabric-safe-basic` and `libfabric-basic` are deprecated since lamellar 0.9.2 and will be removed in lamellar 0.10: they are
slower than `libfabric` on every measured workload. Use `LAMELLAR_BACKEND=libfabric` (the default when the `libfabric` feature
is on). Until then they still work, and print a one-time `[LAMELLAR WARNING]` when selected.

Notes:

* The `libfabric-shared` feature builds libfabric as `libfabric.so`, and `libshmem.so` finds it through its `$ORIGIN` runpath, so it has
  to be copied next to `libshmem.so`: `tools/copy-libfabric.sh <target-dir>/<target-triple> <prefix>/lib` after installing.
  (`ucx-shared`, which builds UCX as shared libraries, has the equivalent `tools/copy-ucx.sh`.) The other backends are
  self-contained. `lamellar-openshmem-install` runs the right script for you.
* The network backends start through PMIx. If neither Slurm (`srun --mpi=list` shows `pmix`) nor a `prterun` on `PATH` provides it,
  `lamellar-openshmem-install` also builds PRRTE into `<prefix>/prrte`, which `oshrun` uses first (`--prrte` forces this,
  `--no-prrte` skips it). Without a network backend in `--features` it warns that the library is single-node only.
* `make` has a few conveniences (`make wrappers`, `make header`, `make check`); installing is not one of them.
* Multi-node runs of the network backends need either Slurm with PMIx support or `prterun`; `make prrte` builds the vendored
  PRRTE once into `target/fab/prrte` for clusters without it.

### A static `libshmem.a`

`tools/build-static.sh <backend> [prefix]` (prefix defaults to `target/stage/<backend>-static`) builds a self-contained static
library and installs it with the header, `shmem.pc`, the CMake package and the wrappers, and a PRRTE (`<prefix>/prrte`, built against the same vendored PMIx)
that `oshrun` uses in place of a `prterun` from `PATH`. `<backend>` is `shmem`, `ucx` or
`libfabric`, and names a family: the optimized lamellae, their `-basic` version and `shmem` are always built together (`ucx` gives
`ucx-basic`, `ucx`, `shmem-dist-emu` and `shmem`; `libfabric` gives `libfabric-safe-basic`, `libfabric`, `shmem-dist-emu`, `shmem`), and
`LAMELLAR_BACKEND` picks one at run time. The old `-opt` names are no longer accepted. It
builds without the `*-shared` features:

```bash
tools/build-static.sh ucx /opt/lamellar-shmem
shmemcc --shmem-static prog.c -o prog               # /opt/lamellar-shmem/bin/shmemcc
cc prog.c $(pkg-config --static --cflags --libs shmem) -o prog     # PKG_CONFIG_PATH=/opt/lamellar-shmem/lib/pkgconfig
```

or `find_package(LamellarShmem)` with `Lamellar::shmem_static` in CMake. The archive contains the shim, the runtime and the
fabric stack, and a program linked against it needs only system libraries (for example verbs, rdmacm, numa, libc), listed in
`<prefix>/lib/shmem.libs` and in `Libs.private` of `shmem.pc`. It does not need `libshmem.so`, `libfabric.so` or any UCX
library. The programs are not fully static executables: libc and those system libraries stay dynamic.

How the archives are made:

* **libfabric:** `cargo cinstall --library-type staticlib` already puts libfabric's objects into `libshmem.a`. (Only the shared
  `libshmem.so` has the versioned-symbol problem described below, because it links a shared `libfabric.so`.)
* **UCX:** cargo builds UCX and UCC as static archives but does not put them into the Rust static library, and both register
  their transports and components from static constructors, which an ordinary archive link drops. The script merges them
  into one relocatable object (`ld -r --whole-archive`) and adds it to `libshmem.a`, so the linker takes it whole. Link the
  archive with `--whole-archive` (as the wrappers and the CMake package do) so the shim's own active-message registrations
  survive too.

Sizes are about 42 MB for `libfabric` and 110 MB for `ucx`.

## Usage

### Compiling

`shmemcc` / `oshcc` wrap the C compiler and `shmemcxx` / `oshcxx` the C++ compiler:

```bash
shmemcc prog.c -o prog                 # dynamic link against libshmem.so
shmemcc --shmem-static prog.c -o prog  # link libshmem.a (UCX and libfabric: a prefix from tools/build-static.sh)
shmemcc --showme:compile               # print the flags instead of compiling (also :link, :command, :version)
```

`OSHCC_CC`, `OSHCC_CXX`, `OSHCC_CFLAGS` and `OSHCC_LDFLAGS` adjust the driver. The wrappers find the header and library next
to themselves (`<prefix>/bin/../{include,lib}`), or through `SHMEM_PREFIX` / `SHMEM_INCDIR` / `SHMEM_LIBDIR`, or `pkg-config
shmem`. Without the wrappers, use the installed files directly:

```bash
cc prog.c $(pkg-config --cflags --libs shmem) -Wl,-rpath,<prefix>/lib -o prog
# CMake: find_package(LamellarShmem REQUIRED); target_link_libraries(prog PRIVATE Lamellar::shmem)
```

Cargo does not allow `+` in a binary name, so the `shmemc++` / `oshc++` names are not provided; symlink them to `shmemcxx` if
you want them. There are no Fortran wrappers.

### Running

```bash
oshrun [-np N] [-N|--nodes M] [--pes-per-node P] prog [args...]
```

* **Inside a Slurm allocation** the processes are placed on the allocated nodes with `srun`: the single-node backends
  (`shmem-dist-emu`, `shmem`) directly, the network backends with `srun --mpi=pmix` where Slurm has PMIx, otherwise `prterun`.
* The single-node backends (`shmem-dist-emu`, `shmem`) take their rank, size and job id from PMIx when the library was built with a PMIx
  client (any network feature, `ucx`, `libfabric` or `rofi`, enables it, and so do the `ucx`, `libfabric` and `rofi`
  prefixes from `tools/build-static.sh`) and `LAMELLAR_NUM_PES` is not set, so
  `prterun` works. Otherwise, or when `LAMELLAR_NUM_PES` is set, they read `LAMELLAR_PE_ID`, `LAMELLAR_NUM_PES` and `LAMELLAR_JOB_ID`,
  which `oshrun` sets (or set them yourself under `srun`). A launcher that provides neither makes every process PE 0 of a 1-PE job;
  they then fight over the same `/dev/shm/lamellar_<job>_*` names (`shm_open ... File exists`).
* **Outside an allocation** the single-node backends start N local processes; other backends use `prterun`: the PRRTE
  bundled at `<prefix>/prrte` (next to `<prefix>/bin/oshrun`) when the library was installed with one (every prefix from
  `tools/build-static.sh`), otherwise one on `PATH`. Set `SHMEM_REQUIRE_ALLOCATION=1` to make `oshrun` refuse to run outside an allocation instead.
* PEs are launched unbound under `srun` and `prterun` (`--cpu-bind=none` / `--bind-to none`), the same as `hpc_launch`; the runtime pins each PE's threads itself. Set `OSHRUN_BIND=<policy>` (for example `core`) to bind each PE to its own cores from the launcher instead; the cores per PE are one per executor thread (so 1 for the default `single_thread` executor, or `LAMELLAR_THREADS` with a work-stealing executor), plus 1 when the progress thread is on.
* `-np N` is `nodes * pes-per-node` when both are given; an inconsistent combination is rejected.

### Global and static data

Static/global variables work as remote targets on the backends that can register the program's `.data`/`.bss`
(see [Backends](#backends)). The shim registers the writable, non-RELRO part of the main program's data segment at
`shmem_init`. Registration failure is not fatal: the program still runs and only global targets are unavailable
(`SHMEM_WARN_DATA=1` prints the reason). PIE and ASLR layouts are supported because offsets are taken relative to each
PE's own address.

## Backends

| Backend (`LAMELLAR_BACKEND`) | Scope | Globals as remote targets | Notes |
|---|---|---|---|
| `libfabric` | multi-node | yes | Raw libfabric calls. Collectives come from the vendored libfabric's collective provider and are slow (see limitations). |
| `ucx` | multi-node | yes | UCX with ticketed completion and UCC collectives. Best collective performance of the network backends. |
| `shmem` | single node | yes | POSIX shared memory. Remaps the program's `.data/.bss` onto a shared file; see caveats below. |
| `libfabric-safe-basic` | multi-node | yes | Original libfabric lamellae. **Deprecated** (lamellar 0.9.2, removed in 0.10); use `libfabric`. |
| `ucx-basic` | multi-node | yes | Original UCX lamellae. |
| `shmem-dist-emu` | single node | **no** | Original shared-memory lamellae. |
| `rofi` | multi-node | not tested | The feature exists; it is not exercised by the tests. |

The optimized lamellae (`libfabric`, `ucx`, `shmem`) are the ones the tests and tuning use. The original lamellae still build but are treated as
legacy.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `LAMELLAR_BACKEND` | build default | Which lamellae to use at run time. |
| `SHMEM_SYMMETRIC_SIZE` | 512 MiB | Size of the symmetric heap per PE, in bytes, or with a `K`/`M`/`G` suffix (`512M`). |
| `LAMELLAR_HEAP_SIZE` | `SHMEM_SYMMETRIC_SIZE` + 256 MiB headroom (the runtime default of 4 GiB is far too much with many PEs per node) | The RDMA-able pool the heap is carved from. Raised automatically when the symmetric heap plus headroom does not fit. |
| `LAMELLAR_THREADS` | runtime default | Lamellar worker threads. |
| `LAMELLAR_EXECUTOR` | `single_thread` (set by the shim) | Override the executor; the work-stealing one is `lamellar`. |
| `SHMEM_PROGRESS_THREAD` | off | `1` starts a background progress thread (costs a core per PE). |
| `SHMEM_PROGRESS_INTERVAL_US` | 0 | Sleep between progress passes. |
| `SHMEM_WARN_DATA` | off | Print why the data segment could not be registered. |
| `SHMEM_SYMMETRIC_VA` | off | `1` (or a hex address) maps the symmetric heap at one virtual address that is the same on every PE (default `0x300000000000`) and registers it with the runtime, so raw pointer values can be compared or shipped between PEs. Works on `ucx-basic`, `ucx`, `libfabric`, `shmem` and (through the same registration code) `shmem-dist-emu`. The runtime pool shrinks to its own headroom in this mode. On `shmem` and `shmem-dist-emu` the runtime has no collectives on such an external registration, so the whole-team collectives take the shim's pull-based paths there. |
| `LAMELLAR_SHMEM_EXTERNAL` | set to `1` by the shim for `shmem`, and for `shmem-dist-emu` when `SHMEM_SYMMETRIC_VA` is set | Enables the runtime's registration of caller memory on the single-node lamellae (the `.data/.bss` remap, the canonical heap). |
| `SHMEM_REQUIRE_ALLOCATION` | off | `oshrun` refuses to run outside a Slurm allocation. |
| `OSHRUN_LAUNCHER`, `OSHRUN_BIND` | | Launcher controls for the `srun-pmix` / `prterun` paths (see `lamellar-openshmem-tools/src/launch.rs`). |
| `SHMEM_PREFIX`, `SHMEM_INCDIR`, `SHMEM_LIBDIR`, `OSHCC_*` | | Where the compiler wrappers look for the library, and which compiler they drive. |

## Supported features

The built `libshmem.so` exports 596 `shmem_*` symbols, and `tests/check_header.sh` verifies that every function declared
in `include/shmem.h` is exported. By area:

* **Setup and queries:** `shmem_init`, `shmem_init_thread` / `shmem_query_thread`, `shmem_finalize`,
  `shmem_global_exit`, `shmem_my_pe`, `shmem_n_pes`, `shmem_pe_accessible`, `shmem_addr_accessible`,
  `shmem_info_get_version` / `shmem_info_get_name`.
* **Symmetric heap:** `shmem_malloc`, `shmem_calloc`, `shmem_align`, `shmem_realloc`, `shmem_free`, `shmem_ptr`.
* **RMA:** typed and sized `put`/`get`, single-element `p`/`g`, strided `iput`/`iget`, and the non-blocking `*_nbi`
  forms, plus `shmem_putmem`/`getmem` (and `_nbi`). Remote targets may be the symmetric heap or, on supporting
  backends, global/static data.
* **Atomics:** the 1.4 typed atomic family (fetch, set, swap, compare-swap, add, increment, and, or, xor and their
  fetch and non-blocking variants). `swap` uses the backends' native swap.
* **Ordering:** `shmem_fence`, `shmem_quiet`.
* **Synchronization:** `shmem_barrier_all`, `shmem_sync_all`, `shmem_barrier`, `shmem_sync` (active sets),
  point-to-point `shmem_wait_until` and `shmem_test` families, and distributed locks
  (`shmem_set_lock`, `shmem_clear_lock`, `shmem_test_lock`).
* **Collectives (legacy active-set API):** `shmem_broadcast32/64`, `shmem_collect32/64`, `shmem_fcollect32/64`, and the
  `*_to_all` reductions (`and`, `or`, `xor`, `max`, `min`, `sum`, `prod`) for the integer and `float`/`double` types.
* **Threading:** `SHMEM_THREAD_*` levels are accepted. The default executor is Lamellar's `single_thread`, so no
  background worker threads run next to the application.

### How collectives are served

* Whole-team `broadcast` and `fcollect` with a symmetric-heap source go to the runtime's collectives.
* Whole-team `*_to_all` reductions with a symmetric-heap source go to the runtime's allreduce.
* Whole-team `shmem_barrier`/`shmem_sync` and `shmem_barrier_all` go to the runtime barrier.
* Everything else (active-set subsets, static/global sources, `collect`) falls back to the shim's pull-based
  implementation: an entry barrier, then each member reads what it needs from the others.

## Current limitations

**API coverage**

* Not implemented: `shmem_alltoall*` / `shmem_alltoalls*` (part of 1.4), complex and `long double` reductions,
  `long double` types generally, and everything added in OpenSHMEM 1.5: teams (`shmem_team_*`), contexts
  (`shmem_ctx_*`), signalling operations, `test_all`/`wait_until_all` style multi-variable waits, `*_with_hints`
  allocation, and the `*mem` collective forms. The header says version 1.4.
* No Fortran wrappers.
* Subset collectives (active sets that are not the whole team) never use runtime collectives; they use the slower
  pull-based fallback, because the shim has no runtime team for an arbitrary `(start, stride, size)`.

**Backends**

* The original `shmem-dist-emu` backend cannot register globals. Its runtime allreduce reads the other PEs' data and folds it on the
  host, as `shmem` does, so `float` and `double` `*_to_all` work with the runtime reduce on (checked at 2, 4, 8 and 16
  PEs). The rest of its reductions (rooted `reduce`, `reduce_scatter`), which the shim does not use, still go through
  integer-only atomics. The original `libfabric-safe-basic` and `ucx-basic` backends have not been checked with the runtime reduce.
* `shmem` global-data caveats: the program's `.data/.bss` is copied to a per-PE file in `/dev/shm` and remapped
  `MAP_SHARED` over the original range, so (a) transparent huge pages are lost for that range, (b) a `fork`ed child
  shares the range with its parent, (c) writes to a global between the copy and the remap can be lost, (d) a failed
  remap destroys the mapping and aborts, (e) statically linking `libshmem.a` puts runtime statics inside the range,
  (f) the registered start must be page aligned, and (g) `/dev/shm` usage grows by the segment size per PE.
* `libfabric` collectives use the collective provider (`coll` over RxM) of the vendored libfabric 2.8.0. Upstream
  2.8.0 has two problems there, both handled in this tree: RxM completes collective transfers through the provider's
  callback only on the eager path, so collective messages above the 16 KiB eager limit hang (the vendored copy carries
  a patch, see [Runtime changes](#runtime-changes)); and `fi_broadcast` writes `ceil(count/ranks)*ranks` elements into
  the caller's buffer (the runtime pads, see below).
* **Static linking** needs a prefix made by `tools/build-static.sh` for the UCX and libfabric backends (see
  [A static libshmem.a](#a-static-libshmema)); the prefix from `cargo cinstall` with the `*-shared` features has no
  self-contained archive. The result still depends on the system's verbs, rdmacm and similar shared libraries, so it is
  not a fully static executable. The shared `libshmem.so` needs `libfabric.so` next to it for the libfabric backends,
  because libfabric's static objects carry versioned symbols that cannot be linked into a shared library.

**Performance** (relative to Open MPI's OSHMEM on the same InfiniBand cluster; see [Performance](#performance))

* The libfabric collectives scale linearly with PE count. The runtime barrier is slower than the shim's own dissemination
  barrier. Both are runtime items.
* Non-fetching atomics (`add`, `inc`) wait for completion on the network backends, unlike OSHMEM, which returns at once.
  Strided `iput`/`iget` are far slower than OSHMEM.
* On `libfabric`, put and get between ordinary memory and the heap are staged through the runtime's registered
  pool from 512 B up (the transfer size at which libfabric stops injecting). This protects against libfabric's
  registration cache going stale when a heap range is recycled, which can land a get in old physical pages. Staging
  blocks are recycled, and `*_nbi` operations stay asynchronous (the block is held until the next `shmem_quiet`). The
  copy is within about 5% of letting the provider register the buffer directly up to 4 KiB; at 64 KiB a put is about
  13% and a get about 32% slower, and from 1 MiB a put is 20% to 40% slower and a get about 1.9x slower (1 MiB get 169 us
  versus 90 us, 4 MiB get 659 us versus 345 us; two nodes). `LAMELLAR_RDMA_STAGING=0` restores the faster path without
  the protection. `ucx` is not affected.

**Other**

* The symmetric heap size is fixed at `shmem_init`.
* Heap-size settings interact: `LAMELLAR_HEAP_SIZE` must exceed `SHMEM_SYMMETRIC_SIZE` plus headroom.

## Performance

Compared with Open MPI's OSHMEM (5.0.2 on UCX) on one two-node InfiniBand cluster, medians of repeated runs; these are
indicative, since fabric state swings results by several times between jobs (compare variants inside one allocation):

* **Point-to-point, inter-node:** 8 B put and get latency is about 1.3 to 1.5x OSHMEM's on `ucx` and `libfabric`;
  large transfers (64 KiB and up) are on par, and `libfabric` reaches OSHMEM's bandwidth at 64 KiB. 8 B put message
  rate is about 0.6x.
* **Atomics, inter-node:** fetching atomics are about 1.5x OSHMEM's latency. `swap` was about 3x before it moved to the native swap, which halved its
  latency (5.8 to 2.8 us on `ucx`, 8.4 to 4.6 us on `libfabric`); it has not been re-measured against OSHMEM.
* **Collectives, 64 PEs on 2 nodes:** `ucx` broadcast and fcollect are within 1.5 to 2.5x of OSHMEM, `libfabric` is
  about 50x to 80x slower, and the barrier and `sum_to_all` are slower on both. Routing `sum_to_all` through the runtime
  was 4 to 20x faster than the shim's own fold.
* **Single node:** `shmem` is far ahead of OSHMEM on blocking atomics and contended fetch-add, behind it on small
  put/get latency and 8 B put message rate, and on par for large transfers.

## Testing and benchmarking

Tests are CMake/CTest programs built against an installed copy of the library, so they exercise the same install and
wrappers users get. Stage a backend and run its tests (the run needs a Slurm allocation, or a machine where `oshrun` can
start the processes):

```bash
tests/stage.sh ucx                                   # install into target/stage/ucx and build the tests
ctest --test-dir target/tests-build/ucx -L single-node --output-on-failure
ctest --test-dir target/tests-build/ucx -L multinode   --output-on-failure   # >= 2 nodes, network backends
ctest --test-dir target/tests-build/ucx -L aslr        --output-on-failure   # PIE / RELRO data-segment layouts
```

`tests/stage.sh` takes `shmem-dist-emu`, `shmem`, `ucx-basic`, `ucx`, `ucx-shared`, `libfabric-safe-basic` or `libfabric`. The tests
are the programs in `tests/c` and `tests/cxx` (ring, full API coverage, globals, bulk transfers, threads, non-blocking,
atomicity, progress, C++, and a reduction-correctness check); a test passes when the launcher exits 0, the success marker
appears once per PE, and no failure text appears (`tests/cmake/expect.cmake`).

For `ucx-basic`, `ucx`, `ucx-shared`, `libfabric-safe-basic` and `libfabric`, `tests/stage.sh` also runs `tools/build-static.sh` into
`target/stage/<backend>-static` and links the `ring_static` test against that archive (a second build of the backend, so
staging takes longer). `SHMEM_SKIP_STATIC=1` skips it and the static test.

Other checks: `tests/check_header.sh` (every declared function is exported), `tests/toolchain.sh` (installs into a
temporary prefix and builds and runs programs through the wrappers, static link, pkg-config and CMake;
`SHIM_FEATURES=<backend features>` selects the backend), and `make check` runs both.

Pre-release checks against the in-tree runtime: `ci/local-checks.sh` (format, that every Lamellar crate resolves to this
checkout, the build with every transport feature, the tools' unit tests, the header check, and the single-node CTest
suite on `shmem`; also reachable as `lamellar-runtime/ci/local-checks.sh --only openshmem`), and, inside a 2-node
allocation after staging a network backend, `ci/two-node.sh <backend> [PEs per node] [threads per PE]` (the backend's
whole CTest suite, then the test programs at 2 x 16 PEs with `LAMELLAR_THREADS=4` by default).

`tests/bench/shmem_bench.c` is a micro-benchmark that uses only the public API, so the same source builds against other
OpenSHMEM implementations (for example Open MPI's OSHMEM) for comparison:

```bash
oshrun -N 2 --pes-per-node 1 ./shmem_bench pt2pt amo        # sections: pt2pt amo contend barrier coll ops multi
```

PE 0 prints `CSV,bench,size_bytes,np,mem,p50_us,p99_us,mean_us,min_us,bw_MBps,rate_Mops` lines;
`BENCH_QUICK=1` shortens a run and `BENCH_NO_GLOBAL=1` skips targets in static memory. `tests/bench/summarize_bench.py`
summarizes the CSV output.

## Runtime changes

The shim depends on the following changes in `lamellar-runtime` (branch `openshmem-ffi-dev`, based on `origin/dev`).

**Already made**

* The public `SharedMemoryRegion` API the shim is built on (all in `memregion/shared.rs`):
  * `atomic_{add,sub,mul,bit_and,bit_or,bit_xor}` and their `atomic_fetch_*` forms, `atomic_compare_exchange`, and
    `_blocking` / `_unmanaged` variants of every atomic. Atomics run on the NIC where the backend has them.
  * `try_cast` / `cast`: view a region as another element type, checking that the byte offset and length are multiples
    of the new element size and that the allocation is aligned for it. The shim allocates its heap as `u64` words and
    views it as bytes and as `u32` / `u64`.
  * `put_ptr_blocking`, `put_ptr_unmanaged`, `get_into_ptr_blocking`, `get_into_ptr_unmanaged`: RMA to and from any local
    pointer. The local side is passed as an *unregistered* input (`MemregionRdmaInputInner::Unregistered`,
    `UnregisteredSlice`), so backends that need a registered source stage it; `CommSlice` is documented as
    registered-memory-only.
  * `try_register_external_shared_mem_region` (on `RemoteMemoryRegion`): collectively register caller-owned memory such
    as `.data/.bss` and get an ordinary `SharedMemoryRegion` back.
* `MemoryRegion`'s put, get, atomic and compare-exchange methods are generic over the element type, so
  `SharedMemoryRegion` and `OneSidedMemoryRegion` no longer clone the region with `as_base` on every call (about 20-25 ns
  per operation, measured on `shmem`).
* `register_external` (register caller-owned memory such as `.data/.bss` for remote access): a default in `CommMem`
  that returns `Unsupported`, with implementations on `libfabric-safe-basic`, `ucx-basic`, `ucx`, `libfabric` and `shmem`.
  On `shmem` it remaps the range onto a shared file (`shmem_lamellae/external.rs`).
* `shmem_lamellae/rdma.rs`: a 4 KiB-aliasing-aware copy (`copy_bytes`) for remote reads. Without it a 64 KiB+ heap
  get from a `malloc`'d buffer ran at 3.5 GB/s instead of about 50 GB/s whenever the destination was a few bytes past a
  page boundary relative to the page-aligned source.
* `libfabric_lamellae/fabric.rs::broadcast_inner`: broadcasts whose element count is not a multiple of the group
  size go through a zero-padded bounce buffer, because libfabric's collective provider writes `ceil(count/ranks)*ranks`
  elements into the caller's buffer.
* `libfabric_lamellae`: staging blocks for unregistered local buffers are recycled instead of allocated per transfer,
  and unmanaged (`*_nbi`) puts and gets stay asynchronous: the staging block, and a get's copy-out, are held until the next
  `wait_all`. (See the cost on large transfers under [Current limitations](#current-limitations).)
* `shmem_lamellae` (the original shmem backend): `reduce_all`, `reduce_all_into_buffer` and `reduce_all_in_place` read the
  other PEs' data in place and fold it with `local_reduce` (shared with `shmem`) instead of applying atomic fetch-ops
  into PE 0's data, so float reductions work and every PE gets the same bits.

**In the vendored libfabric** (`communication_frameworks/libfabric-src/libfabric`, release 2.8.0)

* `prov/rxm/src/rxm_cq.c`: upstream RxM completes collective-provider (peer-transfer) messages through the provider's
  callback only on the eager path, so any collective message above the 16 KiB eager limit hung. The carried patch
  completes SAR and rendezvous sends and receives through the callback as well, including when `FI_COMPLETION` was not
  requested. Upstream 2.8.0 still has the gap, so this is also an upstream report. The provenance and the validation
  of the patch on 2.8.0 are in `communication_frameworks/libfabric-src/README.md`.

**Needed or proposed (not done)**

1. **Collectives implemented in the runtime on one-sided primitives**, with algorithm choice by rank count, node layout
   and message size, taken from UCC and Open MPI's tuned/han components: dissemination or hierarchical barrier,
   k-nomial broadcast, recursive-doubling/Bruck allgather, k-nomial and SRA allreduce, with libfabric's own collectives
   kept only for large messages. Motivation: libfabric's provider scales linearly in PE count and has the two problems
   described under [Current limitations](#current-limitations).
2. **A faster runtime barrier**: node-leader hierarchy with a shared-memory node barrier.
3. **A true all-to-all collective.** The runtime's `alltoall` is an all-gather on at least `ucx` and `shmem`
   (every PE contributes the same `len` elements) and the libfabric version was not verified (documented on
   `CommAllocCollectiveAllToAll` in `comm/collective.rs`). `shmem_alltoall*` / `shmem_alltoalls*` stay unimplemented in the
   shim until the runtime has a personalized exchange (source `len * num_pes`, block `j` to PE `j`) that behaves the same on
   every lamellae.
4. **The remaining reductions on the original `shmem-dist-emu` lamellae** (`reduce`, `reduce_into_buffer`, `reduce_scatter`) still use
   integer-only atomics (`typed_atomic_fetch_op` in `comm/atomic.rs` has no `f32`/`f64`), so floats panic there; the shim
   does not use them. Converting them to the host fold that `reduce_all` now uses, or retiring that lamellae, closes it.
5. **Non-blocking-completion semantics for `add`/`inc`** on the network lamellae, to close the AMO gap to OSHMEM.
6. **Runtime teams for arbitrary PE subsets** (cached per PE list) so OpenSHMEM active sets and, later, 1.5 teams can use
   runtime collectives.
7. **Error reporting for collective failures** instead of silent spins: the libfabric wait loops should surface
   a failed collective with a message and a timeout.
8. **Strided RMA (`iput`/`iget`) as a native runtime operation** instead of per-element transfers.
9. Upstream the two libfabric fixes (the RxM completion patch, and a fix for the broadcast overrun).
10. **Feature-gate the LamellarArray code.** The shim uses only memory regions, but the runtime always
    compiles the array module (about 85k lines), which adds build time and code the shim never reaches. Gating it behind a
    Cargo feature (off for the shim) would shrink the build. The main coupling is that the memory-region code imports a few
    array traits from `src/array.rs`, which would have to move out first. Arrays such as `UnsafeArray` were evaluated as a
    foundation for the shim and offer nothing it needs: they sit on top of memory regions, do arithmetic and reductions
    through active messages, and expose no raw pointer.
11. **Static libfabric inside `libshmem.so`.** Building libfabric without symbol versioning would let its static objects link
    into the shared library, removing the need to ship `libfabric.so` next to it. (A static `libshmem.a` with libfabric inside
    already works, see above.)

## Future plans

* Fill the API gaps: `shmem_alltoall*`, complex and `long double` reductions (Rust has no `long double`; an opaque 16-byte value
  with the arithmetic in a small C helper would do), then the 1.5 features (teams, contexts, signalling ops,
  multi-variable waits, `*_with_hints`, `*mem` collectives).
* Route active-set subsets and teams through runtime collectives once the runtime has subset teams.
* Land the runtime collectives layer above and re-measure against OSHMEM: target within 2x at 64 PEs for 8 B barrier,
  broadcast, fcollect and `sum_to_all`.
* Fix the AMO gaps and strided RMA, then re-measure the four optimized lamellae.
* Check the original `ucx-basic` backend with the runtime reduce and barrier defaults, or retire it (`libfabric-safe-basic` and `libfabric-basic` are deprecated, removal in lamellar 0.10).
* A single-node PIE/ASLR test for `shmem`, and a measurement of the huge-page cost of the `.data/.bss` remap on
  large static arrays.

## Repository layout

```
src/        the shim: state.rs (init, heap, data segment, progress), rma.rs, amo.rs, coll.rs, sync.rs, heap.rs
include/    gen_shmem_h.py generates shmem.h (checked in)
assets/     shmem.h as cargo-c installs it
cmake/      the CMake package installed by cargo cinstall
lamellar-openshmem-tools/   a separate small crate: shmemcc, oshcc, shmemcxx, oshcxx (compiler wrappers); oshrun, shmemrun (launcher);
            lamellar-openshmem-install (builds and installs libshmem through cargo-c)
tests/      CMakeLists.txt and c/, cxx/ programs; stage.sh (install a backend and build the tests); bench/ micro-benchmark
tools/      build-static.sh (self-contained static libshmem.a), helpers that copy libfabric.so / UCX libraries next to
            libshmem.so, and one that builds the vendored PRRTE
ci/         local-checks.sh (pre-release checks against the in-tree runtime), two-node.sh (network backends, 2 nodes)
Makefile    wrappers, header, prrte and check targets
```
