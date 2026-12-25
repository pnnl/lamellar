# Changelog

## 0.1.0 (2026-12-24, with Lamellar 0.9.2 "Stability and Performance")

**Experimental.** lamellar-solvers 0.1 is published on crates.io with Lamellar 0.9.2 as an experimental preview. Its
API may still change in 0.2.

### Rayon pool affinity

- **The `solvers-dist` drivers build their rayon pool before the world**, so its threads keep the PE's cores instead
  of the one core the world builder pins the main thread to (1.9-3.2x on dense kernels at 16 PEs per node). The
  README's new section on threads per PE states the rule and the recommended PE shapes.

### Faster vector kernels

- **The default local kernels of the Krylov, linear and time solvers (dot products, norms, `w -= sum_j c_j v_j`
  combinations) are faster, with the same bits.** They run for every solver without a `simd` option and with
  `simd = false`. They sweep up to four vectors per pass over each chunk
  of 8192 elements and four chunks side by side for one-vector reductions; every partial sum keeps its order (the
  differential tests compare every kernel bit for bit with the earlier code, special values included). Long vectors
  in blocks are offset against each other to avoid address aliasing, and fewer than eight vectors that do not fit in
  cache are swept one at a time as before. Measured on one node, 16 PEs x 4 threads, 10 interleaved runs per side:
  Krylov propagation (complex, 30 basis vectors) 0.72-0.80x of the earlier time at 2^19 - 2^23 elements per PE and
  just above, except 2^21 elements per PE (1.02x; the same with the earlier loop shapes, so not from the blocking);
  GMRES (real, restart 30) 0.71-0.75x at 2^21 and 5% above each power of two, 0.96x and 0.88x at 2^22 and 2^23. With
  these kernels all digests, oracle bits and two-node results are unchanged.
- **Changed default: the Krylov propagator and GMRES sum their local dot products and norms in a fixed SIMD lane
  order (`KrylovOpts::simd`, `LinearOpts::simd`, both new, default true). Their results change bitwise against the
  earlier kernels; `simd = false` reproduces the earlier bits exactly.** The Krylov propagator uses fused
  multiply-adds (`avx2-fma`), GMRES and FGMRES do not (`avx2`). The other solvers keep the default kernels.
  - The CPU is checked at run time. Without AVX2 (or FMA, for the Krylov propagator), and on targets other than
    x86_64, `simd = true` falls back to `simd = false`: the default kernels, with the earlier bits and their speed,
    recorded as `off`, with one warning on rank 0 (`LAMELLAR_SOLVERS_SIMD_WARNING=0` silences it). The portable
    models of the lane sums (`lanes`, `lanes-fma`: the bits of `avx2` and `avx2-fma` on any CPU, slower; on x86_64
    `lanes-fma` ran 2.3-2.6x slower than the earlier kernels) run only when `LAMELLAR_SOLVERS_SIMD` names them.
  - Accuracy is never worse than with the default kernels, measured against a double-double reference (norms are
    5-10x more accurate). The iteration counts and the step sequences of the end-to-end runs and of the dist-tests
    are unchanged. The solution vectors differ from the default kernels' by at most 6e-14 relative (Krylov) and
    6e-16 (GMRES).
  - Measured end to end against the earlier kernels (one node, 16 PEs x 4 threads, 10 interleaved runs per side):
    Krylov propagation (complex, 30 basis vectors) 0.64-0.79x of the earlier time with `avx2-fma`, GMRES(30)
    (real) 0.51-0.68x with `avx2`, at 2^19 - 2^23 elements per PE and 5% above each power of two. Against
    `simd = false` (the faster default kernels) that is 0.86-0.93x and 0.72-0.93x. Every run had the same
    iteration count with every variant.
  - Digests: 4 of the 30 solvers-dist digests change by default (`ckpt-final`, `heat2d`, `heisenberg-14`,
    `xx-chain`), and 3 of the 21 pde-dist digests. `LAMELLAR_SOLVERS_SIMD=off` gives the earlier digests exactly, at
    1 node and on 2 nodes with UCX and libfabric. `lanes` equals `avx2` and `lanes-fma` equals `avx2-fma` on every
    digest. The solver oracle suites pass in both modes with unchanged PASS / INFO / FAIL counts. Their bits are the
    same, except the Painlevé I boundary-value digest at 4 PEs (GMRES inside), which is new for the default.
  - `LAMELLAR_SOLVERS_SIMD` = `off` | `lanes` | `avx2` | `lanes-fma` | `avx2-fma` overrides the options for every
    solver (for testing). Precedence: the environment variable, then the solver's option, then the default kernels.
  - `KrylovStats::kernels` and `LinearStats::kernels` (new, `KernelVariant`) record the variant that ran, and
    `KrylovOpts::kernel_variant` / `LinearOpts::gmres_kernel_variant` give it in advance. The dist-tests print a
    `CONFIG kernels krylov=... gmres=...` line, which the two-node scripts keep in their digest files.
  - The SIMD code is always built; the `simd-kernels` feature is gone. The AVX2 code is one module, x86_64 only,
    every `unsafe` block with a SAFETY comment (the crate's other `unsafe` is Lamellar array access and the GEMM call). Other architectures compile only the portable model
    (`simd = true` means the default kernels there).

### Faster default all-reduce

- **`TeamComm`'s default all-reduce changed; the results are bitwise the same.** `CommOpts::default()` (and so
  `TeamComm::new`) now sends buffers of at most 64 words (`TREE_MAX`) by the binomial tree with epoch-flag
  synchronization (no barriers) and longer ones by the reduce-scatter and all-gather (`allgather_max` = 64, a new
  field). Before, every buffer up to 4096 words went by an all-gather (`P n` words fetched per PE, `P - 1` gets). Every path keeps the
  left fold in PE order. Measured (InfiniBand cluster, 16 PEs per node): LOBPCG on the 7-point Laplacian (n = 368,640,
  k = 16) 17.9 -> 10.6 s at 128 PEs and 50.4 -> 14.6 s at 512 PEs on ucx, 16.6 -> 11.2 s and 54.2 -> 25.5 s on
  libfabric. `CommOpts::legacy()` gives the old choice, and `CommOpts::tree()` keeps its old meaning (barrier sync, 4096 switch). A flag
  wait that lasts `DEFAULT_FLAG_TIMEOUT_S` (3600 s) returns `CommError::Runtime` on that PE (a barrier waited for
  ever). Each `TeamComm` also allocates the tree's scratch, `2 (P + 1) 64 + 2` words per PE.
