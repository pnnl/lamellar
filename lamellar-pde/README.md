# lamellar-pde

Structured-grid PDE discretisations on Lamellar, built on `lamellar-solvers`. This is phase 1a: the time-dependent
Schrödinger equation end to end. Not published (`publish = false`).

- `grid`: box grids (periodic or Dirichlet, vertex-centred), box decompositions with PE-blocked numbering, and a
  bitwise gather.
- `halo` (feature `lamellar`): `GridHalo` exchanges faces, edges and corners for stencil widths 1 to 3. It packs
  into two alternating slots of a Lamellar array and gets into registered ghost buffers. A team barrier is the
  default synchronization; neighbour epoch flags are an option.
- `stencil`: `Taps`, the FD2 and FD4 `Laplacian`, and `StencilOperator`. The distributed apply is bitwise equal to
  the serial one on every decomposition.
- `disc`: `Schrodinger<D>`, `H = -Δ/2 + V`. It is both a `LinearOperator<c64>` and a krylov `HermitianOperator`.
- `cases::tdse_harmonic`: a coherent state in a harmonic trap with its exact solution and a stated spatial error
  bound.

Tests:

```text
cargo test --profile release-dev                         # serial
cargo test --profile release-dev -p lamellar-pde-dist-tests   # 1-8 PE shmem launches of pde-dist
ci/local-checks.sh                                       # every pre-release step
ci/two-node.sh <pde-dist> <backend> <shared dir>         # inside a 2-node allocation
```

`dist-tests` also builds `pde_bench` (case 1, one JSON record per run) and `poisson_smoke` (CG + Jacobi).
