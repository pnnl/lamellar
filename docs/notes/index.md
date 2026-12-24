---
title: Technical notes
nav_order: 9
has_children: true
---

# Technical notes

Short write-ups on how parts of Lamellar are built and checked, and how to reproduce the checks from the
repository. They describe the 0.9.2 release line.

| Note | What it covers |
|---|---|
| [Verifying Darcs](verification.md) | Model checking of the Darc reference-counting, conversion and lock protocols with Stateright, SPIN and loom |
| [SIMD kernels in lamellar-solvers](simd-kernels.md) | Blocked kernels with the same bits as the scalar loops, and fixed-lane-order SIMD reductions |
| [Backend performance](backend-performance.md) | The UCX and libfabric backends, and the performance changes in 0.9.2 |