- **The default all-reduce reduces by nodes when that is faster; the results are bitwise the same.** When the PEs
  of each host form equal contiguous rank ranges, buffers above `allgather_max` go by a two-level reduce-scatter and
  all-gather through one leader per host (`2 (N - 1)` inter-host gets per host instead of `2 (P - 1)` per PE), still
  the left fold in PE order. `CommOpts::node_aware` (new, `NodeAware::{Off, On, Auto}`, default `Auto`): with `Auto`
  every such buffer goes by nodes from `NODE_AWARE_HOSTS` (8) hosts on, and with 2-7 hosts only buffers of at most
  `NODE_AWARE_SMALL` (1152) words (the measured crossover). Measured (InfiniBand cluster, 16 PEs per node, the LOBPCG case
  above, against the flat reduce-scatter): 14.5 -> 4.0 s at 512 PEs and 41.8 -> 4.9 s at 1024 PEs on ucx, 22.2 ->
  4.6 s and 139 -> 7.6 s on libfabric. `TeamComm::new` exchanges host-name hashes once (one all-reduce of `4 P`
  words) and, on more than one host, allocates `2 (g + 1) 8192` words per PE for `g` PEs per host (2.2 MB at
  g = 16). `legacy()` and `tree()` keep it off.
- The node-aware rounds synchronize by 8-byte epoch flags instead of four team barriers (with the default
  `TreeSync::EpochFlag`; `TreeSync::Barrier` keeps the barriers): the writer of the announced data puts the epoch
  into the words of the PEs that read it next (a member to its leader, a leader to the other leaders or to its
  members), which wait on their own memory. Same bits. A flag wait that lasts the flag timeout returns
  `CommError::Runtime`. `g + 2 N + 1` more words of scratch per PE. At 256 PEs (16 hosts) a node-aware call takes
  20-30% less time than with the barriers on UCX and about the same on libfabric.
- **LOBPCG makes 11 all-reduces per iteration instead of 13, with the same bits.** The built-in Jacobi
  preconditioner's global maximum is computed once per shift `delta` instead of every iteration, and the
  orthonormality check before the Rayleigh-Ritz and the Rayleigh-Ritz projection share one all-reduce of
  `[S^H B S ; S^H A S]` (the A-Gram is recomputed when the check re-orthogonalises).
