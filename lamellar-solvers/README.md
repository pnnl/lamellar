# lamellar-solvers

> **Experimental.** Published on crates.io as 0.1 with Lamellar 0.9.2. Its API may still change in 0.2. The examples
> ship with the crate; the distributed test harness is in the repository.

Distributed numerical solvers built on [Lamellar](https://github.com/pnnl/lamellar): Krylov propagators, linear and
nonlinear solvers, block eigensolvers, tall-skinny QR and SVD, Riemannian optimisation, time integrators, and exact
linear algebra modulo primes. Every solver is written against one small communication trait, so the same code runs
in one process (with rayon threads) and over a Lamellar team, and its control decisions are made from globally
reduced values that are bitwise identical on every PE.

Version 0.1.0, for Lamellar 0.9.x on stable Rust (1.100.0, pinned in `rust-toolchain.toml`). It is a separate
workspace in the Lamellar repository and does not change the runtime's dependencies.

- [Contents](#contents)
- [Methods](#methods)
- [Determinism](#determinism)
- [Initial performance](#initial-performance)
- [How to use it](#how-to-use-it)
- [Collective rules](#collective-rules)
- [Checkpoints](#checkpoints)
- [Memory per PE](#memory-per-pe)
- [Limitations](#limitations)
- [References](#references)
- [Licence](#licence)

## Contents

| Module | What |
|---|---|
| `krylov` | Lanczos propagation of `exp(-i t H) psi` and `exp(-t A) psi` for matrix-free Hermitian operators, with step-size control, dense output and resumable runs |
| `linear` | linear operators and adaptors, preconditioners (Jacobi, block ILU(0), a multigrid V-cycle driver), and CG / PCG, single-reduction CG, COCG, GMRES(m), FGMRES(m), BiCGSTAB |
| `nonlinear` | inexact Newton-Krylov (Eisenstat-Walker forcing, backtracking and nonmonotone line searches, Jacobian-free products) and parameter continuation |
| `time` | fixed-step integrators (θ-method, Crank-Nicolson, RK4; leapfrog and Newmark for `u'' = -K u + f`), and `time::compare` (Crank-Nicolson against the Lanczos propagator) |
| `eigen` | block eigensolvers for the lowest or highest eigenpairs of a Hermitian operator or pencil: Chebyshev-filtered subspace iteration (ChFSI), LOBPCG, thick-restart Lanczos; kernel counts |
| `tsqr` | distributed tall-skinny QR and SVD of a row-distributed matrix, with numerical rank and null space |
| `dense` | small row-major matrices and local kernels: Householder QR, one-sided Jacobi SVD, Hermitian eigenvalues; the crate's GEMM engine |
| `linalg::tridiag` | the symmetric tridiagonal eigensolver (implicit QL / QR), behind the `SymTridiagEigen` trait |
| `optim` | Riemannian L-BFGS on products of Stiefel manifolds |
| `entropy` | von Neumann and relative entropy, Bregman divergence, entanglement spectra |
| `sparse` | CSR matrices, `CsrOperator` (a row-distributed floating-point CSR operator with P-independent products) and, with `lamellar`, `DistCsr` |
| `modp` (feature `modp`) | exact arithmetic mod word-size primes: ranks, minimal polynomials and kernels of large sparse integer matrices by block Wiedemann and elimination, certificates, CRT and rational reconstruction |
| `comm` | the `Comm` trait, `SerialComm`, and (feature `lamellar`) `TeamComm`, a fixed-order all-reduce; agreement helpers and collectives built on it |
| `layout` | `DistOperator` (an operator's row layout), `Partition`, `BlockLayout`, `check_layout` |
| `dist` (feature `lamellar`) | `HaloPlan` and `Halo<T>`: halo exchange of a block-distributed vector by one-sided gets; id-list fetches; `gather_to_root` |
| `checkpoint` | crash-safe checkpoint and restart of distributed vectors, cursors and statistics |
| `seed`, `scalar` | a counter-based generator (SplitMix64 of `(seed, stream, index)`); the sealed `Scalar` trait (`f64`, `c64`) |
| `error`, `outcome` | the shared error type `SolverError` and return type `Outcome` |

The calling conventions (errors, options, operators, returns, resumption) are the same in every module; they are
listed side by side in [docs/CALLING-CONVENTIONS.md](docs/CALLING-CONVENTIONS.md). The contracts are in the rustdoc
(`cargo doc --open --features lamellar,modp`).

## Methods

Vectors are distributed by contiguous row ranges, one range per PE in PE order (`layout::Partition`). A block of `b`
vectors is stored row-major, `local_len x b`, element `(i, j)` at `i * b + j`. Operators implement `apply` (one
column); the provided `apply_block` is the column loop, and an override must give the same bits
(`check_apply_block` tests it).

### Communication: `Comm`, `TeamComm` and the halo

`Comm` has an `f64` sum all-reduce, a `u64` sum / max / or all-reduce, a barrier and an optional `split`. Provided
methods add an f32 minimum and maximum all-reduce (`allreduce_min_f32`, `allreduce_max_f32`) and a variable-length
all-gather (`allgatherv_u64`). The helpers `check_agreement`, `broadcast_u64`, `any_failed` and `any_of` are built
on these.

`TeamComm` is the crate's own all-reduce over a Lamellar team, by one-sided gets from a symmetric scratch array. On
every path, element `i` of the result is the left fold in PE order,

```text
r[i] = ((x_0[i] + x_1[i]) + x_2[i]) + ... + x_{P-1}[i]
```

independent of the buffer length, the Lamellar backend and the network. The default `CommOpts` choose the transport
by size; all choices give the same bits:

- **at most 64 words** (`TREE_MAX`): a binomial gather of the unsummed contributions, the fold at PE 0 and a binomial
  broadcast, synchronised by 8-byte epoch flags (no barriers; `2 ceil(log2 P)` hops);
- **longer buffers**: a reduce-scatter and all-gather (each PE folds one segment, about `2 n` words fetched per PE),
  in rounds of at most 65,536 elements;
- **node-aware** (`NodeAware::Auto`, the default): when the PEs of each host form equal contiguous rank ranges, longer
  buffers go in two levels through one leader per host (the leaders exchange segments and fold them in PE order;
  `2 (N - 1)` inter-host gets per host for `N` hosts instead of `2 (P - 1)` per PE). `Auto` takes this path for every
  buffer above 64 words from 8 hosts on (`NODE_AWARE_HOSTS`), and with 2-7 hosts for buffers of at most 1152 words
  (`NODE_AWARE_SMALL`), the measured crossover.

`CommOpts::legacy()` (an all-gather up to 4096 words) and `CommOpts::tree()` keep the earlier choices. A flag wait
that lasts `DEFAULT_FLAG_TIMEOUT_S` (3600 s) returns `CommError::Runtime` instead of hanging. The f32 minimum and
maximum map each value to an order-preserving 64-bit key (IEEE 754 totalOrder) and take one `u64` maximum, so the
result is exact and order-independent. `allgatherv_u64` costs one all-gather of the lengths and one exact
all-reduce of 16-bit limbs, and suits setup data and small tables.

`dist::Halo<T>` exchanges rows of `width` elements of `T` through one Lamellar array. `Halo::with_published`
publishes the input vector (a barrier), lets the closure fetch ghost rows by one-sided gets, and releases it (a second
barrier); both barriers complete on every path. Two ways to fetch:

- **planned** (`HaloPlan::build`, `Published::fetch_part`): the ghost runs that each part of a PE's rows reads, fetched
  in pieces of at most `HaloOpts::get_piece` rows. This path uses no active messages, so it works with
  `LAMELLAR_THREADS=1`.
- **by id list**: `Published::start_fetch_ids` / `wait_ids` fetch a sorted list of global rows without
  a plan, non-blocking, one batched load per owner and piece, all in flight together, returned as an `IdsView`.
  `start_fetch_rows` / `fetch_rows` are the row-granular form for `f32`, `f64`, `u32` and `u64` (`RowFetchElem`): one
  active message per owner and piece carries a `u32` row offset per row, which is 2-3x cheaper than one index per
  element for short rows. A ticket that is never waited for is completed before the release barrier. These fetches
  are served by the owners' Lamellar threads: with `LAMELLAR_THREADS=1` an owner serves them only while it waits in
  the runtime.

### Krylov propagation (`krylov`)

One step from `psi` builds a Lanczos basis `V_0 .. V_{m-1}` with full reorthogonalisation done twice
(`Reorth::Full2`, classical Gram-Schmidt, one all-reduce per pass) or adaptive reorthogonalisation, diagonalises the
tridiagonal `T` (implicit QL with Wilkinson shifts, following LAPACK `xSTEQR`), and forms
`c(tau) = U f(tau, Lambda) U^T e_1` with `f = exp(-i tau lambda)` (`Evolution::Unitary`) or `exp(-tau lambda)`
(`Evolution::Diffusive`). The step size comes from the leading-term error estimate
`beta_0 beta_m |c_{m-1}(tau)|` [Saad 1992; Sidje 1998], optionally also required at `0.9 tau` and `0.75 tau`
(`ErrorEstimate::Guarded`, because the unitary coefficient oscillates), with bisection on the remaining interval and a
progress check. Requested output times inside a step are formed from the same basis (dense output). A lucky
breakdown ends the basis early and the step is exact. The global error after `N` steps is about `N tol` plus
rounding; the unitary case is not renormalised, and the drift is reported.

### Linear solvers (`linear`)

`LinearOperator<S>` is the `y = A x` analogue of the Krylov operator, with declared properties (`OpProps`: Hermitian,
positive definite, complex symmetric, real) and an optional diagonal. Adaptors (`Shifted`, `AsHermitian`, `AsLinear`)
allocate no local-length vector. The solvers stop at `||r|| <= max(rtol ||b||, atol)`:

| Method | Needs | Vectors held (besides `b`, `x`) | All-reduces per iteration |
|---|---|---|---|
| `cg` (PCG) | `A`, `M` Hermitian positive definite | 4 | 2 |
| `cocg` | `A`, `M` complex symmetric | 4 | 2 |
| `cg` / `cocg` with `CgVariant::SingleReduction` (Chronopoulos-Gear) | as above | 5 | 1 |
| `gmres` (right-preconditioned, restarted) | nonsingular `A`, fixed `M` | `m + 2` | 3 (CGS2) or `j + 2` (MGS) |
| `fgmres` (flexible) | nonsingular `A`, any `M` | `2 m + 1` | as GMRES |
| `bicgstab` (right-preconditioned) | nonsingular `A`, fixed `M` | 7 | 3 |

Preconditioners: `Identity`, `Jacobi` (optionally damped), `BlockIlu0` (ILU(0) of each PE's diagonal block, ghost
columns dropped, no communication: block Jacobi over PEs) and `mg::Multigrid`, a V-cycle over a caller-supplied
`Hierarchy` of `Level`s (smoother, restriction, prolongation per level) that is a fixed linear map and can be declared
Hermitian positive definite for CG. Geometric multigrid on grids is in `lamellar-pde`.

### Nonlinear solvers and time integration (`nonlinear`, `time`)

`newton_krylov` solves `F(u) = 0` by inexact Newton with Eisenstat-Walker forcing terms, backtracking or nonmonotone
line searches and an optional Jacobian-free finite-difference product, using the linear solvers above; `continuation`
follows a parameter. `time` has fixed-step θ-method, Crank-Nicolson and RK4 for `du/dt = F_E + F_I` with linear(ised)
implicit parts, and leapfrog and Newmark for second-order systems.

### Block eigensolvers (`eigen`)

`eigen::solve` computes `nev` eigenpairs at one end of the spectrum of a Hermitian `A`, or of a pencil
`A x = lambda B x` with `B` Hermitian positive (semi)definite, to a residual tolerance the caller states
(`ResidualTol::Absolute(eta)`: `||A x - theta B x||_2 <= eta` with `x^H B x = 1`, or `Backward`). Every method
iterates until its recurrence residual is at most half the tolerance, then verifies the returned pairs with fresh
products against the tolerance itself. An optional `KernelTol` adds the count `#{theta <= tau}` with a margin.

| Problem | `Method::Auto` | Also |
|---|---|---|
| standard | ChFSI | LOBPCG (with a preconditioner), Lanczos |
| CSR pencil with small diagonal blocks of `B` | block reduction to `T^H A T`, then ChFSI | LOBPCG on the pencil |
| pencil of opaque operators | LOBPCG | — |

Common choices: the block size defaults to `nev + max(8, ceil(nev / 4))` and grows (up to `min(4 block, N)`) when the
kernel or a cluster at `theta_nev` fills it; pairs lock at a residual of `0.1 tol` (`lock_frac`); the start block is
drawn from the global row index (P-independent); the dense products run on the crate's GEMM engine.

- **ChFSI** [Zhou, Saad, Tiago, Chelikowsky 2006; Zhou and Saad 2007]. Each outer iteration filters the unlocked
  columns with the scaled Chebyshev three-term recurrence of degree 32 (`ChFsiOpts::degree`) on `[a, b_up]`, where `a`
  is the largest Ritz value of the block and `b_up` an upper bound on the spectrum: by default `theta_max +
  |beta_m s_m|` of 20 Lanczos steps with full reorthogonalisation (`UpperBound::Lanczos`), or the caller's bound
  (`UpperBound::Given`, for example the Gershgorin bound `CsrOperator::local_abs_row_sum_max`). A Ritz value above the
  bound proves it wrong: the bound is raised and the raise counted. The filtered block is orthogonalised against the
  locked columns (CGS2) and then by TSQR (Householder, because the filtered block is ill-conditioned by design),
  followed by a fresh product, a Rayleigh-Ritz step, residuals with the orthogonality drift in the same all-reduce,
  and a full re-orthonormalisation when the drift exceeds `1e-12`.
- **LOBPCG** [Knyazev 2001; Duersch, Shao, Yang, Gu 2018]. Soft locking; `B`-orthonormalisation by SVQB done twice
  [Stathopoulos and Wu 2002], dropping directions with `B`-norm below `1e-14` of the largest (`svqb_drop`, which keeps
  `ker B` out of the basis); a Rayleigh-Ritz on `[X | W | P]`; implicit products (`A` and `B` applied to `W` only)
  with `P` chosen orthonormal and orthogonal to the new `X` [Hetmaniuk and Lehoucq 2006]. `||S^H B S - I||_max` is
  checked every iteration and above `1e-12` the whole basis is re-orthonormalised. The built-in preconditioner is
  Jacobi of `A + delta B`. Every 50 iterations (`ckpt_every`) the products are re-formed from fresh products. The
  default makes 11 all-reduces per iteration; `LobpcgOpts::with_fused(true)` (experimental) fuses them to 6, with
  different round-off (eigenvalues within `7e-10` relative of the unfused solver on the test set).
- **Thick-restart Lanczos** [Wu and Simon 2000], the single-vector baseline: full reorthogonalisation twice, a basis of
  `max(2 nev + 10, 30)` vectors by default, locking, and deflation restarts from fresh vectors to find further copies
  of degenerate eigenvalues.
- **Pencils with block-diagonal `B`** (`BlockReduction`): each small diagonal block of `B` is factored, the pencil
  reduced to a standard problem, and ChFSI run on it; a singular `B` is supported when `A(ker B) ⊆ ker B`, which the
  reduction checks.

### TSQR and tall SVD (`tsqr`)

`tsqr` factors an `m x n` matrix distributed by rows [Demmel, Grigori, Hoemmen, Langou 2012]. Each PE splits its rows
into leaves of `chunk_rows` rows (a function of `n` only), factors each by Householder QR, and merges the `n x n`
triangles by a binary tree in a canonical order: within a PE over its leaves, then over the PE roots in PE order,
pairs `(2k, 2k + 1)` with the lower one on top. Short leaves or PEs (fewer than `n` rows) merge by a dense QR of their
real rows only, so the thin `Q` of a rank-deficient matrix stays orthonormal. The PE roots travel by one all-gather of
the packed triangles (an exact sum of a zero-padded buffer), and every PE merges the PE-level tree from that buffer,
so `R` is bitwise identical on every PE. `Q` is kept implicitly (`form_q`, `apply_q`, `apply_qh`); `tsqr_inplace`
writes `Q` over `A`; `tall_svd` adds the SVD of `R` by one-sided Jacobi, with `RankTol` for the numerical rank and
`null_space`. Wide input is trimmed to economy size `p = min(m, n)`, as in LAPACK. The all-gather moves
`P n (n + 1) / 2` scalars per PE and every PE runs the `P - 1` PE-level merges. By that size, `n <= 64` at
`P <= 512` and `n <= 128` at `P <= 256` stay under the gather cap; TSQR timings are measured only up to 32 PEs. Above `TsqrOpts::gather_max_words` (2^24 words) the call returns
`Unsupported` on every PE.

### Dense kernels and the GEMM engine (`dense`)

Householder QR (LAPACK `xGEQR2` conventions), one-sided Jacobi SVD [Hestenes 1958; Demmel and Veselić 1992], and
Hermitian eigenvalues by Householder tridiagonalisation and implicit QL / QR following LAPACK `xSTEQR` (unreduced
blocks, power-of-two scaling, relative deflation, QL or QR per block from its smaller end), with cyclic Jacobi as the
fallback for `d <= 300`. Inputs are scaled by a power of two first, so subnormal and near-overflow inputs keep their
result. Hermitian inputs are read from the lower triangle.

All dense products of the eigensolvers and of `optim` go through one GEMM engine: the `matrixmultiply` 0.3
microkernel (without its `threading` and `avx512` features), wrapped so that every element of `C` depends only on its
row of `A`, its column of `B`, `k` and the kernel selected for the machine (one AVX2/FMA kernel on x86-64), not on
the tiling, the call's shape or the thread. Complex products are four real products in a fixed order. Row bands run
on the rayon pool with the same bits. The kernel identifier, `matrixmultiply-0.3-noavx512-` followed by a 16-digit
hex fingerprint, is recorded in the identity of eigensolver and optimiser checkpoints. The fingerprint is a hash of
the result bits of a small fixed product (with edge tiles and two k blocks) run once per process, so it changes with
any `matrixmultiply` release or machine whose kernel gives other bits, and a checkpoint is then refused on resume
instead of mixing kernels. The dependency set pinned exactly for the bit-identical validation is kept at the
repository tag `solvers/pinned-dependencies-bit-identical`.

### Riemannian optimisation (`optim`)

`minimize` runs L-BFGS [Absil, Mahony, Sepulchre 2008] on `St(n_1, p_1) x ... x St(n_K, p_K)` over `f64` or `c64`,
with per-factor metric weights, `Polar` or `Qr` retractions with exact curve derivatives, Armijo or weak Wolfe line
searches, a nonmonotone reference, an approximate-Wolfe regime below the value noise, and Newton-Schulz
re-orthonormalisation. Factors are split into pieces of `SLOT_ROWS` rows placed by an owner map, and every global sum
is a fold over fixed slots, each filled by exactly one PE.

### Exact linear algebra mod p (`modp`)

Fields `Barrett31`, `Mont64` and `Mersenne61` with lazy accumulators; block SpMM and SpMM^T; dense, incremental and
structured elimination with rank and kernel certificates; CRT, symmetric lift and rational reconstruction (Wang, and
maximal quotient [Monagan 2004]).

**Block Wiedemann** [Coppersmith 1994; Kaltofen and Villard 2004]. For an `m x n` matrix `A` with `m <= n` (else
`A^T`), the rank operator is

```text
Diagonal (default):  B = D1 A D2 A^T            (m x m, no padding)
Butterfly (option):  B = D1 Bf A D2 A^T Bf^T     (Bf: a generalised butterfly network, any m)
```

with `D1`, `D2` diagonal and every entry (and every butterfly switch) uniform from `F_p \ {0}`, drawn by a seeded
sampler from its global index, so the operator does not depend on the layout [Chen, Eberly, Kaltofen, Saunders,
Turner, Villard 2002]. `D2` repairs isotropy (`rank(A D2 A^T) = rank A` with high probability); `D1` makes `B` cyclic up
to nilpotent blocks. One seed fails with probability at most `(m^2 + 2m)/(p - 1)`, which calls for the 61-bit primes
at large `m`. The butterfly gives generic rank profile, for leading-minor certificates.

The sequence `S_i = U^T B^i V` (about `2N/b` steps of block width `b`, each one application of `B`, a local
projection and one all-reduce of `2 b_u b_v + 2` words) is kept on the root PE. The matrix Berlekamp-Massey step is
either divide and conquer (`BmMethod::DivideAndConquer`, the default: PM-basis [Giorgi, Jeannerod, Villard 2003] with
schoolbook, Karatsuba and three-prime NTT polynomial-matrix products, `O(b^(w-1) N log^2(N/b))`, column-blocked under
a memory budget, `WiedemannOpts::with_bm_memory`) or iterative (`BmMethod::Iterative`, about `4 b N^2` field
operations). Both give bitwise the same generator; `MatrixGenerator::popov` gives its column Popov form. Reading
rules: rank `= deg det F - v_x(det F)`, which after a full-length run is a lower bound on `rank A` for every seed and
equals it with high probability; the minimal polynomial is the largest invariant factor of `F`. Early termination
(`stable_steps > 0`) is opt-in and heuristic: such a rank is not a lower bound.

The distributed product `modp::dist::DistSpmv` runs over a `sparse::dist::DistCsr` (local column renumbering, ghost
runs, an nnz-balanced layout and repartition by one-sided gets), with `Transpose::ScatterAdd` for `A^T`.

## Determinism

Three tiers, stated per module in the rustdoc:

- **Tier 1, bitwise for a fixed configuration.** The same binary, PE count and layout give identical bits whatever
  the rayon thread count, the schedule or `par`, on every Lamellar backend, and across kill and resume. Why:
  - every local reduction sums fixed chunks (`VCHUNK = 8192` elements for vectors; fixed row chunks for Gram
    matrices) and adds the chunk sums in chunk order, so threads never change the order;
  - every global reduction is `TeamComm`'s left fold in PE order, which is the same algorithm on every backend (the
    library does not use a backend's native all-reduce);
  - the GEMM engine's bits do not depend on tiling or threads (above), and its kernel's fingerprint is in the
    checkpoint identity;
  - every control decision (step size, convergence, locking, restarts, errors) is made from reduced values that are
    bitwise identical on every PE, so all PEs take the same branches;
  - a resumed run starts from an exact checkpoint of the state, the cursor and the deterministic counters, at a
    boundary where products are re-formed, so it takes the same steps as the uninterrupted run.
- **Tier 2, within a tolerance across PE counts and machines.** Local partial sums depend on the block boundaries,
  and other machines may have another libm or GEMM kernel. For the Krylov propagator the tests bound
  `max |psi_P - psi_1| <= 1e-13 |psi|` for `tol <= 1e-10`; measured at most `3e-15` at 2-4 PEs on one and two nodes.
  Eigenvalues agree to the tolerance; linear solves to about `kappa(A) rtol`.
- **Tier 3, bitwise across PE counts**, holds where the arithmetic makes it possible:
  - `modp`: exact arithmetic, every random choice drawn from global indices, elimination ties broken by global index,
    integer all-reduces of 32-bit limbs; bitwise across PE counts, layouts, backends, machines and kill / resume;
  - `optim`: exact-slot reductions; bitwise across PE counts, owner maps, backends, threads and `par` on one machine
    type;
  - `CsrOperator` products: every row summed in global column order from zero, so `y = A x` is the same for any row
    split;
  - `allreduce_min_f32` / `allreduce_max_f32` and `allgatherv_u64`: exact.

  General floating-point tier 3 (binned or reproducible summation) is not provided in 0.1.

What was checked for this release: the harness's `all` digests (30 result hashes), the eigensolver and TSQR oracle
outputs (JSON and 29 eigenvector blocks) were bitwise equal between UCX and libfabric on 2 nodes, between a rayon pool
of 1 and of 4 threads per PE, and between the new and the old all-reduce defaults.

### SIMD kernels

The Krylov propagator (`KrylovOpts::simd`) and GMRES / FGMRES (`LinearOpts::simd`) sum their local dot products
and norms in a fixed SIMD lane order by default (`simd = true`). The other solvers use the default kernels.

| solver | `simd = true` (default) | `simd = true` without AVX2 (Krylov: AVX2 + FMA), or not x86_64 | `simd = false` |
|---|---|---|---|
| Krylov propagator | `avx2-fma`: AVX2 + FMA code | `off`: the default kernels | `off`: the default kernels |
| GMRES, FGMRES | `avx2`: AVX2 code, no FMA | `off` | `off` |

- Each variant is deterministic: the same bits for any thread count, `par` setting and machine. The portable model
  computes exactly the sums of the AVX2 code, so `lanes` equals `avx2` and `lanes-fma` equals `avx2-fma` bit for
  bit on every architecture.
- The variants give different bits from `off`. Measured against a double-double reference, they are never less
  accurate, and norms are 5-10x more accurate. `simd = false` reproduces the bits of the earlier kernels.
- The CPU is checked at run time. If AVX2 (or FMA, for the Krylov propagator) is missing, or the target is not
  x86_64, `simd = true` falls back to `simd = false`: the default kernels, with their bits and speed. Rank 0 then
  prints one warning; `LAMELLAR_SOLVERS_SIMD_WARNING=0` silences it. `stats.kernels` records `off`.
- The portable models of the lane sums (`lanes`, `lanes-fma`) compute the same bits as the AVX2 code on any CPU, but
  more slowly. They run only when `LAMELLAR_SOLVERS_SIMD` names them, for example to reproduce the SIMD bits on
  another machine. On x86_64 the FMA model calls `mul_add` once per term, a library call unless the build enables
  the `fma` target feature: measured end to end it ran 2.3-2.6x slower than the earlier kernels. The no-FMA model
  (`lanes`) ran at most 12% slower than `off`, and faster at some sizes.
- `LAMELLAR_SOLVERS_SIMD` = `off` | `lanes` | `avx2` | `lanes-fma` | `avx2-fma` overrides the options for every
  solver, including those without a `simd` option (for testing). Precedence: the environment variable, then the
  solver's `simd` option, then the default kernels.
- `stats.kernels` of a Krylov or linear solve records the variant that ran (`KernelVariant`). The dist-tests print
  it as a `CONFIG kernels krylov=... gmres=...` line before their `DIGEST` lines.
- The AVX2 code is one module, every `unsafe` block with a SAFETY comment. The crate's other `unsafe` is Lamellar
  array access in `comm::team` and `dist`, and the `matrixmultiply` call in `dense::gemm`. On other
  architectures only the portable model is compiled, and `simd = true` means the default kernels.

## Initial performance

These are **initial measurements** on a 0.9.x pre-release (Lamellar's release head before tagging), not tuned
benchmarks. Nodes: two 32-core AMD EPYC 7502 processors (64 cores, 8 NUMA domains), 256 GB of memory, one 100 Gb/s
InfiniBand (HDR100) port. Launch: `srun --mpi=pmi2 --cpu-bind=cores`, 16 PEs per node, static 2 GB Lamellar heap,
release build. Times are wall seconds of the solve as reported by the harness (maximum over the PEs); every run passed
its correctness check (exact eigenvalues to `3e-14`, `||Q^H Q - I||_F`).

### Eigensolvers and TSQR on two nodes

32 PEs, 16 per node × (`LAMELLAR_THREADS=1` + a rayon pool of 4 threads), 4 cores per PE. LOBPCG and ChFSI: the
16 smallest eigenpairs of the 7-point Dirichlet Laplacian on a 48×54×60 grid (155,520 rows), absolute tolerance
`1e-8` (`s1-bench <method> 48 54 60 16 2`). TSQR: `tsqr` + `form_q` of a real 8,388,608 × 64 matrix
(`s4-bench strong 8388608 64 r 3`). Five interleaved repetitions; ranges are min-max of the per-repetition medians.

| case | UCX (s) | libfabric (s) | with the pool built after the world (s) |
|---|---|---|---|
| LOBPCG, k = 16 | 4.84-4.94 | 4.89-4.93 | 11.98-12.04 |
| ChFSI, k = 16 | 0.462 | — | 0.605 |
| TSQR + form_q, 8,388,608 × 64 | 0.400-0.437 (376 GF/s at 0.367 s) | 0.399-0.402 | 1.16-1.17 |

The last column is the same binary logic with the rayon pool created after `LamellarWorldBuilder::build`, which
confines the pool to one core (see [Threads per PE](#threads-per-pe-the-rayon-pool-and-pe-shapes)). The ChFSI row and
the GF/s figure come from a separate three-round run on UCX.

### LOBPCG strong scaling and the all-reduce

LOBPCG, the 16 smallest eigenpairs of the 7-point Laplacian on 64×72×80 (368,640 rows, block 24, tolerance `1e-8`,
402 iterations), 16 PEs per node × `LAMELLAR_THREADS=4`, no rayon pool. Minimum of 2 repetitions (1 at 1024 PEs).
LOBPCG is dominated by small Gram all-reduces (576-5184 words, 13 calls per iteration before the change to the current 11),
so it measures the collective.

| PEs (nodes) | backend | flat reduce-scatter | node-aware (default) | fused, flat | node-aware + fused |
|---|---|---|---|---|---|
| 128 (8) | UCX | 11.64 | 8.44 | 8.44 | 7.10 |
| 128 (8) | libfabric | 11.17 | 8.38 | 8.27 | 7.10 |
| 512 (32) | UCX | 14.53 | 4.05 | 8.10 | 3.08 |
| 512 (32) | libfabric | 22.19 | 4.55 | 12.42 | 3.49 |
| 1024 (64) | UCX | 41.79 | 4.89 | 22.66 | 3.37 |
| 1024 (64) | libfabric | 138.7 | 7.62 | 42.98 | 4.91 |

- The earlier default (an all-gather of every contribution up to 4096 words, `CommOpts::legacy()`) took 17.9 s at 128
  PEs and 50.4 s at 512 PEs on UCX in a separate run.
- **Scaling.** From 128 to 512 PEs the node-aware path is 1.8-2.1x faster (46-52% parallel efficiency; 51-58% with
  the fused option). At 1024 PEs (360 rows per PE) it is 9-67% slower than at 512. Its gain at 1024 PEs is over the
  flat path (6.7-18x), not over fewer PEs.
- The node-aware runs in this table synchronised their rounds by team barriers. The release default synchronises them
  by epoch flags, with the same bits; at 256 PEs a node-aware call took 20-30% less time that way on UCX and about the
  same on libfabric.
- "Fused" is `LobpcgOpts::with_fused(true)` (experimental, 6 all-reduces per iteration; different round-off).

Per-call cost (`allreduce-bench`, UCX, µs per call, mean over the PEs, barrier-synchronised node path):

| words | path | 32 PEs | 128 PEs | 512 PEs | 1024 PEs |
|---|---|---|---|---|---|
| 0 | team barrier | 21 | 45 | 45 | 75 |
| 24 | binomial tree (epoch flags) | 51 | 131 | 250 | 383 |
| 576 | flat reduce-scatter | 179 | 979 | 2,679 | 9,711 |
| 576 | node-aware | 162 | 244 | 369 | 633 |
| 5184 | flat reduce-scatter | 234 | 1,151 | 3,204 | 11,879 |
| 5184 | node-aware | 628 | 752 | 899 | 1,186 |

At 2-4 hosts the node-aware path is slower for buffers of 2304 words or more (5184 words at 64 PEs: 667 against
380 µs), which is why `Auto` restricts it there.

### PE shape

One node, UCX, the same LOBPCG and ChFSI problems as the two-node table, TSQR strong on 4,194,304 × 64, and a
geometric-multigrid benchmark from `lamellar-pde` (255³, V(2,2)) for comparison. Median of 2-3 repetitions. Measured
before the node-aware all-reduce, with the rayon pool given the PE's cores.

| PEs × (Lamellar threads + rayon threads) | LOBPCG | ChFSI | TSQR | GMG |
|---|---|---|---|---|
| 16 × (4 + 0), the runtime-level shape | 17.0 | 0.665 | 1.10 | 5.09 |
| **16 × (1 + 4)** | **8.72** | 0.674 | **0.351** | **4.44** |
| 16 × (1 + 3) | 8.80 | 0.671 | 0.455 | 4.54 |
| 16 × (2 + 2) | 10.9 | 0.700 | 0.583 | 4.64 |
| 16 × (4 + 4), oversubscribed | 18.9 | 0.908 | 0.966 | 5.20 |
| 8 × (1 + 7) | 11.9 | 1.62 | 0.422 | 8.86 |
| 4 × (1 + 15) | 17.4 | 3.60 | 0.470 | 16.9 |
| 1 × (1 + 63) | 88.4 | 19.3 | 0.942 | 69.1 |

At 4 and 8 nodes (64 and 128 PEs at 16 per node), 8 × (1 + 7) took LOBPCG to 0.72-0.82x and 0.57-0.62x of the time of
16 × (1 + 4), on both backends, while ChFSI and GMG were 1.4-2.4x slower with it. This was measured before the
node-aware all-reduce and should be re-checked with it.

### Block Wiedemann's Berlekamp-Massey step

One node (64 cores, rayon on), `p = 2^61 - 1` (`Mersenne61`, three NTT primes), random sequences of the length a
full-length run produces (`2N/b + 2` terms), the BM step alone, median of 10 runs; peak RSS of the process, sequence
included.

| N | b | divide and conquer (s) | peak RSS (GB) |
|---|---|---|---|
| 10^5 | 8 | 4.5 | 0.21 |
| 10^5 | 32 | 13.8 | 0.53 |
| 10^6 | 8 | 49.7 | 1.64 |
| 10^6 | 32 | 129.1 | 4.21 |

The iterative method took 6.31 s at `N = 10^4`, `b = 8` (divide and conquer: 0.393 s) and 634 s at `N = 10^5`,
`b = 8`; it grows as `N^2`, divide and conquer close to `N log^2 N`. Both gave bitwise the same generator in every run.

## How to use it

### Dependency and features

```toml
[dependencies]
lamellar-solvers = { version = "0.1", features = ["lamellar"] }
lamellar = { version = "0.9.2", features = ["enable-ucx"] }
```

Inside the Lamellar repository, depend on it by path (`lamellar-solvers = { path = "../lamellar-solvers", ... }`).

| Feature | Default | What |
|---|---|---|
| `rayon` | yes | thread-parallel local kernels for every `par` option; `par` is off by default and a no-op without the feature; results never depend on it or on the thread count |
| `lamellar` | no | `TeamComm`, `dist`, the distributed parts of `sparse`; depends on `lamellar` 0.9.2 **without** default features |
| `modp` | no | `modp`; adds `num-bigint`, `num-integer`, `num-traits`, `sha2`; with `lamellar`, its distributed parts |

The library never selects a Lamellar backend or launcher. The application does, through Lamellar's features
(`enable-ucx`, `enable-libfabric`, `srun-launcher`, ...). The `dist-tests` package of this workspace is such an
application, with the features `ucx`, `libfabric`, `rofi` and `srun`. The SIMD kernels need no feature: they are
always built (see [SIMD kernels](#simd-kernels)).

### Quick start: Krylov propagation (serial)

The Rust blocks of this README are compiled as doctests of the `dist-tests` package
(`cargo test -p lamellar-solvers-dist-tests --doc`); the serial ones also run, the block that builds a
`LamellarWorld` is compiled only (`no_run`), and the distributed outline is not compiled.

```rust
use lamellar_solvers::c64;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::krylov::{self, DistOperator, HermitianOperator, KrylovOpts};

struct Chain(u64); // the open tight-binding chain (hopping 1)

impl DistOperator for Chain {
    fn global_len(&self) -> u64 { self.0 }
    fn local_range(&self) -> std::ops::Range<u64> { 0..self.0 } // serial: every row
}

impl HermitianOperator for Chain {
    type Error = std::convert::Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        for (i, yi) in y.iter_mut().enumerate() {
            let left = if i > 0 { x[i - 1] } else { c64::new(0.0, 0.0) };
            *yi = left + x.get(i + 1).copied().unwrap_or_default();
        }
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut psi = vec![c64::new(0.0, 0.0); 64];
    psi[32] = c64::new(1.0, 0.0);
    let opts = KrylovOpts::new(30, 1e-12);
    let out = krylov::evolve(&mut Chain(64), &mut SerialComm, &mut psi, &[0.5, 1.0], &opts, |_, _, _t, _psi| Ok(()))?;
    assert!(out.stats.counts.max_norm_drift < 1e-12);
    Ok(())
}
```

The crate-root rustdoc has this example as a doctest. The examples check against exact solutions (an XX / Heisenberg
chain in the full `2^L` space, and the 2D heat equation):

```sh
cargo run --release --example xx_chain -- 12
cargo run --release --example heat2d -- 64 48
```

### Quick start: a linear solve and eigenpairs (serial)

```rust
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::eigen::{self, EigOpts, Problem, ResidualTol};
use lamellar_solvers::linear::{self, Jacobi, LinearOpts, OpProps};
use lamellar_solvers::sparse::{CsrMatrix, CsrOperator};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The 1D Dirichlet Laplacian tridiag(-1, 2, -1), n = 50, rows with sorted columns.
    let n = 50;
    let mut a = CsrMatrix { nrows: n, ncols: n, indptr: vec![0], indices: Vec::new(), vals: Vec::new() };
    for i in 0..n {
        for (j, v) in [(i.wrapping_sub(1), -1.0), (i, 2.0), (i + 1, -1.0)] {
            if j < n {
                a.indices.push(j as u32);
                a.vals.push(v);
            }
        }
        a.indptr.push(a.indices.len() as u64);
    }
    let mut op = CsrOperator::serial(a, OpProps::SPD)?;

    // PCG with Jacobi
    let b = vec![1.0; n];
    let mut x = vec![0.0; n];
    let mut jac = Jacobi::new(&op)?;
    let sol = linear::cg(&mut op, &mut jac, &mut SerialComm, &b, &mut x, &LinearOpts::new(1e-10, 1000))?;
    assert!(sol.result.rel_res <= 1e-10);

    // The 4 smallest eigenpairs (Method::Auto: ChFSI); exact values 4 sin^2(k pi / (2 (n + 1)))
    let eig = eigen::solve(&mut SerialComm, &mut Problem::standard(&mut op), &EigOpts::new(4, ResidualTol::Absolute(1e-9)))?;
    for (k, v) in eig.result.values.iter().enumerate() {
        let s = ((k + 1) as f64 * std::f64::consts::PI / (2.0 * (n as f64 + 1.0))).sin();
        assert!((v - 4.0 * s * s).abs() < 1e-8);
    }
    Ok(())
}
```

### Quick start: rank mod p (serial)

The rank of an integer matrix mod `p` by block Wiedemann: a lower bound after a full-length run, equal to the rank
with high probability (elimination, `modp::elim`, gives a proven rank for matrices small enough to eliminate).

```rust
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::modp::field::Barrett31;
use lamellar_solvers::modp::wiedemann::{
    MinPolyOrRank, RankOperator, RankOperatorOpts, Target, WiedemannOpts, block_wiedemann,
};
use lamellar_solvers::sparse::CsrMatrix;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 4 x 5, rank 3: the last row is the sum of the first two.
    let rows: Vec<Vec<i32>> = vec![
        vec![1, 2, 0, 0, 1],
        vec![0, 1, 3, 0, 0],
        vec![0, 0, 0, 4, 1],
        vec![1, 3, 3, 0, 1],
    ];
    let f = Barrett31::new(998_244_353)?;
    let mut op = RankOperator::serial(CsrMatrix::from_dense(&rows, 5), f, RankOperatorOpts::default())?;
    let opts = WiedemannOpts::new(Target::Rank).with_seed(7);
    let out = block_wiedemann(&mut op, &mut SerialComm, &opts)?;
    let MinPolyOrRank::Rank { rank, .. } = out.result else { unreachable!() };
    assert_eq!(rank, 3);
    Ok(())
}
```

The `modp` module rustdoc has this example as a doctest (`cargo test --features modp`).

### Distributed use

The distributed form replaces `SerialComm` by `TeamComm` and gives the operator a `Halo` for its remote rows. The
operators in [`dist-tests/src/lib.rs`](dist-tests/src/lib.rs) (XX chain, XXZ chain, heat equation) are complete
examples. In outline (not compiled: `n`, `runs_read_by`, `MyOperator`, `opts`, `psi_block` and `times` stand for the
application's own):

```rust,ignore
// build the rayon pool here, before the world (next section)
let world = lamellar::LamellarWorldBuilder::new().build();
let team = world.team();
{
    let mut comm = TeamComm::new(&team)?;                       // collective
    let part = Partition::equal(n, team.num_pes())?;
    let me = team.team_pe_id()?;
    let plan = HaloPlan::build(&part, me, 0, 4, |rows| runs_read_by(rows))?;
    let halo = Halo::new_c64(&team, part, plan, HaloOpts::default())?;   // collective
    let mut op = MyOperator { halo, /* ... */ };                // apply: halo.with_published_c64(x, |p| ...)
    // impl DistOperator (global_len, local_range) and HermitianOperator (apply) for MyOperator
    let out = Evolver::new(opts)?.evolve(&mut op, &mut comm, &mut psi_block, &times, |op, comm, t, psi| Ok(()))?;
}   // drop the library objects before the world
```

- **Floating-point CSR**: `CsrOperator::from_local_rows` builds a row-distributed operator (one halo publication per
  product) that every linear solver and eigensolver accepts.
- **modp**: build a `sparse::dist::DistCsr` (from each PE's rows, or from a global matrix), a `modp::dist::DistSpmv`
  over it with `SpmvOpts::default().with_block(b).with_transpose(Transpose::ScatterAdd)`, then
  `RankOperator::new(spmv, RankOperatorOpts::default())`, and call `block_wiedemann` (or
  `block_wiedemann_checkpointed`) with a `TeamComm` on every PE. The tests in
  [`dist-tests/src/modp_tests.rs`](dist-tests/src/modp_tests.rs) are complete examples. Results are bitwise the same
  at every PE count.
- **TSQR**: `DistTallMat::from_local_rows` (collective), then `tsqr`, `tsqr_inplace`, `tsqr_r` or `tall_svd` with the
  communicator.

### Threads per PE: the rayon pool and PE shapes

**Build the rayon pool before the `LamellarWorld`.** Every `par` option runs on the caller's current rayon pool. When
other PEs share the node, `LamellarWorldBuilder::build` pins the PE's main thread to one core, and a thread inherits
the CPU mask of the thread that starts it, so a pool built after the world runs all its threads on that one core. It
cost 1.9-3.2x on the dense kernels at 16 PEs per node, 2.4-2.5x on LOBPCG and 2.7-2.9x on TSQR on two nodes (table
above), and 5.5x on LOBPCG and 9x on TSQR at 4 PEs × 16 threads. A pool built before the world keeps the cores the
launcher gave the process. The `solvers-dist` drivers build their global pool in `main`, before the world
(`dist-tests/src/pool.rs`):

```rust,no_run
fn main() -> Result<(), Box<dyn std::error::Error>> {
    rayon::ThreadPoolBuilder::new().num_threads(4).build_global()?;   // before the world
    let world = lamellar::LamellarWorldBuilder::new().build();
    // ... options with .with_par(true); kernels run on the global pool
    Ok(())
}
```

If a pool must be built later, record the process mask (`sched_getaffinity`) before the world is built and set it on
each pool thread in the pool's `start_handler`.

Recommended shapes on a 64-core node:

| code | PEs per node × threads | cores per PE |
|---|---|---|
| solvers and PDE (default) | 16 × (`LAMELLAR_THREADS=1` + a rayon pool of 4) | 4 |
| LOBPCG, or another all-reduce-bound run, at 4-8 nodes (per code, not a default; re-check with the node-aware all-reduce) | 8 × (`LAMELLAR_THREADS=1` + a rayon pool of 7) | 8 |
| runtime-level codes (active messages, RDMA) | 16 × `LAMELLAR_THREADS=4`, no rayon pool | 4 |

- With `LAMELLAR_THREADS=1` the main thread sleeps inside the pool's `install` while the pool computes and does the
  communication between kernels, so the pool gets all of the PE's cores. Do not run Lamellar worker threads
  (`LAMELLAR_THREADS` ≥ 2) on the cores of a rayon pool: idle workers spin, which cost 1.1-2.7x.
- Code that needs other PEs' active messages served while it computes (the id-list halo fetches, for example) gets
  them served only while it waits in the runtime with `LAMELLAR_THREADS=1`; give a Lamellar worker a core of its own
  if that matters.
- Launch with `srun --ntasks-per-node=<PEs> --cpus-per-task=<cores per PE> --cpu-bind=cores`. **`--cpu-bind=cores` is
  required**: it gives each PE its own cores before the process starts, and so to the pool built before the world.

### The distributed harness `solvers-dist`

The `dist-tests` package (`lamellar-solvers-dist-tests`, binary `solvers-dist`) is the distributed test and benchmark
harness. Every PE runs the same subcommands; each prints an agreed `PASS` / `FAIL` line on PE 0, and `DIGEST` lines
(bit-pattern hashes of results) for comparison across backends and processes.

```sh
# build (from lamellar-solvers/); add the backends you want
cargo build --release -p lamellar-solvers-dist-tests --features ucx,libfabric

# one node, 4 PEs, shared memory, through the built-in launcher
cargo run --profile release-dev -p lamellar-solvers-dist-tests -- all /tmp/solvers-ck -- --pes 4 --lamellae shmem
```

| subcommand | what |
|---|---|
| `all [DIR]` | the correctness suite: `fold tree node agree layout xx parts heat fail empty ckpt-inproc modp-spmv modp-wiedemann modp-fail modp-ckpt s2 lseda` (`DIR` for the checkpoint tests) |
| `fold`, `tree`, `node`, `agree`, `layout` | all-reduce order against the serial left fold, the tree and node-aware paths, agreement, layouts |
| `xx`, `heat`, `parts`, `fail`, `empty` | Krylov propagation against exact solutions, halo parts, error agreement, empty blocks |
| `ckpt-inproc DIR`, `ckpt DIR full\|die:K\|resume`, `ckpt-reuse DIR [ROUNDS]` | checkpoint and kill/resume across processes |
| `modp-spmv`, `modp-wiedemann`, `modp-fail`, `modp-ckpt DIR`, `modp-kill DIR full\|run\|resume` | distributed mod-p products, block Wiedemann, failures, checkpoints |
| `s2 [DIR]`, `s2-ckpt-rate DIR GB` | Riemannian L-BFGS: team results equal to the serial ones bitwise; checkpoint write rate |
| `lseda` | the f32 min / max all-reduce, the variable-length all-gather and the id-list halo fetches against serial oracles |
| `s1-bench chfsi\|lobpcg\|lanczos NX NY NZ K [REPS] [TOL]` | eigensolver benchmark: the `K` smallest eigenpairs of the 7-point Dirichlet Laplacian on `NX × NY × NZ`, checked against the exact eigenvalues (default tolerance `1e-8`) |
| `s4-bench weak\|strong ROWS N r\|c REPS [factors\|inplace]` | TSQR benchmark (rows per PE for `weak`, global for `strong`; real or complex) |
| `allreduce-bench [WORDS,..] [ITERS]` | per-call all-reduce cost of each `CommOpts` variant, and the team barrier |

The benchmarks print one line per repetition (`S1BENCH`, `S4BENCH`, `ARBENCH`) and a summary line. The
`s1-oracle`, `s4-oracle` and `s2-oracle` subcommands run external reference case files and are not needed to use the
crate.

**Launching with `srun`.** A process started as a task of a multi-task Slurm step is treated as already launched, so
the default build runs directly under `srun` (pick the PMI your site offers, here PMI2). Inside a 2-node allocation:

```sh
export LAMELLAR_BACKEND=ucx LAMELLAR_THREADS=1 S1_RAYON_THREADS=4
srun --mpi=pmi2 --kill-on-bad-exit=1 -N 2 --ntasks-per-node=16 --cpus-per-task=4 --cpu-bind=cores \
    target/release/solvers-dist s1-bench lobpcg 48 54 60 16 2

S4_RAYON_THREADS=4 srun --mpi=pmi2 --kill-on-bad-exit=1 -N 2 --ntasks-per-node=16 --cpus-per-task=4 --cpu-bind=cores \
    target/release/solvers-dist s4-bench strong 8388608 64 r 3
```

`--kill-on-bad-exit=1` makes one PE's failure end the job. Alternatively, run the binary inside the allocation with
launcher arguments after a second `--` (`solvers-dist all DIR -- --nodes 2 --pes 32 --lamellae ucx`), and Lamellar
starts `prterun` (or `srun` with `LAMELLAR_LAUNCHER=srun`).

**Environment variables.**

| variable | effect |
|---|---|
| `LAMELLAR_BACKEND` | the Lamellar backend (`ucx`, `libfabric`, `shmem`, ...) |
| `LAMELLAR_THREADS` | threads per PE, counting the main thread; 1 with a rayon pool |
| `LAMELLAR_HEAP_MODE`, `LAMELLAR_HEAP_SIZE` | the runtime's RDMA heap (the measurements used `static`, `2GB`) |
| `S1_RAYON_THREADS`, `S4_RAYON_THREADS`, `S2_RAYON_THREADS` | the harness's rayon pool per PE for `s1-*`, `s4-*`, `s2*` and `all` (default 1; `par` on above 1) |
| `S1_LOBPCG_FUSED=1` | `s1-bench lobpcg` with fused reductions |
| `LAMELLAR_SOLVERS_COMM_PROFILE=1` | per-phase all-reduce counters (`comm::profile`); `s1-bench` prints `S1PROF` and `S1HIST` lines |
| `SOLVERS_COMM=legacy`, `SOLVERS_COMM_NODE=0\|1`, `SOLVERS_COMM_TREE_MAX`, `SOLVERS_COMM_TREE_SYNC=flag\|barrier`, `SOLVERS_COMM_ALLGATHER_MAX` | the harness's `CommOpts` (experiments) |

### Checks

`ci/local-checks.sh` (same options as the runtime's; `--list` for the steps, `--only` / `--skip` to select) runs fmt,
build with and without default features, tests with and without rayon, the examples, clippy with `-D warnings` (also
on `dist-tests`), rustdoc with `-D warnings`, the 1-4 PE launched tests on shared memory (with the README's Rust blocks as doctests), a check that the runtime's
manifest and lock file are unchanged, and `cargo deny` if it is installed. `ci/two-node.sh <solvers-dist binary>
<ucx|libfabric|rofi_c> <shared directory> [threads per PE]` runs the 2-node checks on one backend inside a 2-node
allocation (the `all` suite at 2 and 4 PEs, kill/resume across processes, and a SIGKILL during block Wiedemann
followed by a resume) and writes digest files to compare across backends with `diff`.

The Berlekamp-Massey benchmark is an ignored test:
`BM_BENCH=bm BM_N=1e5,1e6 BM_B=8,32 cargo test --profile release-dev --features modp --lib -- --ignored --nocapture bench_bm`.

## Collective rules

These hold for every function documented as **collective** (all PEs call it or none):

- **Same calls everywhere.** Every PE of the team calls it, in the same order, with the same arguments except the
  PE-local blocks. The library makes every control decision from globally reduced values, which `Comm` makes
  bitwise identical on every PE.
- **All or none.** Before a collective function or callback returns an error, either every PE has completed all of
  the collective calls it would make on success, or no PE has made any. A failure seen on one PE only (I/O, a NaN in
  its block) is returned *after* that PE completed its collective calls. The library then agrees on the error, so
  that every PE returns: the failing PE with its error, the others with `Remote`.
- **One thread per PE.** On one PE, calls into a `Comm` or a `Halo` come from one thread at a time. Calling from
  inside `pool.install` is fine. Never call them from inside a Lamellar active message or async task.
- **Drop order.** Drop every object that holds a Lamellar array or team (`TeamComm`, `Halo`, operators owning
  them) on every PE before the `LamellarWorld`.

## Checkpoints

Krylov, the eigensolvers and L-BFGS (caller-driven): `Checkpointer` (collective) writes checkpoint `N` of every PE's
block, the cursor, the deterministic counts (and this PE's timings) and an optional application blob to a directory
shared by all PEs, from the solver's checkpoint callback (`evolve_resumable`, `eigen::solve_resumable`,
`minimize_resumable`). `load` returns `Fresh`, `NoValid` or `Resumed { start, app_state, .. }`; passing that `start`
continues the run bitwise, with `Outcome::resumed` set. `load_blocks_remap` resumes at another PE count.

modp (library-managed): `block_wiedemann_checkpointed` writes the iterate blocks, the counts and the root's sequence
(`seq.bin`, append-only, a CRC per record) under a `WiedemannCheckpoint`, bound to the operator identity
(`ModpOperator::ident`) and the options, and resumes from the latest valid record bitwise.

- `Slots::Two` (default) keeps the previous checkpoint until the new one is published: a crash at any point leaves a
  valid one. `Slots::One` needs space for one only; a crash during a write leaves none (`NoValid`).
- Every file carries its length and a CRC-32C; `LATEST` is written last; directories are fsynced after renames;
  stale temporary files are removed; a resumed run never reuses the number of an interrupted write.
- A checkpoint is refused, on every PE, unless the identity, PE count, layout, step-determining options, `VCHUNK`
  and output times all match.

## Memory per PE

- krylov: `16 (m + 1) L` bytes for the Krylov vectors (`L` = local length, including the caller's `psi`), plus `16 L`
  for a `Halo` publish array, plus `16 L` if the operator uses the default `local_energy`, plus `2 * 16 L` per call
  of the default `apply_block` (freed on return), plus the operator's own data.
- `TeamComm`: 2 MiB of reduce-scatter scratch, the tree's `2 (P + 1) 64 + 2` words, and on more than one host the
  node-aware scratch, `2 (g + 1) 8192` words for `g` PEs per host (2.2 MB at `g = 16`).
- `Halo`: `L * width` elements of publish array and `G * width` of ghost buffer (`G` the largest part's ghost rows).
- TSQR: the gather of `P n (n + 1) / 2` scalars, capped by `gather_max_words` (128 MiB per PE by default).
- modp: about `(2 + c) b` vectors of the operator's local length (`b` the block width), the halo of the distributed
  product, and on the root PE the sequence, `2 b N` residues for `N` steps, plus the Berlekamp-Massey working set
  (bounded by `bm_memory`; see the measurements above).

## Limitations

- Experimental: the API may change in 0.2.
- Bitwise reproducibility across PE counts is not provided for general floating-point reductions (tier 3); across
  machines, libm and the GEMM kernel may differ. GEMM uses one AVX2/FMA kernel on x86-64 (no AVX-512).
- Thick-restart Lanczos is a baseline: it is slow on closely spaced spectra and can miss copies of a degenerate
  eigenvalue beyond what its deflation restarts find. Its low-memory mode and adaptive reorthogonalisation are not
  provided (`Unsupported`).
- A general singular pencil is out of scope; a singular `B` needs `A(ker B) ⊆ ker B`.
- TSQR all-gathers the PE triangles, so the gathered size grows with `P n²`: up to about 64-128 columns stays under
  the cap at a few hundred PEs. It is measured only up to 32 PEs.
- The node-aware all-reduce needs the PEs of each host to form equal contiguous rank ranges (otherwise the flat path
  is used); on 2-7 hosts it is used for small buffers only.
- The id-list halo fetches run as active messages: with `LAMELLAR_THREADS=1` an owner serves them only while it waits
  in the runtime.
- Block Wiedemann ranks are lower bounds with high probability, not proofs; early termination is heuristic; with
  31-bit primes the failure bound is useless above `m` of about 4.6 × 10^4.

## References

- P.-A. Absil, R. Mahony, R. Sepulchre, *Optimization Algorithms on Matrix Manifolds*, Princeton University Press, 2008.
- E. Anderson et al., *LAPACK Users' Guide*, 3rd ed., SIAM, 1999 (`xGEQR2`, `xSTEQR`).
- L. Chen, W. Eberly, E. Kaltofen, B. D. Saunders, W. J. Turner, G. Villard, Efficient matrix preconditioners for
  black box linear algebra, Linear Algebra Appl. 343-344 (2002) 119-146.
- A. T. Chronopoulos, C. W. Gear, s-step iterative methods for symmetric linear systems, J. Comput. Appl. Math. 25
  (1989) 153-168.
- D. Coppersmith, Solving homogeneous linear equations over GF(2) via block Wiedemann algorithm, Math. Comp. 62 (1994)
  333-350.
- J. Demmel, L. Grigori, M. Hoemmen, J. Langou, Communication-optimal parallel and sequential QR and LU
  factorizations, SIAM J. Sci. Comput. 34 (2012) A206-A239.
- J. Demmel, K. Veselić, Jacobi's method is more accurate than QR, SIAM J. Matrix Anal. Appl. 13 (1992) 1204-1245.
- J. A. Duersch, M. Shao, C. Yang, M. Gu, A robust and efficient implementation of LOBPCG, SIAM J. Sci. Comput. 40
  (2018) C655-C676.
- S. C. Eisenstat, H. F. Walker, Choosing the forcing terms in an inexact Newton method, SIAM J. Sci. Comput. 17
  (1996) 16-32.
- P. Giorgi, C.-P. Jeannerod, G. Villard, On the complexity of polynomial matrix computations, ISSAC 2003, 135-142.
- M. R. Hestenes, Inversion of matrices by biorthogonalization and related results, J. SIAM 6 (1958) 51-90.
- U. Hetmaniuk, R. Lehoucq, Basis selection in LOBPCG, J. Comput. Phys. 218 (2006) 324-332.
- E. Kaltofen, G. Villard, On the complexity of computing determinants, Comput. Complexity 13 (2004) 91-130.
- A. V. Knyazev, Toward the optimal preconditioned eigensolver: locally optimal block preconditioned conjugate
  gradient method, SIAM J. Sci. Comput. 23 (2001) 517-541.
- M. Monagan, Maximal quotient rational reconstruction: an almost optimal algorithm for rational reconstruction,
  ISSAC 2004, 243-249.
- Y. Saad, Analysis of some Krylov subspace approximations to the matrix exponential operator, SIAM J. Numer. Anal. 29
  (1992) 209-228.
- Y. Saad, *Iterative Methods for Sparse Linear Systems*, 2nd ed., SIAM, 2003 (CG, GMRES, FGMRES, ILU(0)).
- R. B. Sidje, Expokit: a software package for computing matrix exponentials, ACM Trans. Math. Softw. 24 (1998)
  130-156.
- A. Stathopoulos, K. Wu, A block orthogonalization procedure with constant synchronization requirements, SIAM J. Sci.
  Comput. 23 (2002) 2165-2182.
- R. Thakur, R. Rabenseifner, W. Gropp, Optimization of collective communication operations in MPICH, Int. J. High
  Perform. Comput. Appl. 19 (2005) 49-66.
- H. A. van der Vorst, Bi-CGSTAB: a fast and smoothly converging variant of Bi-CG for the solution of nonsymmetric
  linear systems, SIAM J. Sci. Stat. Comput. 13 (1992) 631-644.
- P. S. Wang, A p-adic algorithm for univariate partial fractions, SYMSAC 1981, 212-217.
- K. Wu, H. Simon, Thick-restart Lanczos method for large symmetric eigenvalue problems, SIAM J. Matrix Anal. Appl. 22
  (2000) 602-616.
- Y. Zhou, Y. Saad, A Chebyshev-Davidson algorithm for large symmetric eigenproblems, SIAM J. Matrix Anal. Appl. 29
  (2007) 954-971.
- Y. Zhou, Y. Saad, M. L. Tiago, J. R. Chelikowsky, Self-consistent-field calculations using Chebyshev-filtered
  subspace iteration, J. Comput. Phys. 219 (2006) 172-184.

## Licence

See [LICENSE](LICENSE) and [DISCLAIMER](DISCLAIMER). To cite Lamellar, see the repository's `CITATION.cff`. See
[CHANGELOG.md](CHANGELOG.md) for the changes in each version.
