Lamellar - Rust HPC runtime
=================================================

Lamellar is an investigation of the applicability of the Rust systems programming language for HPC as an alternative to C and C++, with a focus on PGAS approaches.

**Minimum supported Rust version: 1.100** (1.95 up to 0.9.1). The runtime workspace uses edition
2024. This checkout pins Rust 1.100.0 for development in the repository-root
`rust-toolchain.toml`, which rustup selects automatically.

**New in 0.9: OpenSHMEM on Lamellar.** The [`lamellar-openshmem`](https://crates.io/crates/lamellar-openshmem) crate implements most of the OpenSHMEM 1.4 C API on top of this runtime, so unmodified C and C++ OpenSHMEM programs run on Lamellar's UCX, libfabric and shared-memory backends. `lamellar-openshmem-tools` installs it (`cargo install lamellar-openshmem-tools`, then `lamellar-openshmem-install --features ucx`) and provides the `shmemcc` compiler wrappers and the `oshrun` launcher. See the [`lamellar-openshmem` README](https://github.com/pnnl/lamellar/tree/master/lamellar-openshmem).

# Some Nomenclature
Through out this readme and API documentation (https://docs.rs/lamellar/latest/lamellar/) there are a few terms we end up reusing a lot, those terms and brief descriptions are provided below:
- `PE` - a processing element, typically a multi threaded process, for those familiar with MPI, it corresponds to a Rank.
    - Commonly you will create 1 PE per psychical CPU socket on your system, but it is just as valid to have multiple PE's per CPU
    - There may be some instances where `Node` (meaning a compute node) is used instead of `PE` in these cases they are interchangeable
- `World` - an abstraction representing your distributed computing system
    - consists of N PEs all capable of communicating with one another
- `Team` - A subset of the PEs that exist in the world
- `AM` - short for [Active Message](https://docs.rs/lamellar/latest/lamellar/active_messaging)
- `Collective Operation` - Generally means that all PEs (associated with a given distributed object) must explicitly participate in the operation, otherwise deadlock will occur.
    - e.g. barriers, construction of new distributed objects
- `One-sided Operation` - Generally means that only the calling PE is required for the operation to successfully complete.
    - e.g. accessing local data, waiting for local work to complete

# Features

Lamellar provides several different communication patterns and programming models to distributed applications, briefly highlighted below
## Active Messages
Lamellar allows for sending and executing user defined active messages on remote PEs in a distributed environment.
User first implement runtime exported trait (LamellarAM) for their data structures and then call a procedural macro [#\[lamellar::am\]](https://docs.rs/lamellar/latest/lamellar/active_messaging/attr.am.html) on the implementation.
The procedural macro produces all the necessary code to enable remote execution of the active message.
More details can be found in the [Active Messaging](https://docs.rs/lamellar/latest/lamellar/active_messaging) module documentation.

## Darcs (Distributed Arcs)
Lamellar provides a distributed extension of an [`Arc`](https://doc.rust-lang.org/std/sync/struct.Arc.html) called a [Darc](https://docs.rs/lamellar/latest/lamellar/darc).
Darcs provide safe shared access to inner objects in a distributed environment, ensuring lifetimes and read/write accesses are enforced properly.
More details can be found in the [Darc](https://docs.rs/lamellar/latest/lamellar/darc) module documentation.

## PGAS abstractions

Lamellar also provides PGAS capabilities through multiple interfaces.

### LamellarArrays (Distributed Arrays)

The first is a high-level abstraction of distributed arrays, allowing for distributed iteration and data parallel processing of elements.
More details can be found in the [LamellarArray](https://docs.rs/lamellar/latest/lamellar/array) module documentation.

### Low-level Memory Regions

The second is a low level (unsafe) interface for constructing memory regions which are readable and writable from remote PEs.
Note that unless you are very comfortable/confident in low level distributed memory (and even then) it is highly recommended you use the LamellarArrays interface
More details can be found in the [Memory Region](https://docs.rs/lamellar/latest/lamellar/memregion) module documentation.

# Network Backends

Lamellar relies on network providers called Lamellae to perform the transfer of data throughout the system.
Pick a backend with a Cargo feature at build time and choose among the compiled-in backends at runtime with `LAMELLAR_BACKEND=<name>`
(or `--lamellae <name>` with `#[lamellar::main]`, or `Backend::*` in the world builder). If you do not choose, the first available of
`ucx`, `libfabric`, `rofi_c`, `ucx-basic` is used, then the deprecated `libfabric-basic` and `libfabric-safe-basic` (only when
no other network backend is compiled in), otherwise `local`. `ucx` comes first because it is the recommended backend on InfiniBand:
it performed best on most fine-grained operations and collectives in our scale tests. CXI/Slingshot builds normally do not include `enable-ucx`, so they
still pick `libfabric`. Set `LAMELLAR_BACKEND=libfabric` to choose `libfabric` in a build that has both.

**Deprecated (since 0.9.2, removed in 0.10):** `libfabric-basic` and `libfabric-safe-basic` (features `enable-libfabric-basic`,
`enable-libfabric-safe-basic`; the 0.8 `libfabric-sys` and `libfabric` backends). They are slower than `libfabric` on every
measured workload; use `libfabric` instead. They still build and work as before in 0.9.x, and print a one-time
`[LAMELLAR WARNING]` when selected.

Each transport comes in an optimized form, which is the default and what most users want, and a `-basic` form kept as a simpler
reference implementation for debugging and for measuring what the optimizations buy.

| Backend | Feature | Scope | Use it for |
|---|---|---|---|
| `local` | always on | one PE | development; the default when nothing else is enabled |
| `shmem` | always on | one node, many processes | fastest single-node runs |
| `shmem-dist-emu` | always on | one node, many processes | emulating a distributed backend on one node |
| `ucx` | `enable-ucx` | many nodes | distributed runs over UCX |
| `ucx-basic` | `enable-ucx-basic` | many nodes | reference UCX path |
| `libfabric` | `enable-libfabric` | many nodes | distributed runs directly over libfabric (verbs) |
| `libfabric-basic` | `enable-libfabric-basic` (deprecated) | many nodes | **deprecated, removed in 0.10; use `libfabric`.** Reference libfabric path on the raw bindings |
| `libfabric-safe-basic` | `enable-libfabric-safe-basic` (deprecated) | many nodes | **deprecated, removed in 0.10; use `libfabric`.** Reference libfabric path on the safe `lamellar-libfabric` wrapper |
| `rofi_c` | `enable-rofi-c` | many nodes | the original ROFI transport |

- `local` -  used for single-PE (single system, single process) development (this is the default when no other backend is enabled).
- `shmem` and `shmem-dist-emu` -  multiple PEs on one node, as separate processes, communicating through shared memory. Single node only by design.
    - `shmem` places every PE's symmetric heap at the same virtual address in a shared window and moves active messages through a zero-copy mailbox of per-PE-pair byte rings (the `stream` batcher is its default). It can also make a program's own `.data`/`.bss` reachable by other PEs (opt-in with `LAMELLAR_SHMEM_EXTERNAL=1`).
    - `shmem-dist-emu` uses the same command-queue active-message path as the network backends, so it behaves as much like a distributed run as one node allows; select it with `LAMELLAR_BACKEND=shmem-dist-emu`. It is never the default.
    - Both are always compiled in (no feature).
- `rofi_c` - used for multi-PE (multi system, multi-process) distributed development, based on the Rust OpenFabrics Interface Transport Layer (ROFI) (<https://github.com/pnnl/lamellar/tree/master/communication_frameworks/rofi>).
    - Enabled by adding ```features = ["enable-rofi-c"]``` to the lamellar entry in your `Cargo.toml` file. This builds against ROFI's default PMI-1 backend; add the `rofi-pmix` feature to use ROFI's PMIx backend instead (ROFI has no PMI-2 client, so PMI-1/PMIx are the only choices), `rofi-shared` to link ROFI and libfabric as shared libraries, and `rofi-cxi` to build for the CXI (Slingshot) provider. The modifiers each switch ROFI on by themselves and combine freely.
    - Choosing the ROFI version: the ROFI C library comes from the `rofisys` crate. `rofisys` 0.5.3 on crates.io has the ROFI of lamellar 0.9.2, built against `lamellar-libfabric-sys` 0.2 (the bundled libfabric 2.8.0). Builds inside the repository use the checkout's copies through a `[patch.crates-io]` in `lamellar-runtime/Cargo.toml`; to use a clone from your own application, add the same lines (see "Using your clone from your own application" below). To use a ROFI you built yourself, set `ROFI_DIR` to its install prefix. `cargo tree -i rofisys` shows which one a build uses. Details in the [ROFI and libfabric guide](docs/rofi-and-libfabric.md).
- `libfabric`, `libfabric-basic`, `libfabric-safe-basic` - used for multi-PE distributed development directly against [libfabric](https://ofiwg.github.io/libfabric/).
    - Enabled by adding ```features = ["enable-libfabric"]``` (or `enable-libfabric-basic`, `enable-libfabric-safe-basic`) to the lamellar entry in your `Cargo.toml` file
    - **Recommended:** `ucx` on InfiniBand/verbs. Of the libfabric-based backends, use `libfabric` over `rofi_c`: it is faster on small one-sided puts/gets, network atomics and collectives, slightly slower on single active-message round trips on 4 nodes (equal within run-to-run variation on 2 nodes), and it is the maintained one (measurements: [Performance: ucx, libfabric and rofi_c](docs/rofi-and-libfabric.md#performance-ucx-libfabric-and-rofi_c-on-infiniband)). CXI/Slingshot is not yet tested with `libfabric` in this release.
    - `libfabric` uses the raw `lamellar-libfabric-sys` bindings with a recycled staging-block pool and targets the verbs provider (and, untested, the CXI provider: see [libfabric on CXI (Slingshot)](#libfabric-on-cxi-slingshot-untested)); `libfabric-basic` uses the same bindings without the staging pool; `libfabric-safe-basic` goes through the safe `lamellar-libfabric` wrapper. `libfabric-basic` and `libfabric-safe-basic` are deprecated since 0.9.2 and will be removed in 0.10: use `libfabric`.
- `ucx`, `ucx-basic` - used for multi-PE distributed development based on [UCX](https://github.com/openucx/ucx) (with UCC for collectives).
    - Enabled by adding ```features = ["enable-ucx"]``` (or `enable-ucx-basic`) to the lamellar entry in your `Cargo.toml` file
    - `ucx` runs one UCX worker per executor thread (at most four by default) and stages small gets into unregistered buffers through registered memory; `ucx-basic` is the original single-worker path.
    - All of the above distributed backends rely on system libraries (e.g. libfabric, ROFI, UCX) which may not be installed on your system.

Choosing: one node, for speed: `shmem`. One node, to emulate a distributed run while developing or debugging: `shmem-dist-emu`. Several nodes: `ucx` or `libfabric`, whichever matches your network. Chasing a bug or comparing against a baseline: the `-basic` form of the same transport (`ucx-basic` for ucx, `shmem-dist-emu` for shmem; the libfabric `-basic` forms are deprecated).

The long term goal for lamellar is that you can develop using the `local` backend and then when you are ready to run distributed switch to a distributed backend (e.g. `rofi_c`, `libfabric`, `ucx`) with no changes to your code.
Currently the inverse is true, if it compiles and runs using a distributed backend it will compile and run when using `local` and `shmem` with no changes.

Additional information on using each of the lamellae backends can be found below in the `Running Lamellar Applications` section. For building, running and testing the `rofi_c` and `libfabric` backends (prerequisites, choosing the ROFI version, a system libfabric, verbs and CXI/Slingshot, launchers, troubleshooting), see the [ROFI and libfabric installation guide](docs/rofi-and-libfabric.md).

## Vendored Dependencies

The distributed backends above depend on native C libraries (PMIx, PRRTE, libfabric, UCX, UCC, ROFI, hwloc, libevent). For each of these, lamellar can either build a bundled ("vendored") copy from source, or link against a system-installed version.

For the full breakdown of required packages, backend-by-backend native library tables, and system-install env vars, see [NATIVE_DEPENDENCIES.md](https://github.com/pnnl/lamellar/blob/master/NATIVE_DEPENDENCIES.md) in the parent `lamellar` repo (also mirrored at `NATIVE_DEPENDENCIES.md` in this directory).

**By default on Linux, lamellar vendors PMIx/PRRTE/libevent/hwloc from source** — every native dependency pulled in by the default feature set (`with-pmix`, `vendored-deps`, `enable-lamellar-main`) is built from source, including hwloc, which the vendored PMIx build (`openpmix-src`) compiles from its bundled source and shares with PRRTE. This is what you want on clusters/containers where you don't control what's installed, or where installed versions are outdated/incompatible. To use a system hwloc instead, set `HWLOC_DIR` (see below).

> **Slurm site, and you do not want PRRTE built?** Build with `--no-default-features --features srun-launcher,<backend features>`. That is the default feature set with `srun` as the only launcher: PRRTE is neither built nor linked, so the slowest vendored build disappears, and the job is started with `srun` (or inside `salloc`/`sbatch`). Pick the PMI to match your Slurm plugin (`srun --mpi=list`); see [Choosing the launcher](#choosing-the-launcher-prterun-or-srun).

The relevant feature flags:
- `with-pmix` (**enabled by default**) - selects PMIx as the backend for the `pmi` abstraction crate (used by `enable-libfabric`/`enable-ucx`), via `pmi/with-pmix`. Just a backend selection — doesn't vendor anything by itself, see `vendored-pmi` below.
- `vendored-pmi` (**enabled by default**) - builds `pmi`'s PMIx (and PMI/PMI2, if those backends are selected instead/as well) from source, via `pmi/vendored`. Without it, `pmi`'s backend links a system install.
- `vendored-deps` (**enabled by default**) - shorthand for `vendored-pmi` + `vendored-libevent` + `vendored-pmix`, everything the default set builds from source. Use `--no-default-features` to link system copies instead.
- `enable-lamellar-main` (**enabled by default**) - builds PRRTE from source (via `prrte-sys/prrte-src`) for the `#[lamellar::main]` launcher, and pulls in `pmix-sys` as PRRTE's PMIx dependency. PRRTE reuses whichever hwloc `pmix-sys` built or linked. The launcher carries both `prterun` and `srun` support and picks at run time (see [Choosing the launcher](#choosing-the-launcher-prterun-or-srun)).
- `enable-lamellar-main-srun` - the same `#[lamellar::main]` with `srun` as the only launcher; PRRTE is not built.
- `vendored-pmix` (**enabled by default**) - builds PMIx from source (via `pmix-sys/openpmix-src`) for whichever of `enable-lamellar-main` / `enable-rofi-c(-shared)` pulled `pmix-sys` in. Without it, a system PMIx is linked instead — useful on clusters where PMIx is already installed and version-matched to the system Slurm/PRRTE. **Note:** `pmix-sys` is a single shared crate — `vendored-pmi` above requests vendoring for it too (independently, for the `pmi`-crate use case), so both toggles need to be off to get a fully system-linked PMIx.
- `vendored-libevent` (**enabled by default**) - builds libevent from source for PRRTE (and, when PMIx is also vendored, for PMIx too), via `prrte-sys/vendored-libevent` and `pmix-sys/vendored-libevent`. Without it, a system libevent is linked instead.
- `enable-rofi-c` - builds ROFI against its default PMI-1 backend; no `pmix-sys` involved. `rofi-pmix` switches ROFI to its PMIx backend instead — pulls in `pmix-sys`, with vendoring controlled by the same `vendored-pmix`/`vendored-libevent` toggles above. `rofi-shared` links ROFI and libfabric as shared libraries, and `rofi-cxi` builds ROFI for the CXI provider.
- `srun-launcher` - convenience alias for the default feature set with `srun` as the only launcher in place of PRRTE (use it with `--no-default-features`). PRRTE is not built or linked; `#[lamellar::main]` launches with `srun`. See [Choosing the launcher](#choosing-the-launcher-prterun-or-srun).
- `system-pmix-launcher` - convenience alias for the default feature set minus `vendored-deps` (and `with-pmi2`, which has no system copy to find), for clusters with a system-installed, version-matched PMIx/PRRTE (and libevent) — see the recipe below.

To link against system libraries instead, disable default features and select only what you need, e.g.:
```toml
lamellar = { version = "...", default-features = false, features = ["enable-rofi-c"] }
```

### Using a system install per dependency

Each native dependency has its own env-var override, checked by the corresponding `-sys`/`-src` crate's build script. Set the var and drop the matching vendoring feature; everything else about the feature set stays the same:

| Dependency | Env var(s) | Notes |
|---|---|---|
| PMIx | `PMIX_LIB_DIR` + `PMIX_INCLUDE_DIR` (links `pmix-sys` itself) and/or `PMIX_DIR` (PRRTE's own `--with-pmix`, if not pkg-config-discoverable) | drop `vendored-pmix`, and `vendored-pmi` too if `enable-libfabric`/`enable-ucx` are in use — see note above |
| PRRTE | `PRRTE_LIB_DIR` + `PRRTE_INCLUDE_DIR` + `PRRTE_BIN_DIR` | use `prrte-sys` with `prrte-src` omitted, see `prrte-sys`'s README |
| hwloc | `HWLOC_DIR` (install prefix) | no feature to disable — when set, the vendored PMIx build links it instead of building its bundled hwloc, and PRRTE reuses the same one |
| libevent | `LIBEVENT_DIR` (install prefix) | drop `vendored-libevent` |
| PMI/PMI2 | `PMI_LIB_DIR` / `PMI2_LIB_DIR` | drop `vendored-pmi` |
| libfabric | `OFI_DIR` (install prefix) | used automatically if set, no feature to disable |
| UCX | `UCX_DIR` (install prefix) | used automatically if set, no feature to disable |
| UCC | `UCC_DIR` (install prefix) | used automatically if set, no feature to disable |
| ROFI | `ROFI_DIR` (install prefix) | used automatically if set, no feature to disable |

Example, on an HPC cluster with a system-installed, version-matched PMIx/PRRTE/libevent already on `PKG_CONFIG_PATH` (or pointed to via `PMIX_DIR`/`LIBEVENT_DIR`) (set `HWLOC_DIR` too if hwloc isn't found automatically):
```toml
lamellar = { version = "...", default-features = false, features = ["system-pmix-launcher"] }
```

Example, PRRTE/PMIx/libevent vendored but hwloc linked from a system install — this is just the default feature set (no feature overrides needed), pointed at a Homebrew hwloc:
```
HWLOC_DIR=$(brew --prefix hwloc) cargo build
```
Requires `brew install hwloc libevent pkgconf`. If PMIx/PRRTE's `autoreconf` step fails
with `bad interpreter: /usr/bin/perl5.30: No such file or directory`, your Homebrew
autotools are linked against a stale perl — fix with `brew reinstall autoconf automake libtool`.

See each `-sys`/`-src` crate's README (`pmix-sys`, `prrte-sys`, `openpmix-src`, `prrte-src`, `lamellar-ucx-sys`, `lamellar-ucc-sys`, `rofi-sys`) for further detail on that crate's own vendoring sub-features.

### Shared libraries and your own build.rs

**In the default configuration you do not need this.** The vendored native libraries (PMIx, PRRTE, libevent, hwloc, libfabric, UCX, UCC) are built as static archives and linked into your binary, so there is nothing to locate at run time.

You only need to act when your binary links **shared** native libraries, for example:
- `rofi-shared`, or the `shared` feature of `libfabric-sys` or `lamellar-ucx-sys`
- system installs found through `OFI_DIR`, `UCX_DIR`, `UCC_DIR`, `ROFI_DIR`, `PMIX_LIB_DIR`, etc. whose `.so` files are not in a default linker path

Cargo does not pass a dependency's `rustc-link-arg` (where the rpaths are set) on to your crate's binary, so such a binary will fail to start with `error while loading shared libraries` unless the library directories are found some other way. You have two options:

1. Set `LD_LIBRARY_PATH` (or source the `lamellar_env.sh` that lamellar's build script writes to its `OUT_DIR`; set `LAMELLAR_ENV_SCRIPT_DIR=<dir>` at build time to also get a copy in `<dir>`, or read its path from the `DEP_LAMELLAR_ENV_SCRIPT` build metadata) before running.
2. Bake the rpaths into your binary. `lamellar` exports the directories it adds to its own rpath as build metadata, `DEP_LAMELLAR_RPATH_DIRS` (a `:`-separated list), which your own `build.rs` can re-emit:

```rust
// build.rs  (add `build = "build.rs"` to [package] if it is not picked up automatically)
fn main() {
    println!("cargo:rerun-if-env-changed=DEP_LAMELLAR_RPATH_DIRS");
    let dirs = std::env::var("DEP_LAMELLAR_RPATH_DIRS").unwrap_or_default();
    for dir in dirs.split(':').filter(|d| !d.is_empty()) {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{dir}");
    }
}
```

`DEP_LAMELLAR_*` is only visible to crates that depend on `lamellar` directly. The rpaths are absolute paths into your `target/` directory, so a binary built this way is not relocatable; copy the libraries and set your own rpath (for example `$ORIGIN/lib`) if you need to deploy it elsewhere.

# Building from a clone (new to Rust? start here)

If you come from C/C++/MPI, the mapping is roughly: `Cargo.toml` is the Makefile/CMakeLists, `cargo` is `make` + a package manager, a *feature* is a `--enable-xxx` configure flag, and an *environment variable* like `OFI_DIR` is the same idea as autotools' `--with-libfabric=<prefix>`.

**Install Rust** (once, no root needed): `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`, then restart your shell. You also need a C compiler, `make`, `cmake`, `perl`, and clang/libclang (see [NATIVE_DEPENDENCIES.md](https://github.com/pnnl/lamellar/blob/master/NATIVE_DEPENDENCIES.md)).

**You do not edit any `Cargo.toml` to build the examples in a clone.** The snippets like `lamellar = { version = "...", features = [...] }` elsewhere in this README are for *your own application's* `Cargo.toml`, when you depend on Lamellar from your own project. Inside `lamellar-runtime/`, the same choices are made on the command line:

| In your app's `Cargo.toml` | On the command line in `lamellar-runtime/` |
|---|---|
| `features = ["enable-libfabric"]` | `--features enable-libfabric` |
| `default-features = false` | `--no-default-features` |

Cargo builds `lamellar` itself from the clone. The supporting crates (`pmi`, the libfabric and UCX crates, ...) come from crates.io, except `rofisys`, `lamellar-libfabric-sys`, `lamellar-libfabric-src` and `lamellar-libfabric`: the `[patch.crates-io]` section at the bottom of `lamellar-runtime/Cargo.toml` points them at `communication_frameworks/rofi-sys`, `communication_frameworks/libfabric-sys`, `communication_frameworks/libfabric-src` and `communication_frameworks/libfabric` in the clone, because the ROFI fixes, the libfabric link fix and the bundled libfabric 2.8.0 on this branch are not on crates.io yet. `cargo tree --features enable-rofi-c -i rofisys`, `cargo tree --features enable-libfabric -i lamellar-libfabric-sys` and `cargo tree --features enable-libfabric -i lamellar-libfabric-src` show the checkout paths. To build another supporting crate from the clone, uncomment its Variant B line in that section. See the [ROFI and libfabric guide](docs/rofi-and-libfabric.md) for building and running `rofi_c` and `libfabric`. Downloaded crates are cached under `~/.cargo`. On a machine without outbound network, run `cargo fetch` on a login node first, then build with `--offline`.

**Using your clone from your own application.** A `[patch]` section only takes effect in the top-level crate being built, so the one in this repo is *not* inherited by an application that depends on Lamellar, also when the dependency is a path into the clone. To get this branch's ROFI and libfabric bindings in your application, add these patches to your app's `Cargo.toml`:

```toml
[dependencies]
lamellar = { path = "/path/to/lamellar-repo/lamellar-runtime", features = ["enable-rofi-c", "enable-libfabric"] }

[patch.crates-io]
rofisys = { path = "/path/to/lamellar-repo/communication_frameworks/rofi-sys" }
lamellar-libfabric-sys = { path = "/path/to/lamellar-repo/communication_frameworks/libfabric-sys" }
lamellar-libfabric-src = { path = "/path/to/lamellar-repo/communication_frameworks/libfabric-src" }
lamellar-libfabric = { path = "/path/to/lamellar-repo/communication_frameworks/libfabric" }
lamellar-ucx-sys = { path = "/path/to/lamellar-repo/communication_frameworks/lamellar-ucx-sys" }
# or take all five from GitHub:
# rofisys = { git = "https://github.com/pnnl/lamellar", branch = "runtime/hardening-0.9" }
# lamellar-libfabric-sys = { git = "https://github.com/pnnl/lamellar", branch = "runtime/hardening-0.9" }
# lamellar-libfabric-src = { git = "https://github.com/pnnl/lamellar", branch = "runtime/hardening-0.9" }
# lamellar-libfabric = { git = "https://github.com/pnnl/lamellar", branch = "runtime/hardening-0.9" }
# lamellar-ucx-sys = { git = "https://github.com/pnnl/lamellar", branch = "runtime/hardening-0.9" }
```

Without them the build uses the ROFI of `rofisys` 0.5.2, the `lamellar-libfabric-sys` 0.1.3 build script and the libfabric 2.7.0 of `lamellar-libfabric-src` 0.1.3 from crates.io; with only the `lamellar-libfabric-src` line and not the `lamellar-libfabric` one, `lamellar-libfabric` 0.1.2 from crates.io does not compile against the 2.8.0 headers. To take other supporting crates from the clone as well, copy their lines from the Variant B list at the bottom of `lamellar-runtime/Cargo.toml`, replacing the `../` prefix with the absolute path of your clone (Variant A does the same with the GitHub repository).

### Build and run an example

Pick a backend feature (`enable-libfabric`, `enable-ucx`, `enable-rofi-c`, ...; see "Network Backends") and an example name (anything under `examples/`, or a `[[example]]` entry in `Cargo.toml`):

```
cd lamellar-runtime
cargo build --profile release-dev --features <backend-feature> --example <example-name>
cargo run   --profile release-dev --features <backend-feature> --example <example-name> -- -- --pes 2 --lamellae <backend>
```

For instance `--features enable-libfabric --example hello_world_am` with `--lamellae libfabric`. The executable lands in `target/release-dev/examples/<example-name>`. Distributed runs need an allocation first (see "Running Lamellar Applications"). The first build is slow because it compiles the bundled native libraries; later builds are incremental.

### Running every example or test as Slurm jobs (maintainer scripts)

Three scripts in `lamellar-runtime/` run the whole example or test set across backends and configurations, one Slurm allocation per group, and collect each run's output in a results directory:

| Script | What it does |
|---|---|
| `run_examples.rs` | Runs the examples across lamellae, executors, batchers and command-queue settings, with resume support and a summary of failures. Run it with [`rust-script`](https://rust-script.org): `rust-script run_examples.rs --help`. |
| `run_tests_on_nodes.rs` | Runs the integration tests (`cargo test`) one test and backend configuration per `salloc` allocation. `rust-script run_tests_on_nodes.rs --plan` lists what would run (add `--skip-build` to skip the build). |

**Caveats.** These scripts have only been used on a single Slurm cluster and are not general tools. They assume `salloc` is available, that compute nodes can see the build directory (a shared file system), and a node layout (core counts, allocation sizes) like that cluster's, and the lists of tests and backends inside them are the project's own. Expect to modify them before they run unchanged on another system. The two `.rs` scripts take the site-specific Slurm settings from the environment instead:

| Variable | Meaning |
|---|---|
| `LAMELLAR_SLURM_PARTITION` | partition passed to `salloc` as `-p <value>` (unset: the cluster's default partition) |
| `LAMELLAR_SLURM_EXCLUDE` | nodes to avoid, passed as `--exclude=<value>` (unset: none) |
| `LAMELLAR_RESULTS_DIR` | base directory for `run_examples.rs` results (default `lamellar_results` in the working directory) |
| `LAMELLAR_TEST_RESULTS_DIR` | results directory of `run_tests_on_nodes.rs` (default `test_results/nodes`) |

### Using a system install of a native library (example: libfabric)

Each native library (libfabric, UCX, UCC, ROFI, PMIx, ...) is either built from bundled source (the default) or taken from an existing install. For most of them, pointing an environment variable at the install prefix (the directory containing `lib/` and `include/`) is all it takes; the table in "Using a system install per dependency" lists the variable for each. For libfabric:

```
export OFI_DIR=/path/to/libfabric/prefix                 # contains lib/libfabric.so, include/rdma/fabric.h
export LD_LIBRARY_PATH=$OFI_DIR/lib:$LD_LIBRARY_PATH     # shared libs must be findable at run time
cargo build --profile release-dev --features enable-libfabric --example hello_world_am
```

The same pattern works for the other backends, e.g. `UCX_DIR`/`UCC_DIR` with `enable-ucx`, or `ROFI_DIR` (plus `OFI_DIR`, since ROFI is built on libfabric) with `enable-rofi-c`.

Caveats:
- Lamellar's bindings are only tested against specific library versions (for libfabric, see [libfabric-sys' README](../communication_frameworks/libfabric-sys/README.md)); other releases may mismatch.
- After changing a `*_DIR` variable, run `cargo clean -p <crate>` (or just `cargo clean`) if the build script does not notice the change. `OFI_DIR` and `OFI_LINK` are noticed; `ROFI_DIR` is not noticed by the crates.io `rofisys` 0.5.2 (run `cargo clean -p rofisys`), and is by the `rofi-sys` in this checkout.
- These variables are read by the crates' build scripts, not by `Cargo.toml`, so there is nothing to edit.

### "Vendored" libraries are a separate question

The default features also build PMIx, PRRTE, libevent and hwloc from source. These provide the `#[lamellar::main]` launcher, not the network transport. If your cluster already has version-matched PMIx/PRRTE, you can skip building them with `--no-default-features --features system-pmix-launcher,<backend-feature>` (see "Vendored Dependencies"). If your cluster runs Slurm and you would rather not build PRRTE at all, use `--no-default-features --features srun-launcher,<backend-feature>`: `srun` is then the launcher. If unsure, keep the defaults: slower to build but self-contained. `--no-default-features` *alone* removes the launcher, which is not what you want for running the examples.

# Using Lamellar 
Lamellar is capable of running on single node workstations as well as distributed HPC systems.
For a workstation, simply copy the following to the dependency section of you Cargo.toml file:

``` lamellar = "0.9.2" ```

If planning to use within a distributed HPC system copy the following to your Cargo.toml file:

```lamellar = { version = "0.9.2", features = ["enable-libfabric"]}``` # you can also use "enable-ucx", "enable-rofi-c" instead/in addition too

NOTE: on a Slurm cluster you can skip building PRRTE (the slowest of the bundled builds) with ```lamellar = { version = "0.9.2", default-features = false, features = ["srun-launcher", "enable-libfabric"] }``` — jobs are then launched with `srun`. See [Choosing the launcher](#choosing-the-launcher-prterun-or-srun).

NOTE: as of Lamellar 0.6.1 It is no longer necessary to manually install Libfabric, the build process will now try to automatically build libfabric for you.
If this process fails, it is still possible to pass in a manual libfabric installation via the OFI_DIR envrionment variable.

For both environments, build your application as normal

```cargo build (--release)```

### Shutdown: drop distributed objects before the world

Dropping the last `LamellarWorld` handle (normally at the end of `main`) shuts the runtime down collectively. Drop every
array, Darc, memory region and team created from the world before that point. An object that outlives the world (kept
in a `static` or `OnceLock`, leaked with `Box::leak` or `std::mem::forget`, or owned by a thread that is not joined)
keeps the world team alive, and the program does not exit: the PEs wait in the shutdown and, after
`LAMELLAR_DEADLOCK_WARNING_TIMEOUT` seconds, print a barrier or world-drop warning. This is a known limitation of
0.9.x.

## Release Profiles
Lamellar's `Cargo.toml` defines three release profiles, tuned for different stages of development:

- `release` — fully optimized (`opt-level = 3`, `lto = true`, `codegen-units = 1`). Slowest to compile, best runtime performance. Use this for benchmarking and production runs.
  ```toml
  [profile.release]
  opt-level = 3
  lto = true
  codegen-units = 1
  ```
- `release-dev` — same optimization level as `release` but with LTO disabled and parallel codegen units, trading a bit of runtime performance for much faster incremental builds. We recommend copying this profile into your own application's `Cargo.toml` and using it during active development.
  ```toml
  [profile.release-dev]
  inherits = "release"
  opt-level = 3
  lto = false
  codegen-units = 256
  ```
- `release-debug` — `release-dev` plus debug symbols (including for dependencies), for when you need a debugger or backtraces on an otherwise optimized build.
  ```toml
  [profile.release-debug]
  inherits = "release-dev"
  debug = true
  [profile.release-debug.package."*"]
  debug = true
  ```

To build/run with a custom profile:
```
cargo build --profile release-dev --example <example-name>
cargo run --profile release-dev --example <example-name> -- <app args>
```

We do **not** recommend using the default `debug` profile (i.e. building without `--release`/`--profile`) for anything beyond quick correctness checks — the performance impact of unoptimized builds can significantly affect Lamellar's runtime execution, especially for communication-heavy applications.

# Running Lamellar Applications
A Lamellar application's `main` function must be annotated with `#[lamellar::main]` (see examples above), which is responsible for launching the requested number of PEs. You still construct the world yourself (e.g. via `LamellarWorldBuilder`) inside `main`.

The generated `main` detects whether it's already running as a launched PE (e.g. under PRRTE/srun); if not, it re-executes itself under a launcher (`prterun` by default, or `srun` with `LAMELLAR_LAUNCHER=srun`, see [Choosing the launcher](#choosing-the-launcher-prterun-or-srun)) using the arguments given after the launcher-args separator described below. This means a single `cargo run`/binary invocation transparently becomes a multi-PE job — you no long need to invoke launcher commands manually

Before launching, `#[lamellar::main]` also patches the binary's `RPATH`/`RUNPATH` (via `readelf`/`patchelf`) with the build-output library directories found on `LD_LIBRARY_PATH`, so launched PEs can find dependencies like libfabric/UCX/rofi without you having to export `LD_LIBRARY_PATH` yourself. If this patching fails for some reason (e.g. `patchelf`/`readelf` unavailable), fall back to sourcing the generated `lamellar_env.sh` before running. `build.rs` writes it to the `out/` directory of the `lamellar` build script (`target/<profile>/build/lamellar-*/out/`, nothing is written to your source tree); build with `LAMELLAR_ENV_SCRIPT_DIR=<dir>` set to also get a copy in `<dir>`:
```
source lamellar_env.sh
```

### UCX and libfabric environment setup

When UCX and libfabric support are linked into the same program (`enable-ucx` or
`enable-ucx-basic` together with `enable-libfabric*` or `enable-rofi-c`), the UCX
library installs memory hooks while the program loads, before `main`, whichever
backend is chosen afterwards. Those hooks break libfabric's memory-registration
cache and can produce wrong results, so they must be switched off for the
`libfabric*` and `rofi_c` backends. That is only possible in the environment the
program starts with; Lamellar never changes it at runtime.

- **Self-launched** `#[lamellar::main]` programs (run without `srun`, `prterun` or
  `mpirun`): the built-in launcher sets `UCX_MEM_EVENTS=no` for the PEs it starts
  when the backend is `libfabric*` or `rofi_c`, unless it is already set. If
  hooks are explicitly left enabled and no `FI_MR_CACHE_MONITOR` or
  `FI_MR_CACHE_MAX_COUNT` override was provided, it instead sets
  `FI_MR_CACHE_MAX_COUNT=0` for them.
- **`srun`, `prterun`, `mpirun`, `#[lamellar::test]`**: export the setting yourself
  so every PE gets it, for example
  ```
  export UCX_MEM_EVENTS=no
  srun ... ./program                      # with --export=<list>, add UCX_MEM_EVENTS=no
  prterun -x UCX_MEM_EVENTS ... ./program
  mpirun -x UCX_MEM_EVENTS ... ./program  # Open MPI; MPICH/Hydra: -genv UCX_MEM_EVENTS no
  ```
  If none of `UCX_MEM_EVENTS`, `UCX_MEM_MMAP_HOOK_MODE`, `FI_MR_CACHE_MONITOR` and
  `FI_MR_CACHE_MAX_COUNT` is set, the world builder stops with an error that says
  this before the fabric starts. If the hooks are enabled explicitly (for example
  `UCX_MEM_EVENTS=yes`) without an MR-cache override, or a shared system UCX
  (`UCX_DIR`) is used with them on, the libfabric fabric refuses to open.
  `FI_MR_CACHE_MAX_COUNT=0` (cache off) also avoids the conflict, at a cost.
  Explicit MR-cache overrides remain the user's responsibility.
- **UCX backend**: `LAMELLAR_BACKEND=ucx` (the default when it is compiled in)
  needs none of this and keeps UCX's hooks.

For self-launched `libfabric*` programs, an unset `FI_MR_CACHE_MAX_SIZE` defaults
to the launching parent's physical memory. On heterogeneous allocations, set it
explicitly for the intended nodes. External/test launches that leave it unset
use the provider default; the runtime no longer sets a per-rank value.

### libfabric on CXI (Slingshot): untested

**Untested on CXI hardware; collaborators to validate.** Since 0.9.2 the `libfabric` backend can also run on the CXI
(HPE Slingshot) provider. It was ported from C ROFI's CXI build and compiles, but it has only been run on InfiniBand
(verbs). CXI (Slingshot) results are pending for both `libfabric` and `rofi_c` (built with `rofi-cxi`).

Use it with the `enable-libfabric` feature (no `rofi-cxi` needed) and `LAMELLAR_ROFI_PROVIDER=cxi` (and
`LAMELLAR_ROFI_DOMAIN=cxi0` or another domain if needed); a build that also has `rofi-cxi` defaults to `cxi`. Without it
the backend asks for verbs, exactly as before. PE 0 prints one `[LAMELLAR WARNING] libfabric backend on provider family
Cxi ...` line at start-up when the CXI path is in use.

What differs from verbs, all decided at run time from the provider's `fi_info`, not from a build feature:
- `fi_getinfo` hints as C ROFI's CXI build: provider `cxi`, `FI_MR_ENDPOINT | FI_MR_ALLOCATED | FI_MR_PROV_KEY` (no
  `FI_MR_VIRT_ADDR`), manual progress, a 4096-entry transmit queue. Unlike C ROFI it asks for `FI_THREAD_SAFE` and
  `FI_DELIVERY_COMPLETE` (C ROFI keeps CXI's `FI_TRANSMIT_COMPLETE`), because this backend issues from many threads and
  its blocking puts and atomics promise that the target has applied them.
- Every memory region is bound to the endpoint and enabled (`fi_mr_bind` + `fi_mr_enable`) when the provider's
  `mr_mode` has `FI_MR_ENDPOINT`.
- Without `FI_MR_VIRT_ADDR`, puts, gets and atomics name the byte offset into the remote region instead of its virtual
  address (C ROFI's fixes R5/R6). Address translation between PEs still uses the exchanged virtual addresses.
- Without `FI_COLLECTIVE` (it is not requested on CXI) the backend uses no libfabric collectives: memory-region keys are
  exchanged through PMI, the barrier is the RMA barrier, and the array and memory-region collectives take the put/get
  path.

What a tester should check (2 or more nodes, 1 and several PEs per node, 1 and several threads per PE):
1. Start-up: `hello_world_am` (or any example) starts and exits cleanly with `LAMELLAR_ROFI_PROVIDER=cxi`, and PE 0
   prints the warning line with "RMA targets are region offsets, libfabric collectives off". Report the full output if
   `fi_getinfo`, `fi_endpoint`, `fi_mr_bind` or `fi_mr_enable` fails.
2. Puts and gets: the RDMA examples and tests (`memregion` put/get, `UnsafeArray`/`ReadOnlyArray` load-store, 8 B to
   several MiB) give correct data, both with blocking and with awaited handles. Wrong data at the right length points at
   the offset addressing.
3. Atomics: `AtomicArray` and `GlobalLockArray` tests (fetch-add, compare-exchange, the batch ops) give correct results,
   also with several PEs per node (same-node peers mix CPU and NIC atomics).
4. Small blocking puts do not hang: 8-64 B `put_blocking` and array stores in a loop. A hang in a counter wait means CXI
   does not count injected writes on the bound counter, which the backend relies on.
5. Sub-team allocations: teams over overlapping PE sets (for example {0,1}, then {1,2}, then the world), each allocating
   memory regions and arrays; then `register_external` regions (the program's static data) used by every PE.
6. Collectives and barriers: `barrier`, `sum_all`/`gather_all` on memory regions and arrays, and team barriers, at the
   largest PE count available (they are the PMI and put/get paths on CXI).
7. Scale and memory: start-up time and memory at the largest node and PE count available (the PMI key exchange grows
   with the number of allocations).
8. Failure: kill one PE mid-run and note whether the others end or hang. A hang in a wait for a dead peer is a known
   open issue on every libfabric-based backend, not a CXI regression, but report it.
Please compare each run with `rofi_c` on the same nodes, and send the command lines, the node and PE counts and the
output.

## local / shmem (single system, one or many processes)
Launch directly, no separate launcher required:
```cargo run --release-dev --example <example-name> -- <app args>```

To run multiple PEs on a single system (shared-memory backend), add a second `--`-separated section with launcher args:
```
cargo run --profile release-dev --features '<feature-list>' --example <example-name> -- <app args> -- --pes 4 --lamellae shmem
```
- everything before the first `--` is `cargo`'s own arguments (profile, features, which binary/example to build)
- everything between the two `--` is forwarded to your application unmodified
- everything after the second `--` is forwarded to the launcher (`prterun`/`srun`) — `--np <N>` sets the number of PEs, `--map-by` controls process/thread placement, etc.

Example (uses the `enable-ucx`, `enable-libfabric` and `enable-rofi-c` features together, launching 2 PEs, 4 threads each):
```
cargo run --profile release --features 'enable-ucx,enable-libfabric,enable-rofi-c' --example load_store_test -- AtomicArray Block f32 128 -- --pes 2 --threads-per-pe 4 --lamellae shmem
```

or for an example where the binary does not take arguments (note the `-- --` this is necessary due to how cargo parses args):
```
cargo run --profile release --features 'enable-ucx,enable-libfabric,enable-rofi-c' --example am_no_return -- -- --pes 2 --threads-per-pe 4 --lamellae shmem
```


**NOTE** passing these feature flags via command line are relevant to running the examples in this repository, in your own crate you would pass these directly to the lamellar entry in your cargo.toml file.

### Consistent PE flags (`--pes` / `--pes-per-node`)

Instead of hand-writing launcher-native flags (`--map-by node:PE=<N> --np <N>` for prterun, `--ntasks-per-node=<N> --cpus-per-task=<N>` for srun), you can use launcher-agnostic flags after the second `--`, and `#[lamellar::main]` translates them to whichever launcher is active (`prterun` or `srun`):
- `--pes <N>` — total number of PEs across all nodes
- `--pes-per-node <N>` — PEs per node
- `--threads-per-pe <N>` - Threads per pe

Give any or all (`LAMELLAR_PES`/`LAMELLAR_PES_PER_NODE,LAMELLAR_THREADS` env vars work as fallbacks too). If neither `--pes` or `--pes-per-node` is given (and `--nodes` wasn't either): with the `local` backend (the default when no other backend feature is enabled, or set explicitly via `LAMELLAR_BACKEND=local` or `--lamellae shmem`), defaults to a single PE using all available threads; every other backend (e.g. `shmem`) defaults to one PE per NUMA domain on the host. PEs are launched unbound and the runtime pins their executor threads itself, splitting each node's cores evenly among the PEs on it (see `LAMELLAR_NIC_NEAR` for NIC-aware placement). For prterun this is injected as `--map-by ppr:<pes-per-node>:node --bind-to none` (ranks are placed in blocks, `<pes-per-node>` consecutive ranks on each node, as srun and `oshrun` do), for srun as `--cpu-bind=none`. To bind from the launcher instead, pass your own flags (for example `--map-by node:PE=<N>` or `--cpu-bind=cores`). If you already pass a native flag (`--np`, `--map-by`, `--ntasks[-per-node]`, `--cpus-per-task`, `--cpu-bind`) yourself, it's left alone and nothing is injected on top of it.

With `prterun`, giving `--pes` without `--pes-per-node` (or `--nodes`) means the PEs fill the nodes at hand: all of them on this node, or spread evenly over the nodes of the current SLURM allocation (`SLURM_JOB_NUM_NODES`). The default thread count and the `--map-by node:PE=<threads>` binding are sized for that layout, so `--pes 4` on one node gives each PE a quarter of the cores instead of four PEs competing for one. Pass `--pes-per-node` (or `--nodes`) to say otherwise.

```
cargo run --profile release-dev --example load_store_test -- AtomicArray Block f32 128 -- --pes 8 --pes-per-node 4 --threads-per-pe 4 --lamellae shmem
```

### Other launch flags

- `--lamellae <name>` — sets `LAMELLAR_BACKEND` for the launched job (same values as the `LAMELLAR_BACKEND` env var: `local`, `shmem`, `shmem-dist-emu`, `rofi_c`, `libfabric`, `libfabric-basic`, `libfabric-safe-basic`, `ucx`, `ucx-basic`). `--help` lists which of these are actually available in the build (backend features that weren't enabled at compile time aren't offered) and which one is the compiled-in default.
- `--cmd-queue <variant>` — sets `LAMELLAR_CMD_QUEUE` for the launched job (`batched`, `get` (default), `geteager`, `getslots`, `put`, `putslots`, `puteager`).
- `--batcher <variant>` — sets `LAMELLAR_BATCHER` for the launched job (`auto` (default: `stream` on `shmem`, else `adaptive`), `simple`, `adaptive`, `stream`, `direct`, `team_am`, `vec_simple` (experimental), `vec_team_am` (experimental)).
- `--help` / `-h` — print all launch flags recognized after the second `--` and exit, without launching anything.

## distributed backends (multi-process, multi-system)
1. Allocate compute nodes on the cluster (this allows us to reuse nodes for subsequent runs without paying an allocation overhead):
    - ```salloc -N 2```
2. run your application the same way as above (`cargo run ... -- <app args> -- <launcher args>`) — `#[lamellar::main]` handles invoking `prterun`/`srun` across the allocated nodes; select the distributed backend via `--lamellae <backend>` or setting `LAMELLAR_BACKEND` (e.g. `rofi_c`, `libfabric`, `ucx`).

### Choosing the launcher (`prterun` or `srun`)

`#[lamellar::main]` is a convenience for starting the job; the runtime itself does not depend on it. The launcher only has to give each PE a rank and a PMI service for the backend to bootstrap from.

**Default: `prterun`.** The default features (`enable-lamellar-main`) vendor and build PRRTE, and the binary re-executes itself under its `prterun`. That works with or without a scheduler, and inside a Slurm allocation it uses the allocation's nodes. Run the binary directly inside an `salloc`/`sbatch` allocation:
```
salloc -N 2 ./app <app args> -- --nodes 2 --pes 8
```

**`prterun` on a node shared with other users.** `prterun` keeps its session files under `$TMPDIR` (or `/tmp` when that is unset) in a directory named `prtrn.<pid>`, by PID only. On a login node that other users also launch from, a stale `prtrn.<pid>` left behind by someone else can carry the PID your `prterun` is given; it then cannot create its files and the job does not start, with `PMIx detected a call to mkdir was unable to create the desired directory ... Permission denied` on stderr. This looks like a random failure: the chance per launch is the number of such stale directories over `pid_max`, so it shows up in long test runs as an occasional failed case. Point `TMPDIR` at a directory of your own before launching:
```
export TMPDIR=/tmp/$USER; mkdir -p -m 700 "$TMPDIR"
```
The environment is inherited by `prterun` and its daemons, which create the directory on each node if it is missing. `PRTE_MCA_prte_tmpdir_base=<dir>` has the same effect for PRRTE alone. The integration tests (`tests/*.rs`) assert an empty stderr, so under them this failure is reported as a failed test case, not a launcher error.

**Selecting `srun`.** The same binary can launch with `srun` instead (no rebuild). Set `LAMELLAR_LAUNCHER=srun`; `LAMELLAR_LAUNCHER=prterun` (or unset) keeps the default. With `srun` the launch flags are translated to `--ntasks[-per-node]`, `--cpus-per-task`, `--cpu-bind=none` and `--kill-on-bad-exit=1` (so one PE's panic ends the whole job, which `srun` does not do by default), and anything else after the second `--` goes to `srun` unchanged (for example `--mpi=pmi2`).
```
LAMELLAR_LAUNCHER=srun salloc -N 2 ./app <app args> -- --nodes 2 --pes 8 --mpi=pmi2
```

**Launching with `srun` yourself.** A process that is a task of a multi-task Slurm step (`SLURM_STEP_ID` set and `SLURM_NTASKS` greater than 1) is treated as already launched, as are processes that have `PMIX_RANK`, `PMI_RANK`, `OMPI_COMM_WORLD_RANK` or `FLUX_TASK_RANK`. So this works with the default build, without `LAMELLAR_LAUNCHER`, and the binary does not start a launcher of its own:
```
srun --mpi=pmi2 --kill-on-bad-exit=1 -N 2 -n 8 ./app <app args>
```
Always give `--kill-on-bad-exit=1` when you start the job with `srun` yourself. When a PE panics (on a runtime thread, or uncaught out of `main`), the runtime exits that process with status 101 and relies on the launcher to end the others; `srun` does not do that by default, so the remaining PEs wait forever in a collective for the one that is gone (tested: a plain `srun` stayed hung until it was killed, with the flag the job ended at once). The launch path where the binary starts `srun` itself adds the flag for you.

The batch script of an `sbatch` job and the shell of an `salloc` allocation are not steps, so a binary run there still launches itself. A single-task step (`srun -n1 ./app -- --pes 4`) is not treated as launched either, so it launches as well.

**The PMI has to match the launcher.** The network backends (`ucx`, `ucx-basic`, `libfabric`, `libfabric-safe-basic`) take their rank from a PMI that the `pmi` crate selects. `prterun`, `srun --mpi=pmix` and Open MPI's `mpirun` provide **PMIx**; Slurm's `--mpi=pmi2` provides **PMI2**. These are different wire protocols: a PMI2 client refuses to start under `prterun` (`launcher not compatible with PMI2 client`), and a PMIx client under a Slurm that offers only `pmi2` or `none` fails with `Error initializing PMI`, as does any build launched with no PMI plugin (a plain `srun` on a site whose default is `--mpi=none`). `srun --mpi=list` shows what the site offers.

The default features compile in both PMIx (`with-pmix`) and PMI2 (`with-pmi2`), so the same binary runs under `prterun` and under Slurm's PMI2. When more than one PMI is compiled in, the backend is chosen at start-up from what the launcher set up, with no rebuild:

| The process has | Backend used |
|---|---|
| `PMIX_RANK` (`prterun`, `srun --mpi=pmix`, `mpirun`) | PMIx |
| `PMI_FD` or `PMI_RANK` (`srun --mpi=pmi2`, Hydra) | PMI2 (PMI1 if that is the only legacy one built) |
| neither | the first one compiled in, in the order PMIx, PMI2, PMI1 |

To build one PMI only (a smaller build), use `--no-default-features` and list the features you want. `system-pmix-launcher` (a system PMIx) leaves PMI2 out; add `with-pmi2,vendored-pmi` to it if you want PMI2 too.

**Leaving PRRTE out of the build.** To drop the vendored PRRTE build entirely, enable `enable-lamellar-main-srun` instead of `enable-lamellar-main` (that needs `--no-default-features`, because the default features include `enable-lamellar-main`). The binary then launches with `srun` only, and `LAMELLAR_LAUNCHER` has nothing to choose between. `srun-launcher` is the default feature set with this change (PMIx and PMI2 both built); for a single PMI list the features yourself:
```
cargo build --profile release-dev --no-default-features --features srun-launcher,<backend features>
cargo build --profile release-dev --no-default-features \
    --features with-pmi2,vendored-pmi,enable-on-node-shmem,enable-lamellar-main-srun,<backend features>
```

**Process binding when you launch `prterun`, `mpirun` or `srun` yourself.** Lamellar splits each node's cores between its PEs itself, but only when the launcher leaves the PEs unbound: a PE the launcher has bound keeps that binding, and its main thread, worker threads and helper threads all run inside it. Several launcher defaults bind too tightly. A plain `prterun --np N --host ...` binds each rank to one core, and `prterun --map-by ppr:N:node` without `--bind-to` binds to one core at 1-2 PEs per node and puts several PEs of a node on the same few cores at more. With such a binding, barriers and gets were 4-1000x slower in our tests, and some runs timed out.
- Pass `--bind-to none` to `prterun` / `mpirun` (or `--cpu-bind=none` to `srun`), and Lamellar places the PEs. The built-in launchers do this for you.
- Or bind each PE to its own cores, as many as its threads (`LAMELLAR_THREADS`, which counts the PE's main thread): `prterun --map-by ppr:N:node:PE=<threads> --bind-to core` (`srun --cpus-per-task=<threads> --cpu-bind=cores`). This was within about 5-15% of an unbound launch in our tests.
- On machines with SMT (hyperthreads), count physical cores, not hardware threads: Lamellar counts logical CPUs and can put two worker threads on the two hardware threads of one core. On one 16-core SMT workstation, pinning each thread to its own physical core by hand was 13% faster than `prterun`'s default placement, and `--map-by ppr:2:node:PE=4 --bind-to core` was 7% faster.

At start-up the first PE of each node prints a warning when the launcher bound a PE to cores that another PE of the node shares, or to fewer cores than its threads (`LAMELLAR_LAYOUT_WARNING=0` turns it off).

**Without `#[lamellar::main]`.** You can write your own `main`, build the world yourself, and start the PEs with any launcher that provides a rank and a PMI (`srun`, `prterun`, `mpirun`, `flux run`). Build without `enable-lamellar-main` (`--no-default-features`) to skip the PRRTE build.

### Auto-allocation (`--nodes`, requires the `with-salloc` feature)

Step 1 above can be skipped: pass `--nodes <N>` after the second `--` (or set `LAMELLAR_NODES`) and, if you're not already inside a SLURM allocation, `#[lamellar::main]` runs `salloc -N <N> <your original command>` for you and blocks until it's granted, then proceeds as normal inside the allocation. If `--pes`/`--pes-per-node` is given without `--nodes`, the node count is derived from it (`nodes = ceil(pes / pes_per_node)`); giving all three requires them to agree (`pes == nodes * pes_per_node`) or the run fails fast with an error instead of guessing. If `salloc` isn't found, or no node count can be resolved, this step is skipped and behavior is unchanged from before.

This behavior is opt-in: build with `--features with-salloc` (in addition to `enable-lamellar-main`). Without it, `--nodes`/`LAMELLAR_NODES` is still parsed and still feeds PE-count defaults, but no `salloc` call is made — a warning is printed and the run proceeds as if `--nodes` weren't given.

Extra `salloc` flags (partition, time limit, account, qos, ...) can be passed through with `--salloc-opts`: everything after it, up to the next `--` (or end of args), is forwarded to `salloc` verbatim.

```
cargo run --release --example load_store_test -- AtomicArray Block f32 128 -- --nodes 2 --pes-per-node 4

cargo run --release --example load_store_test -- AtomicArray Block f32 128 -- --nodes 2 --salloc-opts --partition foo --time 01:00:00 --
```

Examples 
--------
All of the examples in the [documentation](https://docs.rs/lamellar/latest/lamellar) should also be valid Lamellar programs (please open an issue if you encounter an issue).

Our repository also provides numerous examples highlighting various features of the runtime: <https://github.com/pnnl/lamellar/tree/master/lamellar-runtime/examples>

Additionally, we are compiling a set of benchmarks (some with multiple implementations) that may be helpful to look at as well: <https://github.com/pnnl/lamellar-benchmarks/>

Below are a few small examples highlighting some of the features of lamellar, more in-depth examples can be found in the documentation for the various features.
# Selecting a Lamellae and constructing a lamellar world instance
You can select which backend/lamellae to use by specifing the --lamellae <backend> arg to a binary (your binaries main function must be prepended with `#[lamellar::main]`)
```cargo run --release -- <app args> -- --lamellae <backend>```

or by setting the following envrionment variable:
```LAMELLAR_BACKEND="backend"``` where backend is one of `local`, `shmem`, `shmem-dist-emu`, `rofi_c`, `libfabric`, `libfabric-basic`, `libfabric-safe-basic`, `ucx`, or `ucx-basic`.

or by setting the backend programmatically:
```
use lamellar::Backend;
#[lamellar::main]
fn main(){
 let mut world = lamellar::LamellarWorldBuilder::new()
        .with_lamellae( Default::default() ) //default is `Local` unless a distributed backend feature is active
        //.with_lamellae( Backend::RofiC ) //explicity set the lamellae backend to rofi_c,
        //.with_lamellae( Backend::Local ) //explicity set the lamellae backend to local
        //.with_lamellae( Backend::Shmem ) //explicity set the lamellae backend to use shared memory
        .build();
}
```


# Creating and executing a Registered Active Message
Please refer to the [Active Messaging](https://docs.rs/lamellar/latest/lamellar/active_messaging) documentation for more details and examples
```
use lamellar::active_messaging::prelude::*;

#[AmData(Debug, Clone)] // `AmData` is a macro used in place of `derive` 
struct HelloWorld { //the "input data" we are sending with our active message
    my_pe: usize, // "pe" is processing element == a node
}

#[lamellar::am] // at a highlevel registers this LamellarAM implemenatation with the runtime for remote execution
impl LamellarAM for HelloWorld {
    async fn exec(&self) {
        println!(
            "Hello pe {:?} of {:?}, I'm pe {:?}",
            lamellar::current_pe, 
            lamellar::num_pes,
            self.my_pe
        );
    }
}

#[lamellar::main] // launches the requested PEs (via prterun/srun) for you, see "Running Lamellar Applications" below; you still build the world yourself
fn main(){
    let mut world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let am = HelloWorld { my_pe: my_pe };
    for pe in 0..num_pes{
        world.exec_am_pe(pe,am.clone()).spawn(); // explicitly launch on each PE
    }
    world.wait_all(); // wait for all active messages to finish
    world.barrier();  // synchronize with other PEs
    let request = world.exec_am_all(am.clone()); //also possible to execute on every PE with a single call
    request.block(); //both exec_am_all and exec_am_pe return futures that can be used to wait for completion and access any returned result
}
```

# Creating, initializing, and iterating through a distributed array
Please refer to the [LamellarArray](https://docs.rs/lamellar/latest/lamellar/array) documentation for more details and examples
```
use lamellar::array::prelude::*;

#[lamellar::main]
fn main(){
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let block_array = AtomicArray::<usize>::new(&world, 1000, Distribution::Block).block(); //we also support Cyclic distribution.
    block_array.dist_iter_mut().enumerate().for_each(move |(i,elem)| elem.store(i) ).block(); //simultaneosuly initialize array accross all pes, each pe only updates its local data
    block_array.barrier();
    if my_pe == 0{
        for (i,elem) in block_array.onesided_iter().into_iter().enumerate(){ //iterate through entire array on pe 0 (automatically transfering remote data)
            println!("i: {} = {})",i,elem);
        }
    }
}
```

# Utilizing a Darc within an active message
Please refer to the [Darc](https://docs.rs/lamellar/latest/lamellar/darc) documentation for more details and examples
```
use lamellar::active_messaging::prelude::*;
use std::sync::atomic::{AtomicUsize,Ordering};

#[AmData(Debug, Clone)] // `AmData` is a macro used in place of `derive` 
struct DarcAm { //the "input data" we are sending with our active message
    cnt: Darc<AtomicUsize>, // count how many times each PE executes an active message
}

#[lamellar::am] // at a highlevel registers this LamellarAM implemenatation with the runtime for remote execution
impl LamellarAM for DarcAm {
    async fn exec(&self) {
        self.cnt.fetch_add(1,Ordering::SeqCst);
    }
}

#[lamellar::main]
fn main(){
    let mut world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let cnt = Darc::new(&world, AtomicUsize::new(0)).block().expect("calling pe is in the world");
    for pe in 0..num_pes{
        world.exec_am_pe(pe,DarcAm{cnt: cnt.clone()}).spawn(); // explicitly launch on each PE
    }
    world.exec_am_all(DarcAm{cnt: cnt.clone()}).spawn(); //also possible to execute on every PE with a single call
    cnt.fetch_add(1,Ordering::SeqCst); //this is valid as well!
    world.wait_all(); // wait for all active messages to finish
    world.barrier();  // synchronize with other PEs
    assert_eq!(cnt.load(Ordering::SeqCst),num_pes*2 + 1);
}
```

# Environment Variables

Please see [env_var.rs] for a description of available environment variables.

Commonly used variables include:
 - `LAMELLAR_THREADS` - The number of threads used within a lamellar PE, counting the main thread (so `4` is the main thread plus 3 workers), defaults to [std::thread::available_parallelism] if available or else 4. With `1` there is no worker thread: active messages sent to the PE run only while its main thread is inside a blocking call (`block()`, `block_on`, `wait_all`, `barrier`, ...), so a PE busy computing does not serve other PEs until it blocks.
 - `LAMELLAR_BACKEND` - the backend used during execution. Note that if a backend is explicitly set in the world builder, this variable is ignored.
     - possible values
         - `local` -- default
         - `shmem` -- single node; zero-copy mailbox over a universal-address shared heap
         - `shmem-dist-emu` -- single node; the command-queue active message path of the network backends
         - `rofi_c`  -- only available with the `enable-rofi-c` (or related `enable-rofi-*`) feature
         - `libfabric`, `libfabric-basic`, `libfabric-safe-basic` -- only available with the corresponding `enable-libfabric*` feature; `libfabric-basic` and `libfabric-safe-basic` are deprecated (removed in 0.10, use `libfabric`)
         - `ucx`, `ucx-basic` -- only available with the corresponding `enable-ucx*` feature
 - `LAMELLAR_EXECUTOR` - the executor used during execution. Note that if a executor is explicitly set in the world builder, this variable is ignored.
     - possible values
         - `lamellar` -- default, work stealing backend
         - `smol` -- alternative backend built on the smol `async-executor` (the deprecated name `async_std` is still accepted)
         - `tokio` -- deprecated (removed in 0.10 unless a user needs it); only available with the `tokio-executor` feature, in which case it is the default executor (with a warning). From a tokio application, use the default `lamellar` executor: `.await` Lamellar handles from tokio tasks and make blocking calls (`block_on`, `.block()`) from `spawn_blocking`
 - `FI_PROVIDER` (libfabric's own variable) - the `libfabric*` and `rofi_c` backends need libfabric's `off_coll` provider, which `ofi_rxm` opens for collectives. An include list without it (e.g. `FI_PROVIDER=verbs`) makes start-up fail (`fi_cq_open` returns -38); use `FI_PROVIDER="verbs,off_coll"` or an exclude list such as `FI_PROVIDER="^psm3"`. Lamellar prints a warning at start-up when the value filters `off_coll` out.

Repository Organization 
-----------------------

Generally the 'master' branch corresponds to the latest stable release at [https://crates.io/crates/lamellar] and [https://docs.rs/lamellar/latest/lamellar/].
The 'dev' branch will contain the most recent 'working' features, where working means all the examples compile and execute properly (but the documentation may not yet be up-to-date).
All other branches are active feature branches and may or may not be in a working state.

NEWS
----
* December 2026: Beta release -- v0.9.2 "Stability and Performance" (with `lamellar-openshmem` 0.2.2, `lamellar-solvers` 0.1.0 and `lamellar-lseda` 0.1.0)
* December 2026: Patch beta release -- v0.9.1 (with `lamellar-openshmem` 0.2.1)
* December 2026: Beta release -- v0.9.0: OpenSHMEM on Lamellar (`lamellar-openshmem`), new optimized lamellae, `NetworkAtomicArray`
* December 2026: Beta release candidate -- v0.9.0-rc.1
* July 2026: Alpha release -- v0.8.0
* November 2024: Alpha release -- v0.7.1
* November 2023: Alpha release -- v0.6.1
* February 2023: Alpha release -- v0.6
* January 2023: Alpha release -- v0.5
* March 2022: Alpha release -- v0.4
* April 2021: Alpha release -- v0.3
* September 2020: Add support for "local" lamellae, prep for crates.io release -- v0.2.1
* July 2020: Second alpha release -- v0.2
* Feb 2020: First alpha release -- v0.1

BUILD REQUIREMENTS
------------------


* Crates listed in Cargo.toml


Optional:
Lamellar requires the following dependencies if wanting to run in a distributed HPC environment:
the rofi lamellae is enabled by adding "enable-rofi-c" to features either in cargo.toml or the command line when building. i.e. cargo build --features enable-rofi-c
Rofi can either be built from source and then setting the ROFI_DIR environment variable to the Rofi install directory, or by letting the rofi-sys crate build it automatically. Similarly, the `enable-ucx`/`enable-libfabric*` features enable the UCX/libfabric backends, each with their own `-sys` crate that can build its dependency automatically.

* [libfabric](https://github.com/ofiwg/libfabric) 
* [UCX](https://github.com/openucx/ucx)
* [ROFI](https://github.com/pnnl/lamellar/tree/master/communication_frameworks/rofi)
* [rofi-sys](https://github.com/pnnl/lamellar/tree/master/communication_frameworks/rofi-sys) -- available in [crates.io](https://crates.io/crates/rofisys)


At the time of release, Lamellar has been tested with the following external packages:

| **GCC** | **CLANG** | **ROFI**  | **OFI**       | **IB VERBS**  | **MPI**       | **SLURM** |
|--------:|----------:|----------:|--------------:|--------------:|--------------:|----------:|
| 7.1.0   | 8.0.1     | 0.1.0     | 1.20          | 1.13          | mvapich2/2.3a | 17.02.7   |


BUILDING PACKAGE
----------------
In the following, assume a root directory ${ROOT}

0. download Lamellar to ${ROOT}/lamellar (the runtime crate lives in ${ROOT}/lamellar/lamellar-runtime)

 `cd ${ROOT} && git clone https://github.com/pnnl/lamellar`

1. Select Lamellae to use:
    * In Cargo.toml add "enable-rofi-c" (or "enable-ucx", "enable-libfabric") feature if wanting to use a distributed backend (or pass --features enable-rofi-c to your cargo build command), otherwise only support for local and shmem backends will be built.

2. Compile Lamellar lib and test executable (feature flags can be passed to command line instead of specifying in cargo.toml)

`cargo build (--release) (--features enable-rofi-c)`

    executables located at ./target/debug(release)/test

3. Compile Examples

`cargo build --examples (--release) (--features enable-rofi-c) `

    executables located at ./target/debug(release)/examples/

Note: we do an explicit build instead of `cargo run --examples` as they are intended to run in a distriubted envrionment (see TEST section below.)

HISTORY
-------
- version 0.9.2, "Stability and Performance" (see the CHANGELOG for the full list)
  - default backend order: when several backends are compiled in and `LAMELLAR_BACKEND` is unset, `ucx` is now picked first (before, `libfabric` and `rofi_c` came ahead of it), since it is the recommended backend on InfiniBand (it performed best on most fine-grained operations and collectives in our scale tests); and the deprecated `libfabric-basic` and `libfabric-safe-basic` are now picked last, only when no other network backend is compiled in (before, they came ahead of `ucx` and `ucx-basic`). The order is `ucx`, `libfabric`, `rofi_c`, `ucx-basic`, `libfabric-basic`, `libfabric-safe-basic`, else `local`. This changes the backend only for builds with `enable-ucx` and `enable-libfabric` or `enable-rofi-c` both compiled in; `LAMELLAR_BACKEND=libfabric` (or `rofi_c`) restores the old choice. Builds with one network backend (CXI/Slingshot builds normally have no `enable-ucx`), or with `LAMELLAR_BACKEND` set, are unchanged
  - deprecated, to be removed in 0.10: the `libfabric-basic` and `libfabric-safe-basic` lamellae (`Backend::LibfabricBasic`, `Backend::LibfabricSafeBasic`, features `enable-libfabric-basic` / `enable-libfabric-safe-basic`; the 0.8 `libfabric-sys` and `libfabric` backends), which are slower than `libfabric` on every measured workload. Use `libfabric` instead. They still work as before; selecting one prints a one-time `[LAMELLAR WARNING]`
  - faster `AtomicArray` single-element operations: a remote value-returning operation gets its result in the reply to its active message (2-3x lower latency, e.g. a `fetch_add` to a PE on another node about 36 µs instead of 79 µs with `ucx`), and an operation on an element of this PE or of a PE on the same node runs directly with a CPU atomic (about 0.5 µs instead of 55-65 µs). Coherence with the owner's local accesses is kept and no network atomics are used; `LAMELLAR_ATOMIC_ARRAY_DIRECT=off` turns the direct path off. A division or remainder by zero on such an element now panics on the calling thread
  - documentation: when to use `NetworkAtomicArray` instead of `AtomicArray`. Since 0.9.0 an `AtomicArray` performs every operation on a remote element as an active message on the owner PE (coherent with the owner's local accesses on every backend), where 0.8 used network atomics when the backend had them; a blocking remote `fetch_add` on an `AtomicArray<u64>` to a PE on another node takes about 36 µs with `ucx` on InfiniBand (50-85 µs before this release) against about 5 µs on a `NetworkAtomicArray<u64>`. Codes dominated by single-element remote atomics on integer counters or flags should use `NetworkAtomicArray` (same operation API), subject to its restrictions (integer types only; on `ucx` no 8- or 16-bit atomics; local, `local_data()` and batched updates also go through the device where it is the atomic domain). See "Choosing between AtomicArray and NetworkAtomicArray" in the `array` module docs
  - new start-up warning (once per node, `LAMELLAR_LAYOUT_WARNING=0` turns it off): a launcher bound a PE to cores that another PE of the node shares, or to fewer cores than its threads, as a plain `prterun --np N --host ...` or `prterun --map-by ppr:N:node` without `--bind-to` does. Lamellar keeps a launcher's binding, so the threads compete (barriers and gets 4-1000x slower in our tests); the warning names the cores and suggests `--bind-to none` or `--map-by ppr:N:node:PE=<threads> --bind-to core`, and replaces the threads-above-share warning when it applies. Guide text on process binding and SMT in "Choosing the launcher"
- version 0.9.1
  - external memory registrations (`try_register_external_shared_mem_region`, used by `lamellar-openshmem` with `SHMEM_SYMMETRIC_VA`) now take part in the runtime collectives on the `ucx`, `ucx-basic`, `libfabric`, `libfabric-basic` and `libfabric-safe-basic` lamellae; before, a reduction, broadcast or all-gather on such a region panicked with "UCC team not initialized" / "No multicast group"
- version 0.9.0
  - **OpenSHMEM on Lamellar:** new crates `lamellar-openshmem` (most of the OpenSHMEM 1.4 C API on the Lamellar runtime: unmodified C/C++ programs run on the UCX, libfabric and shared-memory backends, including programs that use global and static data as remote targets) and `lamellar-openshmem-tools` (compiler wrappers, the `oshrun` launcher and the `lamellar-openshmem-install` installer). The runtime gained registration of external memory (`try_register_external_shared_mem_region`) for it, and the collectives and atomics it maps onto
  - breaking changes since 0.8: lamellae (backend) and cargo feature names renamed (see the last item), `LamellarWorld::MB_sent` removed, the `Local*Ops` traits are no longer public, `ExecutorType::AsyncStd` is now `ExecutorType::Smol`, `AtomicArray::NetworkAtomicArray` is no longer an enum variant, the `libfabric-async` backend is removed, `LAMELLAR_DISABLE_ON_NODE_SHMEM` is replaced by `LAMELLAR_ON_NODE_SHM_BACKING=off`, `lamellar::serialize` and its relatives use `postcard` instead of `bincode`, edition 2024 with a minimum Rust version of 1.95
  - new optimized lamellae: `ucx` (per-endpoint remote-completion tracking, several UCX workers per PE), `libfabric` and the single-node `shmem`; the former `ucx`, `libfabric`/`libfabric-sys` and `shmem` backends remain as `ucx-basic`, `libfabric-safe-basic`, `libfabric-basic` and `shmem-dist-emu`
  - `NetworkAtomicArray` is now its own array type (in 0.8 it was a variant of `AtomicArray`): atomic operations applied by the network device (or by the provider in software) with a per-backend description of which operations are native, emulated, or unsupported (`print_network_atomic_avail`)
  - array collectives (`all_reduce`, `broadcast`, `alltoall`, `gather`, `scatter`, ...) on all backends, and `sum_fast` / `prod_fast` for floating point reductions that may reassociate 
  - CPU placement: the cores of a node are split evenly between its PEs, starting at the NUMA domain of the network adapter (`LAMELLAR_NIC_NEAR`, default `rotate`); launchers start PEs unbound and block-mapped. The runtime binds the whole process (the PMIx, UCX and libfabric helper threads too) to its PE's share before the network backend starts, so start-up memory is allocated on the PE's own NUMA node
  - `LamellarWorldBuilder` gained `with_heap_size`, `with_blocking_call_warning` and `with_shmem_external`; the environment variables follow one boolean and one size rule (`4G`, `512M`, ...)
  - a panic on any PE now ends the whole job promptly (exit status 101, `LAMELLAR_PANIC_ABORT=0` to turn it off) instead of leaving the other PEs waiting; `srun` launches pass `--kill-on-bad-exit=1`
  - the async_std executor was migrated to smol
  - fixes for hangs and lost updates: collectives on `shmem` and `rofi_c` and the remote-completion wait of `ucx` keep serving messages under the single-thread executor, and blocking small writes and atomics on `libfabric` now wait until the target has applied them
  - the atomic local-data accessors (`at`, `get_mut`, `len`, `iter`, `sub_data`, `as_slice`) are documented
  - the vendored PMIx is built without zlib and ships its help files
  - backend and feature names, 0.8 -> 0.9 (the `LAMELLAR_BACKEND` value and the `enable-<name>` feature are the same name): the 0.8 backends `ucx`, `libfabric`, `libfabric-sys` and `shmem` are now `ucx-basic`, `libfabric-safe-basic`, `libfabric-basic` and `shmem-dist-emu`, and `libfabric-async` is removed; `rofi_c` and `local` are unchanged. The names `ucx`, `libfabric` and `shmem` now belong to the new optimized backends, so selecting them by name gives a different backend than in 0.8
- version 0.8.0
  - new UCX lamellae backend (`enable-ucx`, now `enable-ucx-basic`), including sub-team allocation, on-node fastpath, and UCC-based network-accelerated collectives
  - new libfabric lamellae backends (standard/`-sys`/`-async` variants) with network-accelerated collectives (allreduce, gather, scatter, alltoall, broadcast)
  - ROFI backend refactored into a `rofi_c` design with improved lifecycle/drop handling and atomic-op fixes
  - new `shmem`/`local` backends with PMI-based PE discovery and their own collective implementations
  - new `lamellar_main` launcher crate/macro for automated distributed session launch (srun/mpirun-style), with vendored PMIx/PRRTE
  - opt-in runtime statistics (`enable-stats`) and profiling (`enable-prof`) features, gating counters behind them to reduce overhead when disabled
  - network-accelerated atomics and `compare_exchange` support across all backends
  - blocking/async comm APIs unified through a shared `Scheduler`
  - reduced costly `Darc`/`Arc` clones in array iteration and request metadata paths for better hot-path performance
  - various optimizations and fixes
- version 0.7.0
  - add support for integration with various async executor backends including tokio and smol
  - 'handle' based api, allowing for 'spawn()'ing, 'block()'ing, and 'await'ing remote operations.
  - conversion from `Pin<Box<dyn Future>>` to concrete types for most remote operations.
  - improved execution time warning framework for potential deadlock, unexecuted remote operations, blocking calls in async code, etc.
    - can be completely disabled
    - can panic instead of print warning
  - various optimizations and bug fixes
- version 0.6.1
  - Clean up apis for lock based data structures
  - N-way dissemination barrier
  - Fixes for AM visibility issues
  - Better error messages
  - Update Rofi lamellae to utilize rofi v0.3
  - Various fixes for Darcs
- version 0.6
  - LamellarArrays
    - additional iterator methods
      - count
      - sum
      - reduce
    - additional element-wise operations
      - remainder
      - xor
      - shl, shr
    - Backend operation batching improvements
    - variable sized array indices
    - initial implementation of GlobalLockArray
    - 'ArrayOps' trait for enabling user defined element types
  - AM Groups - Runtime provided aggregation of AMs
    - Generic 'AmGroup'
    - 'TypedAmGroup'
        - 'static' group members
  - Miscellaneous
    - added LAMELLLAR_DEADLOCK_TIMEOUT to help with stalled applications
    - better error handling and exiting on panic and critical failure detection
    - backend threading improvements
    - LamellarEnv trait for accessing various info about the current lamellar envrionment
    - additional examples
    - updated documentation
- version 0.5
  - Vastly improved documentation (i.e. it exists now ;))
  - 'Asyncified' the API - most remote operations now return Futures
  - LamellarArrays
    - Additional OneSidedIterators, LocalIterators, DistributedIterators
    - Additional element-wise operations
    - For Each "schedulers"
    - Backend optimizations
  - AM task groups
  - AM backend updates
  - Hooks for tracing
- version 0.4
  - Distributed Arcs (Darcs: distributed atomically reference counted objects)
  - LamellarArrays
    - UnsafeArray, AtomicArray, LocalLockArray, ReadOnlyArray, LocalOnlyArray
    - Distributed Iteration
    - Local Iteration
  - SHMEM backend
  - dynamic internal RDMA memory pools 
- version 0.3.0
  - recursive active messages
  - subteam support
  - support for custom team architectures (Examples/team_examples/custom_team_arch.rs)
  - initial support of LamellarArray (Am based collectives on distributed arrays)
  - integration with Rofi 0.2
  - revamped examples
- version 0.2.2:
  - Provide examples in readme
- version 0.2.1:
  - Provide the local lamellae as the default lamellae
  - feature guard rofi lamellae so that lamellar can build on systems without libfabrics and ROFI
  - added an example proxy app for doing a distributed DFT
- version 0.2:
  - New user facing API
  - Registered Active Messages (enabling stable rust)
  - Remote Closures feature guarded for use with nightly rust
  - redesigned internal lamellae organization
  - initial support for world and teams (sub groups of PE)
- version 0.1:
  - Basic init/finit functionalities
  - Remote Closure Execution
  - Basic memory management (heap and data section)
  - Basic Remote Memory Region Support (put/get)
  - ROFI Lamellae (Remote Closure Execution, Remote Memory Regions)
  - Sockets Lamellae (Remote Closure Execution, limited support for Remote Memory Regions)
  - simple examples
  
NOTES
-----

STATUS
------
Lamellar is still under development, thus not all intended features are yet
implemented.

CONTACTS
--------

Current Team Members

Mark Raugas           - mark.raugas@pnnl.gov  
Erdal Mutlu           - erdal.mutlu@pnnl.gov  
Joseph Cottam         - joseph.cottam@pnnl.gov  
Greg Roek             - gregory.roek@pnnl.gov  

Past Team Members

Ryan Friese  
Roberto Gioiosa  
Polykarpos Thomadakis  

## License

This project is licensed under the BSD License - see the [LICENSE](LICENSE) file for details.

## Acknowledgments

This work was supported by the High Performance Data Analytics (HPDA) Program at Pacific Northwest National Laboratory (PNNL),
a multi-program DOE laboratory operated by Battelle.
