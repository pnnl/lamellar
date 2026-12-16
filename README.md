Lamellar - Rust HPC runtime
=================================================

Lamellar is an asynchronous tasking runtime for HPC systems developed in RUST  
(Crates.io: https://crates.io/crates/lamellar)  
(Repository: https://github.com/pnnl/lamellar)  

SUMMARY
-------

Lamellar is an investigation of the applicability of the Rust systems programming language for HPC as an alternative to C and C++, with a focus on PGAS approaches.

Lamellar provides several different communication patterns to distributed applications. 
First, Lamellar allows for sending and executing active messages on remote nodes in a distributed environments. 
The runtime supports two forms of active messages:
The first method works with Stable rust and requires the user the register the active message by implementing a runtime exported trait (LamellarAM) and calling a procedural macro (\#[lamellar::am]) on the implementation.
The second method only works on nightly, but allows users to write serializable closures that are transfered and exectued by the runtime without registration 
It also exposes the concept of remote memory regions, i.e. allocations of memory that can read/written into by remote nodes.

This repository holds the Lamellar runtime and the crates built around it: the network transport bindings, the launcher and process-management crates, an OpenSHMEM implementation on top of the runtime, benchmarks and tutorials.

Latest releases on crates.io: `lamellar` 0.9.1 (see the [release notes](https://github.com/pnnl/lamellar/releases)), `lamellar-openshmem` 0.2.1 and `lamellar-openshmem-tools` 0.2.1.

The runtime, supporting crates, and benchmark workspace use **edition 2024**. `lamellar` needs **Rust 1.100 or
newer** (1.95 up to 0.9.1) (the supporting crates declare their own, lower, minimums). The checkout pins Rust **1.100.0** for
development through `rust-toolchain.toml`; rustup selects it automatically. The standalone tutorial
crates retain their existing editions and pinned Lamellar revisions for now.

For native build prerequisites and backend-specific system dependencies, see
[Native dependencies](NATIVE_DEPENDENCIES.md).

New to Rust/Cargo? To build and run the examples from a clone (no `Cargo.toml`
editing needed, optionally against a system library, e.g. libfabric via `OFI_DIR`), see
[Building from a clone](lamellar-runtime/README.md#building-from-a-clone-new-to-rust-start-here).

Runtime
-------
The `lamellar-runtime/` crate (see [lamellar-runtime/README.md](https://github.com/pnnl/lamellar/blob/master/lamellar-runtime/README.md)) implements the core asynchronous tasking runtime, the distributed arrays and Darcs interfaces (including `NetworkAtomicArray`), and the Lamellae backends: `local`, the single-node `shmem` and `shmem-dist-emu`, and the network backends `ucx`, `ucx-basic`, `libfabric`, `libfabric-basic`, `libfabric-safe-basic` and `rofi_c` (`libfabric-basic` and `libfabric-safe-basic` are deprecated since 0.9.2 and will be removed in 0.10; use `libfabric`). Its README documents the API, executors, how to choose a backend with features or `LAMELLAR_BACKEND`, and how programs are launched (`prterun` or `srun`). The proc-macro and helper crates the runtime depends on sit next to it: `impl/` (`lamellar-impl`), `lamellar_main/` and `lamellar_main_impl/` (`#[lamellar::main]`, `#[lamellar::test]`) and `lamellar-prof/`.

OpenSHMEM
---------
`lamellar-openshmem/` ([README](lamellar-openshmem/README.md)) implements most of the OpenSHMEM 1.4 C API on top of the Lamellar runtime, so unmodified C and C++ OpenSHMEM programs run on Lamellar's UCX, libfabric and shared-memory backends. `lamellar-openshmem/lamellar-openshmem-tools/` provides the `shmemcc` compiler wrappers, the `oshrun` launcher and the `lamellar-openshmem-install` installer (`cargo install lamellar-openshmem-tools`, then `lamellar-openshmem-install --features ucx`).

Communication frameworks
------------------------
Lamellae transport providers live under `communication_frameworks/`. Each subcrate wraps either UCX or OFI in a way that the runtime can consume without exposing C details directly.
#### UCX transport
- `lamellar-ucx-sys/` ([README](communication_frameworks/lamellar-ucx-sys/README.md)) builds the vendored UCX release (v1.20.0) or reuses an `UCX_DIR`, generates bindings via `bindgen`, and provides helpers for contiguous datatypes and UCS pointer handling.
- `lamellar-ucc-sys/` ([README](communication_frameworks/lamellar-ucc-sys/README.md)) binds UCC, which the UCX lamellae use for collectives.
- `lamellar-xpmem-sys/` ([README](communication_frameworks/lamellar-xpmem-sys/README.md)) binds XPMEM for the opt-in (`enable-xpmem`) on-node shared-memory path.

#### OFI transports
- `libfabric/` ([README](communication_frameworks/libfabric/README.md)) offers ergonomic Rust types, async executor bindings, and threading helpers over the low-level OFI interface, while gating how the underlying `libfabric-sys` stack is built.
- `libfabric-sys/` ([README](communication_frameworks/libfabric-sys/README.md)) invokes `libfabric-src`, wraps inline functions, and emits `bindgen` bindings for every OFI symbol so downstream crates can link against `libfabric` transparently.
- `libfabric-src/` ([README](communication_frameworks/libfabric-src/README.md)) copies the vendored `libfabric` tree into `OUT_DIR`, runs Autotools to build shared or static artifacts (honoring `OFI_DIR` if set), and exposes the include/lib directories.

#### ROFI transport
- `rofi/` ([README](communication_frameworks/rofi/README.md)) is the ROFI C library (libfabric-based) with autotools-driven configure scripts, RDMA PUT/GET APIs, and provider selection for verbs/tcp. It is the source of truth for the C code that `rofi-sys/rofi/` vendors.
- `rofi-sys/` ([README](communication_frameworks/rofi-sys/README.md)) binds the ROFI C library via `bindgen`, honors `OFI_DIR`/`ROFI_DIR`, and exposes the necessary symbols for the runtime’s `rofi` Lamellae.

Benchmarks & utilities
----------------------
`lamellar-benchmarks/` ([README](lamellar-benchmarks/README.md)) aggregates multiple benchmark suites and helper crates that exercise Lamellar’s distributed and Lamellae-specific features. Each subdirectory has its own README describing the benchmark, build requirements, and how to run it on multi-node systems.

- `primitives/` ([README](lamellar-benchmarks/primitives/README.md)) is an instruction-count benchmark suite (IAI) for the runtime's building blocks.
- `benchmark_record/` ([README](lamellar-benchmarks/bale/benchmark_record/README.md)) records runtime/build metadata, writes JSON lines, and prints structured summaries so benchmarks can capture context-sensitive outputs.
- `histo/` ([README](lamellar-benchmarks/bale/histo/README.md)) ports the Histo benchmark (DMA, buffered, safe/unsafe variants) to Lamellar, stressing remote memory updates and active messages.
- `index_gather/` ([README](lamellar-benchmarks/bale/index_gather/README.md)) implements the Index Gather benchmark with atomic arrays, buffered variants, and read-only modes derived from Bale.
- `randperm/` ([README](lamellar-benchmarks/bale/randperm/README.md)) runs the Randperm benchmark to exercise asynchronous initialization and permutation kernels on Lamellae.
- `triangle_count/` ([README](lamellar-benchmarks/bale/triangle_count/README.md)) runs buffered and unbuffered triangle-counting workloads on Graph500 inputs with active-message and ROFI window variants.

Process management
------------------
`process_management/` ([README](process_management/README.md)) gathers the PMI/PMIx/PRRTE bindings that Lamellar uses to integrate with MPI-style launchers.

- `hpc_launch/` ([README](process_management/hpc_launch/README.md)) provides `#[hpc_launch::main]` and `#[hpc_launch::test]`, attribute macros that turn an ordinary `main` into a self-launching multi-process binary under `prterun` or `srun`. It does not depend on the Lamellar runtime. `hpc_launch_impl/` and `hpc_launch_codegen/` are its proc-macro front end and token generator (not meant to be used directly).
- `pmi/` ([README](process_management/pmi/README.md)) chooses between PMI-1, PMI-2, and PMIx back ends via Cargo features and optionally builds the vendorized sources when system libraries are absent.
- `pmi-sys/` ([README](process_management/pmi-sys/README.md)), `pmi2-sys/` ([README](process_management/pmi2-sys/README.md)), and `pmix-sys/` ([README](process_management/pmix-sys/README.md)) contain the low-level `bindgen` bindings and describe their vendored/system build modes.
- `pmi-mpich-src/` ([README](process_management/pmi-mpich-src/README.md)) is the patched MPICH source tree used when the PMI crates build in vendored mode.
- `openpmix-src/` ([README](process_management/openpmix-src/README.md)) copies the OpenPMIx/Autotools sources into `OUT_DIR`, runs `autogen.pl`, and exposes the resulting include/lib/bin artifacts to `pmix-sys`.
- `prrte-sys/` ([README](process_management/prrte-sys/README.md)) and `prrte-src/` ([README](process_management/prrte-src/README.md)) bind PRRTE and optionally vendor PRRTE/libevent/hwloc/PMIx so the runtime can interoperate with PRRTE-based launches.

Tutorials
---------
`tutorials/` has standalone tutorial crates (`April_2025`, `July_2026`, `Sept_2026`) with their own `Cargo.toml` and pinned Lamellar versions.

STATUS
------
Lamellar is still under development, thus not all intended features are yet
implemented.

CONTACTS
--------

Current Team Members

Ryan Friese           - ryan.friese@pnnl.gov  
Erdal Mutlu           - erdal.mutlu@pnnl.gov  
Joseph Cottam         - joseph.cottam@pnnl.gov
Greg Roek             - gregory.roek@pnnl.gov
Mark Raugas           - mark.raugas@pnnl.gov  

Past Team Members

Roberto Gioiosa       - roberto.gioiosa@pnnl.gov
Polykarpos Thomadakis - polykarpos.thomadakis@pnnl.gov

## License

This project is licensed under the BSD License - see the [LICENSE](LICENSE) file for details.

## Acknowledgments

This work was supported by the High Performance Data Analytics (HPDA) Program at Pacific Northwest National Laboratory (PNNL),
a multi-program DOE laboratory operated by Battelle.
