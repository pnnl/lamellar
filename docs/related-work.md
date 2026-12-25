---
title: Related work
nav_order: 7
---

# Related work
{: .no_toc }

Lamellar draws on a long line of work on partitioned global address space (PGAS) languages, asynchronous
many-task runtimes and HPC communication layers. This page places it among them; it is a map, not a
comparison.
{: .fs-5 .fw-300 }

1. TOC
{:toc}

---

## PGAS libraries and languages

- [**OpenSHMEM**](http://www.openshmem.org/): a standard C API for one-sided communication into a symmetric
  heap. Lamellar's memory regions and symmetric allocations follow the same model, and the
  `lamellar-openshmem` crate implements most of the OpenSHMEM 1.4 C API on the Lamellar runtime.
- [**UPC++**](https://upcxx.lbl.gov/): a C++ PGAS library with global pointers, remote procedure calls and
  futures. Lamellar's active messages and asynchronous handles play similar roles in Rust.
- [**Chapel**](https://chapel-lang.org/): a parallel programming language with built-in locales, distributed
  arrays and data-parallel loops. LamellarArrays provide distributed arrays and iterators as a library rather
  than as language features.

## Asynchronous many-task runtimes

- [**Charm++**](https://charmplusplus.org/): message-driven migratable objects (chares) scheduled by the
  runtime.
- [**HPX**](https://hpx.stellar-group.org/): a C++ runtime with an active global address space, futures and
  remote actions.
- [**Legion**](https://legion.stanford.edu/): a data-centric task-based programming system with logical
  regions and dependence analysis by the runtime.

Lamellar shares the idea of shipping work to data with active messages, and uses Rust's `async`/`await` for
its tasks.

## Message passing

- [**MPI**](https://www.mpi-forum.org/), including its one-sided (RMA) interface. MPI remains the most common
  way to program distributed-memory HPC systems. Lamellar's network backends bootstrap from the same process
  managers that MPI implementations use (PMIx, PMI-2), so Lamellar jobs start with familiar launchers.

## Communication layers

Lamellar's backends are built on these layers rather than replacing them:

- [**UCX**](https://openucx.org/) and [**UCC**](https://github.com/openucx/ucc): the communication framework
  behind the `ucx` backend, and its collective library.
- [**libfabric**](https://ofiwg.github.io/libfabric/) (OpenFabrics Interfaces): the fabric interface behind
  the `libfabric` and legacy `rofi_c` backends.
- [**PMIx**](https://pmix.github.io/) and [**PRRTE**](https://github.com/openpmix/prrte): process management
  and the default self-launcher.
  
[**GASNet-EX**](https://gasnet.lbl.gov/): is the communication layer under UPC++, Chapel and others; a point of
  reference for the services a PGAS runtime needs from the network.

## Rust in HPC

- [**rsmpi**](https://github.com/rsmpi/rsmpi): Rust bindings to MPI.
- [**Rayon**](https://github.com/rayon-rs/rayon): shared-memory data parallelism in Rust; Lamellar's
  companion crates use it for on-node kernels.
- Y. Kumar, M. Beebe, B. Williams, Y. Chen, W. Poole, S. Poole. *OpenSHMEM and Rust: Towards PGAS in
  Memory-Safe Environments.* IPDPS Workshops (IPDPSW) 2026, pp. 260–269.
  [doi:10.1109/IPDPSW71298.2026.00040](https://doi.org/10.1109/IPDPSW71298.2026.00040)

For Lamellar's own design, see the [SC24 workshop paper](papers/index.md).
