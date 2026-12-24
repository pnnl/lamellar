<div align="center">

# Lamellar

**An asynchronous tasking and PGAS runtime for HPC, written in Rust**

[![crates.io](https://img.shields.io/crates/v/lamellar.svg)](https://crates.io/crates/lamellar)
[![docs.rs](https://img.shields.io/docsrs/lamellar)](https://docs.rs/lamellar)
[![License: BSD](https://img.shields.io/badge/license-BSD-blue.svg)](LICENSE)
[![MSRV 1.100](https://img.shields.io/badge/rustc-1.100%2B-orange.svg)](rust-toolchain.toml)

[Website](https://pnnl.github.io/lamellar/) ·
[Documentation](https://docs.rs/lamellar) ·
[Runtime guide](lamellar-runtime/README.md) ·
[Backends and performance](lamellar-runtime/docs/rofi-and-libfabric.md) ·
[Native dependencies](NATIVE_DEPENDENCIES.md) ·
[Releases](https://github.com/pnnl/lamellar/releases)

</div>

---

Lamellar explores Rust as an alternative to C and C++ for high-performance computing, with a focus on the
partitioned global address space (PGAS) model. A Lamellar program runs as a set of processing elements (PEs),
on one workstation or across many nodes of a cluster, and the same code runs unchanged on both.

## Highlights

- **Active messages.** Send Rust structs to remote PEs and run them there, asynchronously, with `#[lamellar::am]`.
- **Distributed arrays.** `AtomicArray`, `LocalLockArray`, `GlobalLockArray`, `NetworkAtomicArray` and
  `UnsafeArray`, with block or cyclic distribution, distributed and one-sided iterators, element-wise and
  batched operations, and collectives (`sum`, `all_reduce`, `broadcast`, `gather`, ...).
- **Darcs.** Distributed, reference-counted pointers that can be shared across PEs.
- **Remote memory regions.** One-sided `put` and `get` into memory other PEs can reach.
- **Several network backends.** UCX, libfabric and ROFI for clusters, and shared memory for one node, chosen
  with a Cargo feature and switchable at run time.
- **Self-launching binaries.** `#[lamellar::main]` lets a program start its own PEs under `prterun` or `srun`.
- **OpenSHMEM.** [`lamellar-openshmem`](lamellar-openshmem/README.md) runs unmodified C and C++ OpenSHMEM 1.4
  programs on Lamellar.

## Quick start

Add Lamellar to `Cargo.toml`:

```toml
[dependencies]
# Workstation or single node (local and shared-memory backends):
lamellar = "0.9.2"

# Cluster: add a network backend (see "Choosing a backend" below)
# lamellar = { version = "0.9.2", features = ["enable-ucx"] }
```

Write a program. This one sends a "hello" active message to every PE:

```rust
use lamellar::ActiveMessaging;

#[lamellar::AmData(Debug, Clone)]
struct Hello {
    from_pe: usize,
}

#[lamellar::am]
impl LamellarAM for Hello {
    async fn exec(self) {
        println!("Hello on PE {} of {}, from PE {}", lamellar::current_pe, lamellar::num_pes, self.from_pe);
    }
}

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    world.spawn_am_all(Hello { from_pe: world.my_pe() }).block();
}
```

And a distributed array:

```rust
use lamellar::array::prelude::*;

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let array = AtomicArray::<usize>::new(&world, 1000, Distribution::Block).block();
    // every PE initializes the part of the array it owns
    array.dist_iter_mut().enumerate().for_each(move |(i, elem)| elem.store(i)).block();
    array.barrier();
    if world.my_pe() == 0 {
        let total = array.sum().block();
        println!("sum = {total:?}");
    }
}
```

Build and run:

```sh
cargo build --release

# one node, 4 PEs, shared memory (launcher options go after `--`)
./target/release/my_app -- --pes 4 --lamellae shmem

# a cluster, inside a Slurm allocation (see the runtime guide for prterun and other launchers)
srun --mpi=pmi2 -N 2 --ntasks-per-node=4 ./target/release/my_app
```

More examples are in [`lamellar-runtime/examples`](lamellar-runtime/examples). To build and run them straight from
a clone, see [Building from a clone](lamellar-runtime/README.md#building-from-a-clone-new-to-rust-start-here).

## Choosing a backend

Enable one or more backends with Cargo features, and pick one at run time with `LAMELLAR_BACKEND=<name>` (or
`--lamellae <name>` with `#[lamellar::main]`). Without a choice, Lamellar picks the first available in the order
`ucx`, `libfabric`, `rofi_c`, `ucx-basic`, then `local`.

| Backend | Feature | Runs on | Status |
|---|---|---|---|
| `ucx` | `enable-ucx` | many nodes | **Recommended on InfiniBand.** Best on most fine-grained operations and collectives in our tests |
| `libfabric` | `enable-libfabric` | many nodes | Recommended over `rofi_c`; faster than `ucx` on unmanaged NIC atomics. CXI (Slingshot) not yet tested |
| `rofi_c` | `enable-rofi-c` | many nodes | Legacy backend on the C ROFI library, bug fixes only; has a CXI build (`rofi-cxi`) |
| `ucx-basic` | `enable-ucx-basic` | many nodes | Simpler reference UCX path, for debugging and comparison |
| `shmem` | always on | one node | Fastest single-node runs (separate processes, shared memory) |
| `shmem-dist-emu` | always on | one node | Emulates a distributed backend on one node |
| `local` | always on | one PE | Development |

`libfabric-basic` and `libfabric-safe-basic` are deprecated since 0.9.2 and will be removed in 0.10. Use
`libfabric` instead.

Measured comparisons (latency, atomics, collectives, 2 and 4 nodes) are in
[Performance: ucx, libfabric and rofi_c on InfiniBand](lamellar-runtime/docs/rofi-and-libfabric.md#performance-ucx-libfabric-and-rofi_c-on-infiniband).

### Tuning in brief

- **Worker threads.** `LAMELLAR_THREADS` sets the threads per PE, counting the PE's main thread. On our test
  nodes, 4 threads per PE did best. Keep PEs × threads at or below the node's physical cores. With
  `LAMELLAR_THREADS=1` there is no worker thread: active messages sent to a PE run only while its main thread
  is inside a blocking call (`block()`, `wait_all`, `barrier`, ...).
- **Process binding.** Let Lamellar place the PEs: when you start `prterun` yourself, pass `--bind-to none`
  (with `srun`, `--cpu-bind=none`); the built-in launchers already do. Otherwise give each PE as many cores as
  it has threads: `--map-by ppr:N:node:PE=<threads> --bind-to core`. A launcher's default binding can put
  several PEs, or all of a PE's threads, on one or a few cores: barriers and gets were 4-1000x slower in our
  tests. Lamellar warns at start-up when it sees such a binding.
- **SMT.** Lamellar counts logical CPUs. On machines with hyperthreads, count physical cores, not hardware
  threads, for `LAMELLAR_THREADS` and for `PE=<threads>`. On one SMT workstation, pinning to physical cores by
  hand gained 13%, and `PE=4` core binding 7%, over the launcher's default placement.

All environment variables are listed in the [runtime guide](lamellar-runtime/README.md#environment-variables).

## Requirements

- **Rust 1.100 or newer** (edition 2024). The repository pins 1.100.0 in `rust-toolchain.toml`, which rustup
  selects automatically. Releases build on stable Rust.
- **Native libraries.** The network backends build their own copies of UCX, libfabric, PMIx and PRRTE by
  default, or use a system install (`UCX_DIR`, `OFI_DIR`, ...). See [Native dependencies](NATIVE_DEPENDENCIES.md).
- **A launcher for clusters.** `prterun` (built in by default) or Slurm's `srun` (feature `srun-launcher`,
  which skips building PRRTE).

## Repository layout

| Directory | What it holds |
|---|---|
| [`lamellar-runtime/`](lamellar-runtime/README.md) | The `lamellar` crate: runtime, arrays, Darcs, active messages, and all backends. Also `impl/`, `lamellar_main/` and `lamellar-prof/` |
| [`lamellar-openshmem/`](lamellar-openshmem/README.md) | OpenSHMEM 1.4 on Lamellar, plus `lamellar-openshmem-tools` (`shmemcc`, `oshrun`, installer) |
| [`communication_frameworks/`](communication_frameworks) | Transport bindings: UCX, UCC and XPMEM (`lamellar-ucx-sys`, `lamellar-ucc-sys`, `lamellar-xpmem-sys`), libfabric (`libfabric`, `libfabric-sys`, `libfabric-src`), and ROFI (`rofi`, `rofi-sys`) |
| [`process_management/`](process_management/README.md) | PMI, PMI-2, PMIx and PRRTE bindings, and `hpc_launch`, the self-launch macros |
| [`lamellar-benchmarks/`](lamellar-benchmarks/README.md) | Benchmark suites: Bale kernels (histo, index_gather, randperm, triangle_count) and instruction-count primitives |
| [`tutorials/`](tutorials) | Standalone tutorial crates with pinned Lamellar versions |

## Status and releases

- **Current release:** `lamellar` 0.9.2, "Stability and Performance", on crates.io, plus `lamellar-openshmem` 0.2.2,
  `lamellar-openshmem-tools` 0.2.2, and the experimental `lamellar-solvers` 0.1.0 and `lamellar-lseda` 0.1.0. See the [release notes](https://github.com/pnnl/lamellar/releases).
- **Next:** 0.9.x patch releases with stability, correctness and performance fixes are developed on the
  `runtime/hardening-0.9` branch. Breaking API changes are planned for 0.10.
- Lamellar is research software under active development, and not every planned feature is implemented yet.

## Contributing

Issues and pull requests are welcome on [GitHub](https://github.com/pnnl/lamellar). Please describe the
backend, launcher and system you used when you report a problem.

## Citing Lamellar

If you use Lamellar in your research, please cite it using the metadata in [`CITATION.cff`](CITATION.cff)
(GitHub's "Cite this repository" button).

## PNNL Team Members

**Current:** Mark Raugas · Erdal Mutlu · Joseph Cottam · Greg Roek · Tim Stavenger

**Past:** Ryan Friese · Roberto Gioiosa · Polykarpos Thomadakis

Contact: mark.raugas@pnnl.gov

## License

BSD. See [LICENSE](LICENSE) and [DISCLAIMER](DISCLAIMER).

## Acknowledgments

This work was supported by the High Performance Data Analytics (HPDA) Program at Pacific Northwest National
Laboratory (PNNL), a multi-program DOE laboratory operated by Battelle.
