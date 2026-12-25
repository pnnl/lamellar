# lamellar-pde

> **Experimental.** `lamellar-pde` ships with the Lamellar 0.9.2 repository and release tag as an experimental
> preview. Its API may still change. It is not published on crates.io (`publish = false`); the first crates.io
> release waits until the API is final. The examples and the distributed test harness ship with it.

`lamellar-pde` provides distributed structured-grid PDE solvers on [Lamellar](https://github.com/pnnl/lamellar). It
is built on [`lamellar-solvers`](../lamellar-solvers/README.md), which supplies the Krylov, multigrid, Newton,
time-integration and checkpoint drivers. This crate supplies the grids and their decomposition, the one-sided halo
exchange, stencil operators, discretisations, the geometric multigrid levels, and verified cases with exact or
external references.

This preview has box grids in any dimension with box decompositions over the PEs; a one-sided halo exchange;
stencil operators whose distributed apply is bitwise equal to the serial one; geometric multigrid with coarse-level
agglomeration and a direct coarsest solve; discretisations of the Schrödinger, wave and 2-D Monge-Ampère equations
(a central 9-point scheme and Oberman's monotone wide stencil); checkpoints that resume on another PE count or
decomposition; and verified cases (Schrödinger, wave, Monge-Ampère including the toric Eguchi-Hanson potential, and
Painlevé I).

Everything runs on CPUs. Performance numbers below are initial measurements on a 0.9.x pre-release.

## Methods

### Grids and domain decomposition (`grid`)

A `Grid<D>` has `n[0] x ... x n[D-1]` unknowns, periodic or Dirichlet in each dimension. Dirichlet grids are
vertex-centred: the spacing is `h = (hi - lo) / (n + 1)` and the boundary points are not unknowns. A `BoxDecomp<D>`
splits each dimension into `pes[d]` near-equal slabs; `BoxDecomp::balanced(grid, np, width)` picks the factorisation
of `np` that minimises the largest box surface, with every box at least `width` points wide. Each PE owns one box,
stored row-major without ghosts.

Global indices are PE-blocked: the offset of the owner plus the row-major index inside its box. Every grid operator
is therefore a `DistOperator` of `lamellar-solvers`, and its solvers and checkpoints apply unchanged. `GridLayout`
also gives a decomposition-independent lexicographic index, used for seeded fields and for `gather_grid`.

### Halo exchange (`halo`, feature `lamellar`)

`GridHalo` exchanges the regions a stencil reads, `width` layers deep, with edges and corners if requested. One
exchange is pack, publish, pull:

1. each PE packs, for every neighbour direction, the region that neighbour needs into one of two slots of a
   published Lamellar array (local stores);
2. synchronisation: a team barrier (`HaloSync::TeamBarrier`, the default) or per-neighbour epoch flags
   (`HaloSync::NeighbourFlag`, with a timeout);
3. each PE issues one-sided gets into a registered ghost buffer, allocated once, while the caller's interior kernel
   runs;
4. after all gets complete, the caller's boundary-shell kernel runs on the ghosts.

The two slots alternate, so no release barrier is needed: a slot is rewritten only after a synchronisation that
every reader enters after finishing its gets from it. All transfers are pulls.

### Stencils and discretisations (`stencil`, `bc`, `disc`)

A stencil computes a point only from an accessor `at(offset)` and sums its taps in a fixed order. The interior,
boundary-shell and serial paths all pass it the same values, so every PE count, decomposition, thread count and
backend gives the same bits as the serial operator.

- `Taps` (constant coefficients), `Variable` (per-point weights), `Laplacian` FD2 and FD4.
- Dirichlet data use an affine split: `apply` is the linear part (boundary values zero), `affine` the boundary
  contribution. Wide stencils read past a boundary point by odd reflection, `u(x_b - s) = 2 g(x_b) - u(x_b + s)`;
  `GhostRule::Extrapolate` keeps FD4 fourth order with boundary data.
- `StencilOperator::local_block` assembles a PE's diagonal block in CSR, for the block ILU(0) preconditioner of
  `lamellar-solvers`.
- `disc::Schrodinger<D>`: `H = -Δ_h/2 + V`, both a complex `LinearOperator` and a Hermitian operator for the Krylov
  propagators.

### Geometric multigrid (`mg`)

The levels plug into the V-cycle driver of `lamellar_solvers::linear::mg` (`Multigrid`, `MgOpts`).

- **Coarsening.** Factor 2 on vertex-centred Dirichlet grids with an odd number of points per dimension
  (`n -> (n - 1) / 2`; fine point `2i + 1` is coarse point `i`). Grids with `n = 2^k - 1` coarsen fully. Coarse boxes
  follow the fine boxes, so transfers reach one point into the neighbours.
- **Transfers.** Full weighting (tensor weights 1/4, 1/2, 1/4) and (bi/tri)linear interpolation, with
  `R = 2^-D P^T`. Each is one width-1 halo exchange with corners.
- **Coarse operators.** Rediscretisation: a caller-supplied closure builds each level's operator from its grid and
  decomposition (for example the Laplacian at the coarse spacing, or a linearisation at the restricted iterate).
- **Smoothers** (`Smoother`):
  - damped Jacobi, `x += ω D^-1 (b - A x)`; the default, `ω = 0.8`;
  - red-black Gauss-Seidel: red then black, reversed after the coarse correction so the cycle stays symmetric. It is
    exact Gauss-Seidel for 5- and 7-point stencils and a two-colour hybrid for 9-point stencils;
  - Chebyshev (`Smoother::Chebyshev`): the degree-`k` Chebyshev polynomial in `D^-1 A` on `[lower·λ, upper·λ]`,
    defaults degree 2 and `[0.1λ, 1.1λ]`, so two operator applications per sweep, the same as red-black. `λ` is
    estimated once per level at setup, collectively over the level's PEs. `ChebyshevBound::Lanczos` (default) runs
    10 Lanczos steps with full reorthogonalisation on `D^-1/2 A D^-1/2` and takes the largest Ritz value; it needs a
    level operator that declares itself Hermitian, with a positive diagonal, and refuses others.
    `ChebyshevBound::Power` runs power iteration on `D^-1 A` for non-Hermitian levels. The caller asserts that
    `D^-1 A` has a real positive spectrum; nothing checks this, and a wrong assertion can make the smoother diverge.
- **Coarse-level agglomeration** (`GmgOpts::agglomerate`, on by default). Without it, coarsening stops when a coarse
  box would be empty, so the coarsest grid grows with the PE count and is only smoothed (`MgOpts::coarse_sweeps`).
  With it, the coarse levels move onto a sub-team of the first `k` PEs once the next level would leave fewer than
  `Agglomeration::min_local` points (default 8³ = 512) on the largest box. `k` is the largest of `P/2, P/4, ...` that
  keeps at least `target_local` points per PE (default 512), or 1. The rule applies again inside the sub-team. For
  example, 1024 PEs at n = 1023 go to 256, then 32, then 4, then 1 PE. The transfer between layouts is a publish-pull
  redistribution that copies only coarse-level values. PEs outside a sub-team hold idle levels and rejoin at the
  prolongation.
- **Direct coarsest solve** (`GmgOpts::coarse_direct`, default 512 points). On one PE, coarsening continues
  serially down to 1 or 3 points per axis. That level is solved by a dense LU with partial pivoting, factored once
  at setup.
- **Entry points.** `serial_hierarchy`; `hierarchy` and `grid_levels` (distributed, never agglomerate);
  `agglomerated_hierarchy` and `agglomerated_levels`, whose build closure receives each level's team;
  `agglomerated_hierarchy_injected`, which also injects a fine-level coefficient field onto every level, including
  sub-teams and the one-PE levels. The opt-out
  `GmgOpts::default().with_agglomerate(None).with_coarse_direct(0)` reproduces the earlier, non-agglomerated
  hierarchy bitwise.
- **Kernels.** The fine-level loops step the multi-index (no division per point). The red-black update runs row by
  row with a per-row parity. Prolongation keeps each fine point's terms in a stack buffer. All of these give the
  same bits as the pointwise kernels.

### Krylov acceleration

The solvers come from `lamellar-solvers` and apply unchanged: CG (with an HPD V-cycle, `GmgOpts::with_spd(true)` and
`MgOpts::with_hpd(true)`), GMRES, COCG, the θ-method and the Lanczos propagator. The Monge-Ampère cases use
Newton-Krylov: restarted GMRES (restart 40) preconditioned by the GMG cycle (9-point) or by block ILU(0) (wide
stencil), with Eisenstat-Walker forcing capped at `inner_rtol = 1e-4`.

### The Monge-Ampère cases (`disc::monge_ampere`, `cases::monge_ampere`)

The equation is `det D²u = f(x, u, ∇u)` in 2-D with Dirichlet data, on a box.

- **`MongeAmpere9`, central 9-point scheme.** The residual is `F = f - (u_xx u_yy - u_xy²)`, with central
  differences (`u_xy` from the four diagonal neighbours). The sign makes the Jacobian elliptic at a convex iterate.
  The Jacobian is the cofactor operator `-(H_yy w_xx + H_xx w_yy - 2 H_xy w_xy)` plus the lower-order terms, where the
  Hessian `H` has its eigenvalues projected to at least `eps = 1e-8`. It is exact at a convex iterate and positive
  definite elsewhere. It is rewritten in place as a per-point 9-point stencil at each linearisation. The
  preconditioner is the agglomerated GMG hierarchy, with the Jacobian rediscretised on every level from injected
  coefficients. The scheme is second order and exact on quadratics. It is not monotone.
- **`MongeAmpereWide { w }`, Oberman's monotone wide stencil.** It uses the convexified operator of Froese and
  Oberman, a minimum over orthogonal direction pairs `(v, v⊥)`, with `v` a primitive lattice vector,
  `|a|, |b| ≤ w` (2 pairs for `w = 1`, 4 for `w = 2`, 8 for `w = 3`). Near the boundary the directional differences
  use the boundary intersection with nonuniform three-point weights. The Jacobian is semismooth (the active pair) and
  is an M-matrix when `∂f/∂u ≥ 0` and `∂f/∂p = 0`; GMRES uses block ILU(0). It handles degenerate and singular data,
  and needs equal spacings. Its error is set by the angular resolution, `dθ ~ 1/w`.
- **Initial guess.** The Poisson solve `Δ_h u = 2√f` (exact for `u = a|x|²/2`), using the agglomerated GMG
  hierarchy. It can be followed by the Poisson iteration of Benamou, Froese and Oberman (`GuessStart::Bfo`).
- **Newton.** Newton-Krylov with backtracking line search, at most 60 steps, to
  `|F| ≤ max(rtol·|F_0|, rtol·|F(u_guess)|)`. The defaults (`Spec::rtol`) are `1e-8` for the 9-point scheme and
  `1e-10` for the wide stencil; see [Limitations](#limitations).
- **Convexity.** After the solve, the report counts the nodes where the discrete Hessian is not positive definite,
  and records its smallest eigenvalue. The Eguchi-Hanson case requires zero such nodes.
- **Cases** (`Exact`): `Smooth` (`u = exp(|x|²/2)`); `ExpRhs` (a right-hand side depending on `u`, solved by
  continuation from `t = 0` to 1); `Degenerate` (`f = 0` on a disc); `Singular` (unbounded gradient at the corners);
  `EguchiHanson` (the toric Ricci-flat potential, `det D²φ = e^{ξ1+ξ2}`, closed form or an oracle file). `Degenerate`
  and `Singular` are refused on the 9-point scheme unless `eps > 0` (which solves `det D²u = f + eps`). `EhTable`
  reads tabulated node data (`f` and Dirichlet values) from an external oracle.

### Other cases (`cases`)

- `tdse_harmonic`: `i u_t = H u` with `V = ω²|x|²/2` in a periodic box, from a coherent state with a closed-form
  solution. The spatial error is bounded by `t · max|τ|` (the truncation residual, evaluated on the grid). The time
  error is measured against a tight Lanczos reference on the same grid. A box rule keeps the edge amplitude below a
  target.
- `wave_box` (smoke): `u_tt = Δ_h u` with Dirichlet data, from a discrete eigenmode, with leapfrog or Newmark
  (average acceleration). The checks are the phase-error bound and energy drift. With the monitor off, a leapfrog
  step does no reduction.
- `painleve1`: Painlevé I (`q'' = 6q² + t`), hard test problems for Newton-Krylov, globalisation, continuation and
  the fixed-step integrators. There are two: a seeded pole-to-pole trajectory, and the tritronquée boundary-value
  problem (FD4, distributed over slabs, continuation in the interval length). Both are checked against
  high-precision references in the repository's `tools/oracles/painleve1`.

## Determinism and validation

The tiers are those of `lamellar-solvers`:

- **Tier 1, bitwise at a fixed configuration:** the same binary, PE count, decomposition, thread count and backend
  give identical results.
- **Tier 2, within a tolerance:** across PE counts and decompositions (Krylov reductions depend on the block
  layout), and across a redistributing restart.
- **Tier 3, bitwise across PE counts:** provided where the computation is P-independent by construction.

In this crate:

- Stencil applies, residuals and Jacobian products (including both Monge-Ampère schemes) equal the serial ones
  bitwise on every decomposition, thread count and backend.
- A full Newton-Krylov solve is tier 2 across PE counts: the inner GMRES reductions depend on P, and block ILU(0)
  drops the couplings between PEs. `pde-dist ma` checks the distributed solves against serial to 1e-7 relative
  (9-point) and 1e-6 (wide stencil, degenerate case).
- The agglomerated GMG V-cycle is bitwise equal to the serial hierarchy and bitwise independent of the PE count and
  decomposition (tier 3 for the cycle). This holds for the Poisson hierarchy and for the 9-point Monge-Ampère
  Jacobian hierarchy. The non-agglomerated hierarchy is tier 1: its coarsest level depends on the decomposition.
- The Chebyshev smoother is tier 2: its eigenvalue estimate uses reductions that depend on P. The measured
  difference from serial was 3.3e-19 after 8 cycles at 16 PEs.
- `pde-dist` prints `DIGEST` lines (hashes of result bit patterns). `pde-dist all` gives 31 digests. They were equal
  on the UCX and libfabric backends at 32 PEs on 2 nodes, and unchanged by the multigrid changes of this preview
  (agglomeration, the kernels, the multigrid of the 9-point Monge-Ampère Jacobian, Chebyshev as an option) and by
  the Newton tolerance change.
- **Eguchi-Hanson oracle.** `pde-dist ma-tab` solves an external oracle's tabulated cases (12 tables: four
  configurations at N = 16, 32 and 64) with the 9-point scheme and writes node values for the oracle's checker.
  Result: 104 PASS, 0 FAIL, 12 INFO at 1, 4, 16 and 32 PEs with the default hierarchy, and at 32 PEs with the
  opt-out. The outputs were bitwise identical between UCX and libfabric.
- **Painlevé I** is checked against mpmath references (`pde-dist painleve1 RESULTS.json`, then
  the repository's `tools/oracles/painleve1/check.py`).
- `ci/local-checks.sh` runs the full pre-release set (see [Checks](#checks)). All its steps pass on the release
  tree.

## Initial performance examples

These are initial numbers from a 0.9.x pre-release, not tuned benchmarks.

- **Nodes:** two 32-core AMD EPYC 7502 processors per node (64 cores, 8 NUMA domains), 256 GB of memory, one 100 Gb/s InfiniBand (HDR100) port.
- **Layout:** 16 PEs per node, 4 threads per PE (`--cpu-bind=cores`); static Lamellar heap of 2 GB per PE.
- **Backend:** UCX unless marked.
- **Statistic:** the median or best of 2-6 repetitions, as stated.

Compare times only within a table: the tables come from different builds and allocations.

### GMG weak scaling: 3-D Poisson, red-black V(2,2), library agglomeration defaults

`mg_bench local=L agg=1 direct=512`: FD2, zero Dirichlet data, relative tolerance 1e-8, 10 V-cycles at every size
(contraction factor 0.133). The table gives the median ms per V-cycle (4-6 interleaved reps).

| PEs | nodes | 16³ / PE | 32³ / PE | 64³ / PE |
|---:|---:|---:|---:|---:|
| 16 | 1 | 2.22 | 10.45 | 60.93 |
| 32 | 2 | 2.88 | 11.27 | 63.17 |
| 64 | 4 | 3.76 | 11.86 | 63.66 |
| 128 | 8 | 3.97 | 12.65 | 66.54 |
| 256 | 16 | 5.78 | 14.92 | 71.22 |
| 512 | 32 | 6.61 | 15.94 | 72.74 |

Per V-cycle, weak-scaling efficiency from 16 to 512 PEs is 84% at 64³ points per PE (the cycle time grows 19%), 66%
at 32³ and 34% at 16³, where the cycle time triples: the coarse levels dominate, as latency-bound halo exchanges and
agreements. Setup is not included and does not weak-scale: at 32³ per PE it grows 4.5x for red-black (3.7-5.4x over the four methods) from 16
to 512 PEs (smoother table below), and at 512 PEs it is 5-10x the solve time. The row-wise fine-level kernels made the whole cycle 2.0-2.1x
faster at 64³/PE than the pointwise kernels, and 1.6-1.8x faster at 32³/PE.

### Coarse-level agglomeration at large P

`mg_bench` with the opt-out (`agg=0 direct=0`) and with the defaults (`agg=1`, 512:512), 3 interleaved reps,
median solve time. This build predates the row-wise kernels, so the absolute times are higher than in the table
above.

| case | PEs | opt-out: cycles, solve s | default: cycles, solve s | ratio |
|---|---:|---:|---:|---:|
| 16³ / PE | 512 | 9, 0.129 | 10, 0.090 | 0.70 |
| 16³ / PE | 1024 | 9, 0.244 | 10, 0.175 | 0.72 |
| 32³ / PE | 1024 | 10, 0.480 | 10, 0.391 | 0.81 |
| n = 511 | 1024 | 19, 1.996 | 10, 0.987 | 0.49 |
| n = 1023 | 1024 | 18, 10.804 | 10, 5.875 | 0.54 |

At 1024 PEs, without agglomeration, the coarsest grid of n = 511 and n = 1023 is 31³, and 50 smoothing sweeps do not
solve it. The factor rises to 0.35-0.37 (0.61 asymptotic). With agglomeration the hierarchy reaches one point and
solves it, and the factor is 0.133 at every size. At 64³/PE agglomeration is neutral (within 3%).

### Smoothers: 3-D Poisson, 32³ points per PE, V(2,2), tolerance 1e-8

Agglomeration on; medians of 3 reps.

| PEs | method | cycles / CG its | factor | setup s | solve s |
|---:|---|---:|---:|---:|---:|
| 16 | red-black GS | 10 | 0.133 | 0.185 | 0.106 |
| 16 | Jacobi 0.8 | 13 | 0.236 | 0.238 | 0.095 |
| 16 | Chebyshev (degree 2, [0.1, 1.1]) | 7 | 0.070 | 0.205 | 0.077 |
| 16 | CG + Jacobi cycle | 9 | - | 0.231 | 0.065 |
| 512 | red-black GS | 10 | 0.133 | 0.828 | 0.160 |
| 512 | Jacobi 0.8 | 13 | 0.237 | 0.870 | 0.137 |
| 512 | Chebyshev (degree 2, [0.1, 1.1]) | 7 | 0.070 | 1.115 | 0.110 |
| 512 | CG + Jacobi cycle | 9 | - | 0.845 | 0.096 |

As a stationary smoother, Chebyshev contracts about twice as much per cycle as red-black at the same cost per cycle.
Its solve is 27-31% faster, and its Lanczos estimate adds 0.02 s of setup at 16 PEs and 0.29 s at 512 (against
red-black). As a CG preconditioner the Jacobi cycle gives the shortest solve.

### Monge-Ampère, 9-point scheme, smooth case

`pde-dist ma-scale N` with the default tolerance 1e-8: the Poisson initial guess, then damped Newton with GMRES and
the agglomerated GMG preconditioner (Jacobi smoother). Wall time covers setup and solve. GMRES is the total over the
Newton steps. `err_max` is `|u_h - u|_∞`.

| PEs | n | guess its | Newton | GMRES | err_max | wall s |
|---:|---:|---:|---:|---:|---:|---:|
| 32 | 511 | 8 | 4 | 14 | - | 2.53 |
| 32 | 1023 | 8 | 4 | 15 | - | 2.99 |
| 32 | 2047 | 8 | 4 | 16 | - | 4.01 |
| 512 | 2047 | 8 | 4 | 16 | 2.063e-7 | 11.7 |
| 512 | 4095 | 8 | 4 | 16 | 5.157e-8 | 13.2 |
| 512 | 8191 (`RTOL` 1e-7) | 8 | 4 | 17 | 1.289e-8 | 15.5 |

Iteration counts are nearly independent of h and P: 8 guess iterations and 14-17 GMRES iterations. Wall time is not:
at n = 2047, 512 PEs take 11.7 s against 4.01 s on 32, and 16x the points on 16x the PEs costs 3.9-4.4x the time
(23-26% weak-scaling efficiency), mostly hierarchy setup, which is rebuilt at every Newton step.
The error falls as h². Without agglomeration, the 512-PE runs take 15 guess iterations and 29 GMRES iterations. The
32-PE rows are medians of 2 reps; the 512-PE rows are the first of 2 reps (the second was within 3%), or a single run
for n = 8191.

### Monge-Ampère, wide stencil (w = 2), smooth case, 32 PEs

`pde-dist ma-scale N RTOL wide2`; GMRES with block ILU(0).

| n | rtol | Newton | GMRES | err_max | wall s |
|---:|---:|---:|---:|---:|---:|
| 255 | 1e-10 (default) | 19 | 1022 | 7.823e-4 | 1.5 |
| 511 | 1e-10 (default) | 49 | 2755 | 7.513e-4 | 5.1 |
| 1023 | 1e-4 | 57 | 2925 | 7.571e-4 | 18.4 |
| 2047 | 1e-3 | 56 | 5039 | 8.401e-4 | 105.2 |

From n = 1023 on, the default tolerance does not converge (see [Limitations](#limitations)). The error is set by
the angular resolution, about 7.5e-4 for `w = 2`, and is flat in h.

## How-to

### Dependency and features

The crate is not on crates.io. Depend on it by path from a checkout of the Lamellar repository:

```toml
[dependencies]
lamellar-pde = { path = "../lamellar-pde", features = ["lamellar"] }
lamellar-solvers = { path = "../lamellar-solvers", features = ["lamellar"] }
lamellar = { path = "../lamellar-runtime", features = ["enable-ucx"] }   # your backend and launcher
```

- `rayon` (default): local kernels run on the caller's current rayon pool. Results are the same with or without it.
- `lamellar`: distributed grids, `halo::GridHalo`, the distributed `StencilOperator`, and the distributed multigrid
  hierarchies.
- The crate never selects Lamellar's backend or launcher; the application does. The toolchain is pinned to Rust
  1.100.0 (`rust-toolchain.toml`).

### A minimal serial example: GMG-preconditioned CG for Poisson

This example is taken from the crate's tests. It solves `-Δ_h u = b` on `[0, 1]²`, n = 127, with zero Dirichlet
data and CG, preconditioned by an HPD damped-Jacobi V-cycle. It is compiled and run as a doctest of the `dist-tests`
package (`cargo test -p lamellar-pde-dist-tests --doc`).

```rust
use lamellar_pde::bc::Homogeneous;
use lamellar_pde::grid::{Boundary, Grid, GridLayout};
use lamellar_pde::mg::{GmgOpts, LevelOp, serial_hierarchy};
use lamellar_pde::stencil::{Laplacian, StencilOperator};
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::linear::mg::{MgOpts, Multigrid};
use lamellar_solvers::linear::{LinearOpts, Shifted, cg};

fn minus_lap(g: &Grid<2>) -> Shifted<f64, StencilOperator<f64, Laplacian<2>, Homogeneous, 2>> {
    let lap = StencilOperator::serial(g.clone(), Laplacian::fd2(g), Homogeneous).unwrap();
    Shifted::new(lap, -1.0, 0.0) // -Δ_h
}

fn main() {
    let g = Grid::<2>::cube(127, 0.0, 1.0, Boundary::Dirichlet).unwrap();
    let build = |g: &Grid<2>, _: &GridLayout<2>| -> Result<LevelOp, lamellar_pde::PdeLocalError> {
        Ok(Box::new(minus_lap(g))) // rediscretised on every level
    };
    let h = serial_hierarchy(&g, &GmgOpts::default().with_spd(true), build).unwrap();
    let mut mg = Multigrid::new(h, MgOpts::default().with_hpd(true)).unwrap();
    let mut a = minus_lap(&g);
    let b = vec![1.0; g.len() as usize];
    let mut x = vec![0.0; b.len()];
    let o = cg(&mut a, &mut mg, &mut SerialComm, &b, &mut x, &LinearOpts::new(1e-10, 100)).unwrap();
    println!("CG iterations: {}", o.stats.counts.iters);
}
```

The distributed form replaces `serial_hierarchy` with `mg::agglomerated_hierarchy(team, grid, decomp, opts, build)`.
In that form, `build` receives each level's team (`None` on one PE) and builds the level with `StencilOperator::new`
on a team, or with `StencilOperator::serial` on one PE. `SerialComm` is replaced by a `TeamComm`. The
`pde-dist mg-agg` mode and `dist-tests/src/mg_bench.rs` are complete examples.

### A distributed Monge-Ampère solve

This sketch follows `pde-dist ma-scale` (`dist-tests/src/main.rs`). It is compiled but not run by the doctests
(`no_run`), since it starts a Lamellar job:

```rust,no_run
use lamellar_pde::cases::monge_ampere::{CaseProblem, Exact, MaScheme, Spec, run};
use lamellar_pde::grid::BoxDecomp;
use lamellar_solvers::comm::TeamComm;

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let team = world.team();
    let mut comm = TeamComm::new(&team).expect("TeamComm");
    let spec = Spec::new(1023, Exact::Smooth, MaScheme::NinePoint); // rtol 1e-8 by default
    let grid = spec.grid().expect("grid");
    let dec = BoxDecomp::balanced(&grid, world.num_pes(), 1).expect("decomposition");
    let mut p = CaseProblem::new(&team, &spec, dec).expect("problem");
    let (report, _u_local) = run(&mut p, &mut comm, &spec).expect("solve"); // collective
    if world.my_pe() == 0 {
        println!("{}", report.to_json());
    }
}
```

`run_with(p, comm, spec, &gmg)` takes explicit `GmgOpts`, for example a different smoother.

### The `pde-dist` harness

`dist-tests/` (package `lamellar-pde-dist-tests`) is the distributed test, benchmark and example harness. It plays
the application and selects Lamellar's backends through its features `ucx`, `libfabric`, `rofi` and `srun`.

```text
cargo build --release -p lamellar-pde-dist-tests --features ucx,srun    # from lamellar-pde/
```

The binaries are `pde-dist`, `mg_bench`, `pde_bench`, `cn_bench`, `wave_bench` and `poisson_smoke`. Every PE runs the
same subcommand. PE 0 prints an agreed `PASS`/`FAIL` line and `DIGEST` lines.

```text
pde-dist [all DIR | stencil | solvers | tdse | ckpt DIR | agree | wave | halo-fail | mg | mg-agg | ma
          | painleve1 [RESULTS.json] | restart DIR write|resume] -- <launcher options>
pde-dist ma-tab IN OUT [nine|wide1|wide2|wide3] [bfo|laplace] -- <launcher options>
pde-dist ma-scale N [RTOL|-] [nine|wide1|wide2] -- <launcher options>
```

- `all` runs `stencil solvers tdse ckpt agree wave halo-fail mg ma painleve1`.
- `mg-agg` checks agglomerated V-cycles bitwise against serial over every decomposition of the PE count.
- `restart DIR write` and `restart DIR resume` write checkpoints at one PE count and resume them at another.
- `ma-scale` prints one `MASCALE {...}` JSON line. `PDE_GMG_OPTOUT=1` selects the non-agglomerated hierarchy.
  `PDE_MA_SMOOTHER=jacobi|rb|cheb[:degree[:lower[:upper[:steps[:lanczos|power]]]]]` selects the smoother; the 9-point
  Jacobian needs `power`, because it is not Hermitian.
- `mg_bench [key=value ...]` takes `local=L` (weak) or `n=N` (strong), `smoother=rb|jacobi|cheb`, `krylov=none|cg`,
  `agg=0|1`, `direct=N`, `min_local=`, `target_local=`, `sweep=off,T:M,...`, `reps=`, `check=1` and others; see the
  module docs. Its own default is `agg=0 direct=0`.

On one node with the built-in launcher and the shmem backend:

```text
target/release/pde-dist all /tmp/pde-ck -- --pes 4 --lamellae shmem
```

### Launching with srun

With the `srun` feature, launch one process per PE and give each PE its threads:

```text
export LAMELLAR_BACKEND=ucx LAMELLAR_THREADS=4 LAMELLAR_HEAP_MODE=static LAMELLAR_HEAP_SIZE=2G
srun --mpi=pmi2 -N 32 -n 512 --ntasks-per-node=16 --cpus-per-task=4 --cpu-bind=cores \
     target/release/pde-dist ma-scale 4095
```

Use `LAMELLAR_BACKEND=libfabric` for the libfabric backend. The measurements above use 16 PEs per node with
`LAMELLAR_THREADS=4` and no rayon pool. lamellar-solvers' README recommends 1 Lamellar thread plus a rayon pool of 4
per PE (its "Threads per PE" section); the tables here were not measured with that shape.

### Tolerances

- `Spec::with_rtol(t)` sets Newton's relative tolerance for a Monge-Ampère case. The 9-point default of 1e-8
  converges up to n = 4095. Use `with_rtol(1e-7)` or looser from n = 8191, where 1e-8 is below the residual's rounding
  floor (which grows like h⁻²). Use `with_rtol(1e-10)` for a tighter solve on small grids.
- For the wide stencil, keep 1e-10 up to n = 511. Larger grids need the workaround tolerances in
  [Limitations](#limitations).
- `Spec::inner_rtol` (default 1e-4) caps the Eisenstat-Walker forcing of the inner GMRES.
- `LinearOpts::new(rtol, max_iters)` is the tolerance of a linear solve, for example CG with a GMG preconditioner.

### Checks

```text
ci/local-checks.sh                        # every pre-release step
ci/local-checks.sh --list                 # the steps and their groups
ci/local-checks.sh --only test            # one step or group; --skip deny to skip one
ci/two-node.sh <pde-dist> <ucx|libfabric|rofi_c> <shared dir> [threads per PE] [PEs per node]   # in a 2-node allocation
```

The steps are toolchain, fmt, build, test, test-no-rayon, lint (clippy with `-D warnings`, with and without
features), lint-dist, doc, launched (1-8 PE shmem runs of `pde-dist`), runtime-lock and deny (`cargo-deny`, skipped
if it is not installed). Plain tests: `cargo test --profile release-dev` (serial) and
`cargo test --profile release-dev -p lamellar-pde-dist-tests` (launched).

## Limitations

- **Wide-stencil Newton from n = 1023.** The semismooth Newton of `MongeAmpereWide` needs more steps as n grows: 19
  at n = 255 and 49 at n = 511 (smooth case, `w = 2`, 32 PEs). From n = 1023 it reaches the 60-step limit, with |F|
  about 0.1 at n = 1023 and 0.65 at n = 2047, whatever the tolerance (1e-10 and 1e-8 fail alike; `w = 1` fails the
  same way). This is not a rounding floor. The loosest tolerances that converged were `with_rtol(1e-4)` at n = 1023
  and `with_rtol(1e-3)` at n = 2047. Because the scheme's error is about 7.5e-4 at `w = 2`, they cost little accuracy
  (7.6e-4 and 8.4e-4). They are a workaround to set explicitly, not defaults.
- **9-point rounding floor.** The 9-point residual cannot go below a floor that grows like h⁻². The backtracking line
  search fails when `rtol` lies below it: 1e-10 from n = 1023, and 1e-8 at n = 8191.
- The 9-point scheme is not monotone. Degenerate and singular data need the wide stencil, or `eps > 0`.
- Monge-Ampère is 2-D only. The wide stencil needs equal spacings. Multigrid coarsening needs vertex-centred
  Dirichlet grids with an odd number of points (`2^k - 1` for full depth). Cell-centred Dirichlet grids are refused.
- The Chebyshev smoother with `ChebyshevBound::Power` relies on the caller's spectral assertion. On the 9-point
  Monge-Ampère Jacobian it gave the fewest GMRES iterations (11 against 13 for red-black and 15 for Jacobi, n = 1023,
  32 PEs) but no shorter solve, because the hierarchy and its estimate are rebuilt at every Newton step. Jacobi stays
  the default.
- At 16³ points per PE the cycle time is dominated by coarse-level latency: it triples from 16 to 512 PEs.
- The halo exchange synchronises with a team barrier by default; the neighbour-flag option aborts the team on a
  timeout.

## References

- U. Trottenberg, C. W. Oosterlee, A. Schüller, *Multigrid*, Academic Press, 2001.
- W. L. Briggs, V. E. Henson, S. F. McCormick, *A Multigrid Tutorial*, 2nd ed., SIAM, 2000.
- Y. Saad, *Iterative Methods for Sparse Linear Systems*, 2nd ed., SIAM, 2003.
- S. C. Eisenstat, H. F. Walker, Choosing the forcing terms in an inexact Newton method, *SIAM J. Sci. Comput.* 17
  (1996).
- A. M. Oberman, Wide stencil finite difference schemes for the elliptic Monge-Ampère equation and functions of the
  eigenvalues of the Hessian, *Discrete Contin. Dyn. Syst. Ser. B* 10 (2008).
- B. D. Froese, A. M. Oberman, Convergent finite difference solvers for viscosity solutions of the elliptic
  Monge-Ampère equation in dimensions two and higher, *SIAM J. Numer. Anal.* 49 (2011).
- J.-D. Benamou, B. D. Froese, A. M. Oberman, Two numerical methods for the elliptic Monge-Ampère equation,
  *ESAIM: M2AN* 44 (2010).

## Licence

Battelle BSD-style licence, the same as Lamellar; see [`LICENSE`](LICENSE) and [`DISCLAIMER`](DISCLAIMER).
