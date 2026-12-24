---
title: Packages
nav_order: 5
has_children: true
---

# Packages built on Lamellar

These crates live in the Lamellar repository as separate Cargo workspaces. They depend on the published
`lamellar` API and never select a backend or launcher themselves: the application does, through Lamellar's
Cargo features.

| Crate | What it provides |
|---|---|
| [lamellar-solvers](solvers.md) | Distributed Krylov time evolution and exact modular linear algebra, with shared halo, layout and checkpoint infrastructure |
| [lamellar-pde](pde.md) | Structured-grid PDE discretisations: grids, halos, stencils, geometric multigrid |
| [lamellar-lseda](lseda.md) | Large-scale exploratory data analysis: distributed UMAP and HDBSCAN on a kNN graph |

All three are **experimental** and start at version 0.1.0: their APIs may change in any release. Their API
documentation is on docs.rs once each crate is published on crates.io; until then, build it from a clone with
`cargo doc --open` in the crate's directory.

The runtime's other companion crates, such as
[`lamellar-openshmem`](https://github.com/pnnl/lamellar/tree/master/lamellar-openshmem) (OpenSHMEM 1.4 on Lamellar) and the
[benchmarks](https://github.com/pnnl/lamellar/tree/master/lamellar-benchmarks), are described in the repository.
