---
title: lamellar-pde
parent: Packages
nav_order: 2
---

# lamellar-pde

Structured-grid PDE discretisations on Lamellar, built on [lamellar-solvers](solvers.md).
{: .fs-5 .fw-300 }

Source: [`lamellar-pde/`](https://github.com/pnnl/lamellar/tree/master/lamellar-pde) ·
[CHANGELOG](https://github.com/pnnl/lamellar/blob/master/lamellar-pde/CHANGELOG.md)

{: .note }
Experimental, and available from the repository only (not published on crates.io). The API may still change.
Build its API documentation from a clone with `cargo doc --open` in `lamellar-pde/`.

## Modules

- `grid`: box grids (periodic or Dirichlet, vertex-centred) and box decompositions over PEs.
- `halo` (feature `lamellar`): one-sided exchange of faces, and optionally edges and corners, any number of layers deep.
- `stencil`: second- and fourth-order Laplacians, variable-coefficient stencils and stencil operators. The
  distributed apply is bitwise equal to the serial one on every decomposition.
- `mg`: geometric multigrid levels (factor-2 coarsening, Jacobi or red-black smoothing), with coarse levels
  agglomerated onto fewer PEs, so the V-cycle gives the same bits as the serial hierarchy at every PE count.
- `disc`: discretised operators, including the Schrödinger operator `H = -Δ/2 + V` and 2-D Monge-Ampère
  discretisations.
- `cases`: test problems with known solutions (a harmonic-trap coherent state, a standing wave, Monge-Ampère
  cases).

Checkpoints written at one PE count or decomposition can be resumed on another.

## Tests

```sh
cargo test --profile release-dev                               # serial
cargo test --profile release-dev -p lamellar-pde-dist-tests    # 1-8 PE shared-memory launches
```