- `LobpcgOpts::fused` (experimental, default off; `with_fused`): 11 -> 6 all-reduces per LOBPCG iteration, with
  different round-off. Each `orth_against` + SVQB pair becomes one all-reduce of `[X^H B Q ; Q^H B Q]` with the Gram
  corrected to `Q^H B Q - G^H G`, and for `B = I` the second `pre_orth` pass takes its norms by Pythagoras (with an
  all-reduce fallback on cancellation); the orthonormality check before the Rayleigh-Ritz stays. S1 oracle: all
  cases pass; eigenvalues within 7e-10 relative of the unfused solver (3.5e-14 or less outside one case with a
  near-zero kernel cluster), iterations 6,563 -> 6,635 in total. With the node-aware all-reduce: 4.0 -> 3.1 s at
  512 PEs and 4.9 -> 3.4 s at 1024 PEs on ucx.
- `comm::profile` (experimental): per-phase all-reduce counters, off unless `LAMELLAR_SOLVERS_COMM_PROFILE=1`.

### Checkpoint fix

- **A resumed run no longer reuses the number of an interrupted write.** After a crash between creating
  `.step-N.tmp` and publishing `LATEST`, `load` / `load_blocks` (and `load_blocks_multi`, `load_remap` and the
  `load_time*` loads, which go through them) set the next number back to the loaded checkpoint's plus one, so the
  first write after the resume used `N` again: with `step-N` left by a crash between the two renames
  the publish failed on every file system ("File exists"); with `.step-N.tmp` left on a shared NFS directory, the
  root removed and re-created it and another node could still resolve the name to the removed directory
  ("No such file or directory" on that PE; the intermittent modp kill/resume failure of the two-node checks). The
  next number is now after every name present as well. The other PEs also open `dir` before they use names the root
  has just created, and every PE before a load (close-to-open revalidation of cached lookups on NFS).

### For lamellar-lseda: id fetches, f32 min / max, variable-length all-gather

- `dist`: `Published::start_fetch_ids` / `wait_ids` / `fetch_ids` fetch an explicit, sorted list of rows of the
  published vector without a `HaloPlan`, non-blocking: one batched load per owner PE (and piece of `get_piece`
  rows), all in flight at once, returned as an `IdsView` (`row`, `remote_row`, `ids`). A ticket not waited for is
  completed before the release barrier. Additive; `fetch_part` and `get` are unchanged.
