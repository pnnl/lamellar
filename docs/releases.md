---
title: Releases
nav_order: 8
---

# Releases

Release notes for every version are on
[GitHub Releases](https://github.com/pnnl/lamellar/releases). Each crate keeps a changelog:

- [`lamellar` (runtime) CHANGELOG](https://github.com/pnnl/lamellar/blob/master/lamellar-runtime/CHANGELOG.md)
- [`lamellar-solvers` CHANGELOG](https://github.com/pnnl/lamellar/blob/master/lamellar-solvers/CHANGELOG.md)
- [`lamellar-pde` CHANGELOG](https://github.com/pnnl/lamellar/blob/master/lamellar-pde/CHANGELOG.md)

The latest published release of `lamellar` is {{ site.lamellar_version }}
([crates.io](https://crates.io/crates/lamellar), [docs.rs](https://docs.rs/lamellar)).

## 0.9.2 — Stability and Performance

Tag: [`runtime/v0.9.2`](https://github.com/pnnl/lamellar/releases/tag/runtime/v0.9.2), released 2026-12-24 with
`lamellar-openshmem` 0.2.2 and `lamellar-openshmem-tools` 0.2.2, and the first, experimental releases of
`lamellar-solvers` 0.1.0 and `lamellar-lseda` 0.1.0.

A stability and performance release, mostly for the network backends. It removes or changes no public API (a few
items are deprecated), so a correct 0.9 program compiles and behaves as before. The minimum Rust version is now 1.100.

- **Stability.** Hangs, crashes and silent wrong results found under load and at scale on the UCX, libfabric and ROFI
  backends are fixed: start-up and teardown deadlocks, use-after-free of in-flight operands, stale messages under
  relaxed PCIe ordering, waits that never finished, and memory leaks. Where the runtime cannot continue, it now stops
  with a clear error.
- **Performance.** Single-element `AtomicArray` operations are 2-3x faster to other nodes and about 100x faster on the
  node. On libfabric, broadcast and 8-byte all-gathers are 11-12x faster at 512 PEs and about
  4x faster at 32 PEs, and large all-reduces are 2-4x faster; their cost still grows with the PE count. Idle worker threads park after a bounded spin.
- **Backends.** UCX is picked first when several network backends are compiled in. The `libfabric-basic` and
  `libfabric-safe-basic` backends are deprecated and will be removed in 0.10. `lamellar-libfabric-sys` and
  `lamellar-libfabric` move to 0.2 (the bundled libfabric 2.8.0).
- **New crates.** `lamellar-solvers` (distributed Krylov, eigen and linear solvers, time integrators and exact linear algebra mod p) and `lamellar-lseda` (large-scale
  exploratory data analysis) are published as experimental previews; their APIs may change in 0.2. `lamellar-pde`
  ships in the repository only.

See the runtime CHANGELOG for the full list and the known issues.

## 0.9.1

Tag: [`runtime/v0.9.1`](https://github.com/pnnl/lamellar/releases/tag/runtime/v0.9.1), released with
`lamellar-openshmem` 0.2.1. See the runtime CHANGELOG for details.

## Earlier releases

See the [runtime CHANGELOG](https://github.com/pnnl/lamellar/blob/master/lamellar-runtime/CHANGELOG.md) and
the [tags](https://github.com/pnnl/lamellar/tags) on GitHub. Breaking API changes are planned for 0.10.
