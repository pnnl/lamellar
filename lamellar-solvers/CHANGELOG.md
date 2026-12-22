# Changelog

## 0.1.0 (unreleased)

First release.

- `krylov`: Lanczos propagation (`Evolution::Unitary`, `Evolution::Diffusive`) with the leading-term error estimate
  (optionally guarded at `0.9 tau` and `0.75 tau`), bisection step control with a progress check, dense output,
  `Reorth::Full2` and `Reorth::Adaptive`, resumable runs (`evolve_resumable`, `Cursor`, `StepEnd`), statistics split
  into deterministic counters and timings, collective error agreement.
- `linalg::tridiag`: `ImplicitQl` (implicit QL with Wilkinson shifts, power-of-two prescaling, stable ordering) behind
  `SymTridiagEigen`.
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
  construction).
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
  0.3.11 (pinned).
- `comm`: `Comm::split` (provided; default `Unsupported`), implemented for `TeamComm` and `SerialComm`;
  `check_members`.
- `checkpoint`: `write_blocks_multi` / `load_blocks_multi` (several slices per block) and
  `CheckpointConfig::with_verify` (re-read before the previous slot is removed).

### API normalization (breaking, relative to the pre-release snapshots)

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
