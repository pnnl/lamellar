# lamellar-pde

Structured-grid PDE discretisations on Lamellar, built on `lamellar-solvers`. Phases 1a and 1b: the time-dependent
Schrödinger equation end to end, non-homogeneous Dirichlet data, the wave equation, and checkpoints that resume on
another PE count or decomposition. Not published (`publish = false`).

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
  order with boundary data.
- `disc`: `Schrodinger<D>`, `H = -Δ/2 + V`. It is both a `LinearOperator<c64>` and a krylov `HermitianOperator`.
- `cases::tdse_harmonic`: a coherent state in a harmonic trap with its exact solution and a stated spatial error
  bound.
- `cases::wave_box` (smoke): a standing wave with leapfrog or Newmark, against the semi-discrete solution.

Tests:

```text
cargo test --profile release-dev                         # serial
cargo test --profile release-dev -p lamellar-pde-dist-tests   # 1-8 PE shmem launches of pde-dist
ci/local-checks.sh                                       # every pre-release step
ci/two-node.sh <pde-dist> <backend> <shared dir>         # inside a 2-node allocation
```

`dist-tests` also builds `pde_bench` (case 1, one JSON record per run), `cn_bench` (the Crank-Nicolson matvec chain:
timing and result digests) and `poisson_smoke` (CG + Jacobi). `pde-dist restart DIR write` / `resume` is the
redistributing restart (write at one PE count, resume at others).
