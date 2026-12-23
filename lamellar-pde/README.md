# lamellar-pde

> **Experimental.** This crate ships with the Lamellar 0.9.x repository and release tag as an experimental preview. Its API may still change, and it is not published on crates.io; the first crates.io release waits until the API is final.

Structured-grid PDE discretisations on Lamellar, built on `lamellar-solvers`. Phases 1a and 1b: the time-dependent
Schrödinger equation end to end, non-homogeneous Dirichlet data, the wave equation, and checkpoints that resume on
another PE count or decomposition. Phase 2a: geometric multigrid and the 2-D Monge-Ampère equation (9-point and wide
stencil). Not published (`publish = false`).

- `grid`: box grids (periodic or Dirichlet, vertex-centred), box decompositions with PE-blocked numbering, and a
  bitwise gather. `GridLayout` gives its checkpoint identity (`DistOperator::identity_entries`) and is a
  `RegionMap` for the redistributing load: open a grid run's checkpoints with `Checkpointer::for_region_map` on the
  layout (`for_operator` for a fixed decomposition), not `Checkpointer::new`.
- `halo` (feature `lamellar`): `GridHalo` exchanges faces, edges and corners for stencil widths 1 to 3. It packs
  into two alternating slots of a Lamellar array and gets into registered ghost buffers. A team barrier is the
  default synchronization; neighbour epoch flags are an option.
- `stencil`: `Taps`, `Variable` (per-point weights), the FD2 and FD4 `Laplacian`, and `StencilOperator`. The
  distributed apply is bitwise equal to the serial one on every decomposition. Dirichlet data go through the affine
  split (`apply` is the linear part, `affine` the boundary contribution); `GhostRule::Extrapolate` keeps FD4 fourth
  order with boundary data. `StencilOperator::local_block` assembles a PE's diagonal block in CSR (for
  `BlockIlu0`).
- `mg`: geometric multigrid levels for `lamellar_solvers::linear::mg` (factor-2 coarsening with aligned coarse
  boxes, full weighting and linear interpolation, damped Jacobi or red-black smoothing, rediscretized operators);
  distributed cycles equal the serial ones bitwise. `agglomerated_hierarchy` moves the coarse levels onto a
  sub-team and then one PE below 8³ points per PE and solves the coarsest grid directly (on by default in
  `GmgOpts`), so its results are also independent of the PE count.
- `disc`: `Schrodinger<D>`, `H = -Δ/2 + V`. It is both a `LinearOperator<c64>` and a krylov `HermitianOperator`.
  `disc::monge_ampere`: `MongeAmpere9` (central 9-point, cofactor Jacobian with Hessian projection, GMG on the
  rediscretized linearization, the Poisson initial guess, a background function) and `MongeAmpereWide { w }`
  (Oberman's monotone wide stencil, semismooth M-matrix Jacobian for `BlockIlu0`).
- `cases::tdse_harmonic`: a coherent state in a harmonic trap with its exact solution and a stated spatial error
  bound.
- `cases::wave_box` (smoke): a standing wave with leapfrog or Newmark, against the semi-discrete solution. With the
  monitor off a leapfrog step does no reduction (`wave_bench` counts the collectives).
- `cases::monge_ampere`: `Smooth`, `ExpRhs` (continuation), `Degenerate`, `Singular` (wide stencil, or 9-point with
  `eps > 0`), and the toric Eguchi-Hanson potential (closed form, or an oracle file).

Tests:

```text
cargo test --profile release-dev                         # serial
cargo test --profile release-dev -p lamellar-pde-dist-tests   # 1-8 PE shmem launches of pde-dist
ci/local-checks.sh                                       # every pre-release step
ci/two-node.sh <pde-dist> <backend> <shared dir>         # inside a 2-node allocation
```

`dist-tests` also builds `pde_bench` (case 1, one JSON record per run), `cn_bench` (the Crank-Nicolson matvec chain:
timing and result digests), `poisson_smoke` (CG + Jacobi) and `wave_bench` (collectives per leapfrog step). `pde-dist restart DIR write` / `resume` is the
redistributing restart (write at one PE count, resume at others).
`pde-dist ma-tab IN OUT [nine|wide1|wide2|wide3] [bfo|laplace]` solves `det D²u = f(x)` on a box from tabulated node
data (an external oracle's `f` and Dirichlet data), distributed and serially, and writes the node values for an external
checker; the start is the Benamou-Froese-Oberman Poisson iteration by default (module docs of `dist-tests/src/ma_tab.rs`).