- `dist`: `Published::start_fetch_rows` / `fetch_rows`, the row-granular form of `start_fetch_ids`
  (same ticket, `wait_ids` and `IdsView`) for the element types of the sealed trait `RowFetchElem` (`f32`, `f64`,
  `u32`, `u64`): one active message per owner and piece carries a `u32` local row offset per row, and the owner
  returns the rows back to back. `start_fetch_ids` sends one index per element, which costs 2-3x for rows of 2 f32
  (the UMAP layout's ghost rows). Additive; `start_fetch_ids` is unchanged.
- `comm`: provided `Comm` methods `allreduce_max_f32` / `allreduce_min_f32` (IEEE totalOrder, bitwise identical on
  every PE, one `allreduce_u64` of order-preserving keys) and `allgatherv_u64` (`AllGatherV` with per-rank offsets;
  one all-gather of the lengths and one `allreduce_sum`). Existing communicators get them unchanged; `TeamComm`'s
  transports are not touched.
- dist-tests: `lseda` subcommand (in `all`); `tests/collectives.rs` on simulated PEs.

### S4: TSQR, tall SVD, small dense kernels, entropy

- `tsqr`: deterministic distributed TSQR over `Comm`. Householder leaves, a canonical binary tree (per PE, then over
  the PE roots in PE order) and transport A (an all-gather of the packed triangles; every PE merges from the gathered
  buffer, so R is bitwise identical on every PE). Short or empty leaves and PEs merge by a dense QR of their real rows
  only, so the thin Q of a rank-deficient matrix stays orthonormal. `tsqr` (consumes A; the factors form or apply Q
  any number of times), `tsqr_inplace` (writes Q over A, no second block, no factors kept) and `tsqr_r` (R only, from
  a borrowed block); `TsqrFactors` with `form_q`, `form_q_into`, `apply_q`, `apply_qh`, `rows`, `q_cols`;
  `DistTallMat` and `TallRef` with the collective `from_local_rows`; `tall_svd` (`TallSvd` with optional U and V,
  `global_rows`, `cols`, `rank`, `null_space`, `u()`, `into_u()`). `TsqrOpts` and `TallSvdOpts` (`with_compute_u`)
  validate; `gather_max_words` gives `Unsupported` on every PE. `From<DenseError>` for `TsqrError`.
- `dense`: `Mat`, `MatRef`, `MatMut`; Householder `qr` / `qr_r`; one-sided Jacobi `svd` (power-of-two scaling,
  complex phase removal); Hermitian `eigh` and the values-only `eigvalsh` (same bits); `gram_smaller`. Zero and
  subnormal inputs give exact zeros; long reductions use fixed two-level partial sums (deterministic).
- `entropy`: `von_neumann`, `entropy_of_spectrum`, `relative_entropy` (`RelEntOpts`) with the Bregman divergence,
  `block_split`, `state_spectrum` (`SpectrumMethod`).
- `scalar`: the sealed `Scalar` trait (`f64`, `c64`).

API decisions (22 Dec; breaking only relative to the pre-release S4 snapshots):

- **`TsqrOpts::par` is off by default.** On by default, every PE started an all-core rayon pool and oversubscribed the
  node at 16 PEs per node. Turn it on (`with_par(true)`) inside `pool.install` with a pool sized for the PE.
  `TsqrFactors` keeps the setting, so `form_q` and `apply_q` follow it. Results do not depend on it.
- **`DistTallMat::local_mut` returns `MatMut`** (was `&mut [S]`; `local_mut().as_mut_slice()` is the old slice).
  New `Mat::as_mut`; `MatRef::as_slice` is public (`Some` for a contiguous view). New `DistTallMat::into_mat`.
- **Wide input (m < n) is trimmed to p = min(m, n) everywhere** (the economy shapes of LAPACK and numpy): R is
  `p x n` (`tsqr`, `tsqr_r`, `tsqr_inplace`, `TallSvd::r`); Q has p columns (`form_q`, `form_q_into`, `apply_q`
  takes `p x k`, `apply_qh` returns `p x k`, `tsqr_inplace` sets `a.cols = p`); `tall_svd` gives p singular values,
  U `local_rows x p` and V `n x p`. `null_space` still spans the whole null space (the complement of V is kept
  privately). For m >= n every path and every bit is unchanged.
- **`TallSvd::u()` / `into_u()`** view or move this PE's rows of U without a copy.
- **`tsqr::RANK_RTOL = 1e-11`** names the relative cutoff of the reference analysis. It is not a default: pass
  `RankTol::Relative(RANK_RTOL)`.

Fixes (found in review and by the oracle and S1 runs before any release):

- `RankTol::Roundoff` uses machine epsilon, `max(m, n) eps sigma_1` (numpy's `matrix_rank` rule; it used `u = eps / 2`).
- `TallSvd::rank` and `null_space` validate the tolerance (`RankTol::validate`) and return `Result`: a NaN, negative or
  infinite `Relative` / `Absolute` tolerance is `InvalidOpts` (NaN gave rank 0, negative rank n).
- `entropy::block_split` rejects non-finite blocks with `NonFinite` (a NaN gave `S_a = 0` and `Ok`).
- `dense::svd` treats negligible Jacobi columns as zero (`|a_j| < u max_k |a_k|`, cf. de Rijk; Demmel and Veselic):
  rank-deficient square input (exact zero rows) no longer overflows into infinite U and V; singular values below
  `u sigma_1` are returned as exactly 0. It also returns `NonFinite { what: "svd output" }` if any output is not
  finite (a finite input with `|A|_2 > f64::MAX`).
- The tridiagonal eigensolver (`linalg::tridiag::ImplicitQl`, which `krylov` uses, and the values-only path of
  `dense::eigvalsh`) follows LAPACK `xSTEQR`. It splits into unreduced blocks, scales a block whose norm is outside
  `[SSFMIN, SSFMAX]` by a power of two, runs QL or QR per block from its smaller end (graded blocks converge from the
  small end), deflates by the relative test `e^2 <= u^2 |d_m| |d_m+1| + safmin`, and solves 2x2 blocks directly. The
  sweep budget is `max_iter_per_eigenvalue * n` in all (default `30 n`), not 30 per eigenvalue. `dense::eigh` no longer
  returns `NoConvergence` on the Rayleigh-Ritz and search-direction Gram matrices of a block eigensolver with tens of
  eigenvalues at rounding level (32 recorded cases, d = 49 to 180), whose
  first eigenvalue needs up to 55 sweeps. Every other result moves by a few ulp of `|T|`.
- `dense::eigh` and `eigvalsh` fall back to cyclic Jacobi (crate-internal, `d <= 300`, relative threshold of Demmel and
  Veselic) if the tridiagonal iteration still does not converge. Both take the same path, so their eigenvalues have
  the same bits.

### Contents of the first release

First release.

- `scalar`, `seed`: the sealed `Scalar` trait for `f64` and `c64`; counter-based SplitMix64 streams (uniform,
  normal) that do not depend on the decomposition.
- `linear`: `LinearOperator<S>` (with `apply_block`), `OpProps`, `Shifted`, the `Identity` and `Jacobi`
  preconditioners, and the solvers CG (classic, and single-reduction Chronopoulos-Gear), COCG, GMRES (CGS2 or MGS,
  right preconditioning), FGMRES(m) and BiCGSTAB, with collectively agreed errors.
- `nonlinear`: inexact Newton-Krylov (`newton_krylov`) with Eisenstat-Walker forcing and its safeguards,
  backtracking and nonmonotone line searches, Jacobian-free products, a caller-built preconditioner rebuilt every
  `precond_lag` iterations and resumable runs; `continuation()` in a scalar parameter with a constant or secant
  predictor and step control.
- `time`: fixed-step integrators for `du/dt = F_E(t, u) + F_I(t, u)`: the resumable θ-method (its inner solver chosen
  from the operator's properties), RK4, and leapfrog and Newmark for `u'' = -K u + f` (bitwise resume, energy
  monitor); `time::compare` runs Crank-Nicolson and the Lanczos propagator side by side.
- `eigen`: block eigensolvers for the lowest (or highest) eigenpairs and the numerical kernel of a Hermitian operator
  or a pencil `A x = lambda B x` with `B` Hermitian positive (semi)definite: Chebyshev-filtered subspace iteration
  (`Method::ChFsi`, which `Method::Auto` picks for standard problems), LOBPCG and thick-restart Lanczos, over `f64`
  and `c64`. A pencil of two `CsrOperator`s whose `B` has small diagonal blocks is reduced to a standard problem
  first. The caller states the residual tolerance, and returned pairs are verified with fresh products. Results are
  bitwise the same across thread counts, backends and kill-and-resume (`solve_resumable`) at the same PE count.
- `sparse`: `CsrMatrix` over small integers or field elements and (feature `lamellar`) its row distribution over a
  team; compiled with the `modp` feature in 0.1.
- `krylov`: Lanczos propagation (`Evolution::Unitary`, `Evolution::Diffusive`) with the leading-term error estimate
  (optionally guarded at `0.9 tau` and `0.75 tau`), bisection step control with a progress check, dense output,
  `Reorth::Full2` and `Reorth::Adaptive`, resumable runs (`evolve_resumable`, `Cursor`, `StepEnd`), statistics split
  into deterministic counters and timings, collective error agreement.
- `linalg::tridiag`: `ImplicitQl` (implicit QL / QR with Wilkinson shifts, power-of-two block scaling, stable ordering) behind
  `SymTridiagEigen`.
- `linear::mg`: the V-cycle driver: `Level` (object-safe: apply, smooth with the pre/post flag, restrict,
  prolong_add, coarse_len), `Hierarchy`, `Multigrid` (a fixed `Preconditioner`; `MgOpts` pre/post/coarse sweeps and
  an HPD declaration checked against the levels), `MgCounts`.
- `linear::BlockIlu0`: ILU(0) of each PE's diagonal block of a `CsrMatrix` (ghost columns dropped, no
  communication), a fixed `Preconditioner` for GMRES and a smoother for monotone discretizations.
- `comm`: `Comm`, `SerialComm`, `TeamComm` (feature `lamellar`): the crate's own fixed-order all-reduce by gets, a left
  fold in PE order, with all-gather up to 4096 words and reduce-scatter plus all-gather above; `f64` sum and `u64`
  sum / max / or on the same path; `check_agreement`, `broadcast_u64`, `any_failed`, `any_of`.
- `layout`: `Partition` (arbitrary offsets, `from_local_rows`), `BlockLayout`.
- `dist` (feature `lamellar`): `HaloPlan`, `Halo<T>` with a configurable row width, `with_published`, bounded gets,
  `gather_to_root`.
- `checkpoint`: two-slot and one-slot protocols, CRC-32C and lengths on every file, times and options hashes,
  `VCHUNK` in the manifest, `LATEST` written last, directory fsync, stale temporary cleanup, shared-directory check,
  collective refusal; `write_blocks` / `load_blocks` for other element types.
  `for_region_map` (an operator that is its own `RegionMap`, such as a grid layout: its identity and regions in one
  construction). Time runs: `for_time` / `write_time` / `load_time` / `load_time_remap` with `TimeResume`
  (the identity is the options without `par`, and the times); second-order runs through `write_time2` /
  `load_time2` / `load_time2_remap`, `(u, v)` as one block of `[S; 2]`. `BlockElem` for arrays `[T; K]` of the
  scalar element types (tag: the scalar's in the low 32 bits, `K - 1` in the high 32; a scalar is `K = 1`, so older
  checkpoints read unchanged). `BlockElem` no longer requires `Default`.
- `modp` (feature `modp`): block Wiedemann with `BmMethod::Iterative` and `BmMethod::DivideAndConquer` (PM-basis with
  schoolbook, Karatsuba and three-prime NTT polynomial-matrix products; bitwise equal to the iterative generator),
  `MatrixGenerator::popov` (column Popov form), `matrix_id_dist` (the distributed `MatrixId`, equal to `matrix_id`
  for every layout), `ModpOperator::ident` and `OperatorIdent`, `WiedemannCheckpoint` bound to the operator identity
  with the sequence in an append-only `seq.bin` (CRC-32C per record, a chained CRC in the manifest, a torn tail
  truncated on resume). The D&C products split their columns into blocks under a memory budget
  (`WiedemannOpts::bm_memory`, `with_bm_memory`; 0 = three quarters of the root's available memory) and fail
  collectively with `Shape` before a large allocation if even one column cannot fit; results never depend on it.
- `optim`: Riemannian L-BFGS on products of Stiefel manifolds over `f64` / `c64` (`StiefelProduct`, `Factor`,
  `minimize`, `minimize_resumable`, `LbfgsOpts`): per-factor metric weights, pieces split at `SLOT_ROWS` with an owner
  map, exact-slot reductions (results bitwise independent of the PE count, owner map, backend, threads and `par` on one
  machine type), `Polar` / `Qr` retractions with exact curve derivatives, Armijo (halving, interpolation) and weak
  Wolfe searches, nonmonotone reference, approximate-Wolfe noise regime (`Stop::NoiseFloor`), gradient floor
  (`Stop::GradientFloor`), Newton-Schulz re-orthonormalisation, `Projected` / `Embedded` pairs, an f32 history, and
  `LbfgsCheckpoint` (x only with a recorded warm restart, or full for a bitwise resume). GEMM by `matrixmultiply`
  0.3.
- `comm`: `Comm::split` (provided; default `Unsupported`), implemented for `TeamComm` and `SerialComm`;
  `check_members`.
- `checkpoint`: `write_blocks_multi` / `load_blocks_multi` (several slices per block) and
  `CheckpointConfig::with_verify` (re-read before the previous slot is removed).
- `dense`: `matrixmultiply` is required as `0.3.11` (any compatible 0.3 release) instead of exactly `=0.3.11`; the
  GEMM kernel identifier in the eigensolver and optimiser checkpoint identities is now a fingerprint of the kernel's
  result bits on the machine (`matrixmultiply-0.3-noavx512-<16 hex digits>`), so a resume built with a kernel that
  gives other bits is refused. The exact pinned set is at the tag `solvers/pinned-dependencies-bit-identical`.

#### API normalization (breaking, relative to the pre-release snapshots)

Both families now share one set of conventions (see `docs/CALLING-CONVENTIONS.md`). For code written against an
earlier snapshot:

- **Errors.** One enum `SolverError<E, K>` (`error` module); `KrylovError<E>` and `ModpError<E>` are aliases with
  `KrylovFailure` / `ModpFailure` under `Method(K)`. Shape errors are `Shape { what, expected: u64, got: u64 }`
  everywhere (`DistError::LengthMismatch` and `ElimError`/`OperatorError` widths become `Shape`; `OperatorError::Width`
  removed). `DistError::Remote` added. Operator-free constructors return `SolverError<Infallible, K>` (`widen()`).
- **Returns.** Collective solvers return `Outcome { result, stats, resumed }` (`#[must_use]`): `evolve`,
  `Evolver::evolve`, `evolve_resumable` (`Outcome<Cursor, KrylovStats>`), `block_wiedemann`,
  `block_wiedemann_checkpointed` (was `block_wiedemann_resumable`), `sequence`.
- **Statistics.** `KrylovStats { counts: KrylovCounts, timings: KrylovTimings }` (counters `u64`, compared with
  `bitwise_eq`); `WiedemannStats { counts: WiedemannCounts, timings: WiedemannTimings }` (the unused butterfly timing
  field is dropped). `StepEnd` / `SequenceStep` give `counts()` and `cursor()`.
- **Resume.** `start` is `Option<Start<Cursor, KrylovCounts>>` (krylov) or `Option<Start<SequenceCursor,
  WiedemannCounts>>` (modp); `Resume::Resumed { start, app_state, step }` replaces `{ cursor, stats, .. }`.
  `SequenceCursor::new(step, x, terms)`. Checkpoint files keep their keys: older checkpoints still load.
- **Options.** Option types are no longer `Copy`, have `with_*` builders for every field and `validate()`, and are
  borrowed by solver functions (`krylov::evolve(.., &opts, ..)`) and taken by value by constructors.
  `WiedemannOpts::left` is renamed `projection`. **`BmMethod::DivideAndConquer` is the default**
  (`BmMethod::Iterative` stays selectable; both give bitwise the same generator).
- **Operators.** `HermitianOperator` and `ModpOperator` require `apply` and provide `apply_block` (row-major
  `local_len x b`; the default is the column loop over `apply`). `apply_via_block` and `check_apply_block` are public.
  `RankOperator` implements `apply` and accepts any block width.
- **Layout.** `DistOperator { global_len, local_range, local_len }` is the supertrait of both operator traits
  (replaces `HermitianOperator::local_len` and `ModpOperator::global_len` / `local_range`). Every collective entry
  checks the layout on every PE (`Shape { what: "layout", .. }`); `check_layout` is public.
- **RankOperator.** `RankOperator::serial(a, f, RankOperatorOpts)` and `RankOperator::new(spmv, RankOperatorOpts)`
  (`precond`, `precond_seed`, `width`, `par`) replace the positional arguments; the identity params read
  `precond_seed=`.
- **Checkpoints (modp).** `WiedemannCheckpoint::new` takes no identity string: the identity is the operator's
  (`ModpOperator::ident` / `OperatorIdent`), and an operator without one is `Unsupported`.
- **Elements.** `elim::kernel_basis` returns canonical `Vec<Vec<u64>>`; `PrimeField::to_canonical_slice` /
  `from_canonical_slice` added. `kernel_certificate` returns `KernelResult { rank, rank_cert, kernel_cert }` (was a tuple).
- `#[must_use]` on `Outcome`, `Partition`, `Start::new`, `SequenceCursor::new`, `check_apply_block` and the option
  types.
- **Time monitor.** `TimeCounts::norm0` and `max_norm_drift` are renamed `monitor0` and `max_monitor_drift`, and the
  new `TimeCounts::monitor: Option<Monitor>` says what they track (`Monitor::Norm` for the first-order schemes,
  `Monitor::Energy` for `run_second_order`). The time state keys become `tcnt_monitor`, `tcnt_monitor0` and
  `tcnt_max_monitor_drift`; `parse_state` still reads the old `tcnt_norm0` / `tcnt_max_norm_drift`.
- **`par` off by default.** Every option with a `par` field or builder (`KrylovOpts`, `LinearOpts`, `TimeOpts`,
  `NewtonOpts`, `Jacobi`, `SpmvOpts`, `WiedemannOpts`, `RankOperatorOpts`, the elimination options, and lamellar-pde's
  `StencilOperator`) now defaults to `false`: rayon on top of a node full of Lamellar PEs oversubscribes the cores.
  Enable it inside `pool.install`. Results do not change (they never depend on `par`).
