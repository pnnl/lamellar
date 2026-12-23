# Calling conventions (lamellar-solvers 0.1)

This file has two parts: the conventions of the two solver families side by side, and a template that an
application copies to record how it calls the library. The crate's rustdoc (crate root, "Conventions") remains the
authority.

## The two families side by side

| Topic | krylov (`f64` / `c64`) | modp (exact mod `p`) |
|---|---|---|
| Features | default (`rayon`); `lamellar` for distributed runs | `modp`; `modp` + `lamellar` for distributed runs. Every `par` option is a no-op without `rayon` and never changes results |
| Scalars | `c64` (= `num_complex::Complex<f64>`), `f64` reductions | `F: PrimeField` (`Barrett31`, `Mont64`, `Mersenne61`), integer reductions |
| Layout | `layout::DistOperator` (`global_len`, `local_range`; `local_len` provided): contiguous rows per PE in PE order. Checked at every collective entry, folded into its first agreement: `Shape { what: "layout", .. }` on the offending PE, `Remote` elsewhere; `check_layout` returns the `Partition` | same |
| Block layout | row-major `local_len x b`: element `(i, j)` at `i * b + j` | same |
| Operators | `HermitianOperator: DistOperator`: `apply` required; `apply_block` (default: the column loop over `apply`, which goes on after an error and returns the first), `local_energy` provided | `ModpOperator<F>: DistOperator`: `field`, `apply` required; `apply_block` (same default), `ident` provided |
| `apply_block` override | must be bitwise equal to the column loop; `check_apply_block` tests it; `apply_via_block` implements `apply` from a block kernel | same |
| Library operators | none (the application provides `H`) | `RankOperator::serial(a, f, RankOperatorOpts)`, `RankOperator::new(DistSpmv, RankOperatorOpts)` |
| Options | `KrylovOpts::new(m, tol).with_*()`, `validate()`; not `Copy`; functions borrow (`&opts`), `Evolver::new(opts)` takes it by value | `WiedemannOpts::new(target).with_*()`, `validate()`; `SpmvOpts`, `RankOperatorOpts`, `StructuredOpts` alike; functions borrow, constructors take by value. `BmMethod::DivideAndConquer` is the default, `Iterative` selectable (bitwise the same generator) |
| Entry points | `evolve`, `Evolver::evolve`, `Evolver::evolve_resumable` | `block_wiedemann`, `block_wiedemann_checkpointed`, `sequence`; local: `elim::*`, `cert::*`, `crt::*` |
| Returns | `Outcome<Cursor, KrylovStats>` (`result`, `stats`, `resumed`); `psi` in place | `Outcome<MinPolyOrRank, WiedemannStats>`; `sequence`: `Outcome<Option<BlockSequence>, ..>` (`Some` on the root) |
| Statistics | `counts: KrylovCounts` (deterministic `u64`, identical on every PE, checkpointed, `bitwise_eq`), `timings: KrylovTimings` (this PE's seconds) | `counts: WiedemannCounts` (`steps`, `applies`, `early`), `timings: WiedemannTimings` |
| Errors | `KrylovError<E> = SolverError<E, KrylovFailure>` | `ModpError<E> = SolverError<E, ModpFailure>` |
| Common variants | `InvalidOpts`, `InvalidInput`, `Shape { what, expected, got }` (`u64`), `Operator(E)`, `Callback`, `Checkpoint`, `Comm`, `Dist`, `Unsupported`, `Remote`, `Method(K)` | same |
| Operator-free functions | `SolverError<Infallible, K>`, widened with `widen()` | same (`DistSpmv::new`, `RankOperator::new`, `WiedemannCheckpoint::new`) |
| Collectives | all PEs or none; argument checks agreed before the first communicating call; one thread per PE; drop library objects before the `LamellarWorld` | same |
| Error agreement | after the argument checks, after each fallible `apply` (skipped for `Infallible`), after callbacks and checkpoint phases; the failing PE returns its error, the others `Remote` | same, once per `apply_block` call |
| Checkpoints | caller-driven: `Checkpointer` in the `ckpt` callback; `Resume::Resumed { start, .. }` gives the `Start { cursor, counts }` | library-managed: `block_wiedemann_checkpointed` with a `WiedemannCheckpoint` (iterate blocks, counts, `seq.bin`, operator identity); caller-driven: `sequence` with a `Start` |
| Resume refused unless | same identity, PE count, layout, step-determining options, `VCHUNK`, output times | same PE count and layout, prime, blocks, seeds, projection, operator identity |
| Element forms | `c64` everywhere | `F::Elem` only in operator calls and field-typed containers (never persisted, hashed, reduced by limbs or compared across fields); canonical `u64` residues at every boundary: results, cursors, checkpoints, certificates, `kernel_basis`; `to_canonical_slice` / `from_canonical_slice` convert |
| Determinism | tier 1 bitwise at a fixed configuration (also across Lamellar backends with `TeamComm`, thread counts, kill / resume); tier 2 within a tolerance across PE counts and machines; tier 3 not provided | exact, bitwise across threads, PE counts, layouts, backends, machines and kill / resume; seeds and the prime change results only in the Monte Carlo sense |
| Result status | numerical; `tol` is a target per step | a Wiedemann rank is a lower bound after a full-length run, heuristic after early termination; "proven" only from verified certificates |

## Template for applications

Copy the block below into the application's repository (e.g. `docs/LAMELLAR-SOLVERS.md`), fill in the brackets,
and delete what the application does not use. It records *how this application calls the library* and which
version it pins.

```markdown
# Calling conventions: lamellar-solvers in [application]

## Version
- lamellar-solvers: [0.1.0 | tag | commit] (Lamellar repository, directory lamellar-solvers/)
- lamellar (runtime): [0.9.x or commit]; Lamellar features enabled by this application: [enable-ucx / enable-libfabric / srun-launcher / none]
- lamellar-solvers features: [default (rayon) | lamellar | modp]
- Rust toolchain: [1.100.0]
- Build commands: [serial: cargo build --release -p ...; distributed: cargo build --release -p ... --features ...]

## Modules used
- [krylov: Evolver::evolve | evolve_resumable; Evolution::Unitary | Diffusive; Reorth::Full2 | Adaptive; ErrorEstimate::Leading | Guarded]
- [linalg::tridiag: ImplicitQl | own SymTridiagEigen impl: [name]]
- [comm: SerialComm | TeamComm | own Comm impl: [name, and why]]
- [layout: Partition::equal | from_offsets | from_local_rows; BlockLayout]
- [dist: HaloPlan, Halo<T> (T = [f64], width = [2 for c64]), gather_to_root]
- [checkpoint: Checkpointer (Slots::Two | One), write / load, or write_blocks / load_blocks with identity entries [..]]
- [modp: field [Barrett31 | Mont64 | Mersenne61], p = [..]; wiedemann::block_wiedemann | block_wiedemann_checkpointed | sequence; RankOperator (serial | over DistSpmv) | own ModpOperator; BmMethod [DivideAndConquer (default) | Iterative]; elim / cert / crt: [..]]

## Operator
- Type implementing `HermitianOperator` [or `ModpOperator<F>`]: [name, file]; `Error` = [type | Infallible]
- `DistOperator`: `global_len` = [..], `local_range` = [..] (contiguous, PE order; checked by the library at entry)
- `apply_block`: [default column loop | overridden; `check_apply_block` passes in [test]]
- Global dimension: [formula or parameter]; partition: [equal (ceil(n / P) rows) | offsets from ..]
- Hermitian: [how it is guaranteed / tested]
- `apply` is deterministic and makes the same collective calls on every PE: [yes; how]
- PE-local failures in `apply` are returned after `with_published` returns (all-or-none rule): [yes; which errors]
- `local_energy`: [default | overridden (row by row)]
- Halo geometry (`runs_of`): [what it returns]; `part_rows` = [value]; `gap` = [value]; `get_piece` = [value]

## Options
- m = [..], tol = [..] (absolute, per step), reorth = [Full2], estimate = [Leading], par = [false (default) | true inside `pool.install`], eigensolver = [ImplicitQl]
- [modp: WiedemannOpts target = [Rank | MinPoly], blocks = [b_u, b_v], seed = [..], max_steps = [..]; RankOperatorOpts precond = [Diagonal], precond_seed = [..]]
- Results read from `Outcome { result, stats, resumed }`: [which counts are logged; timings informational only]
- check_agreement = [off in production | on in tests]
- times: [how the output times are produced]; the run starts at t = 0

## Determinism expected
- Tier 1, bitwise across: thread counts and `par`, kill/resume with the same PE count, partition and binary, Lamellar backends at the same PE count (with TeamComm)
- Tier 2, not bitwise across PE counts or machines: agreement to [1e-13 relative, or the application's bound] checked by [test]

## Checkpoints
- Directory: [chosen by the application / run script; shared by all PEs]; slots: [Two | One]; interval: [CheckpointPolicy::every_seconds(..) | every_steps(..)]
- ident: [what is hashed]
- Application blob (`app.bin`): [contents and encoding; floats as exact bits]
- Resume: same ident, PE count, partition, options and times, else refused on every PE; start from t = 0 only on `Fresh` / `NoValid`
- Space: `Checkpointer::bytes_per_checkpoint` x [2 for Slots::Two]; checked by [where]

## Collective rules followed
- one thread per PE calls Comm / Halo: [yes]
- library objects dropped before the LamellarWorld: [yes; how they are scoped]

## Validation of this application against the library
- [the test or run that shows the library-based code reproduces the reference: names, tolerances, bitwise or not, job ids]

## Memory per PE
- 16 (m + 1) L bytes for the Krylov vectors (+ 16 L for the Halo publish array when distributed, + 16 L if the default local_energy is used, + 2 MiB TeamComm scratch) + [operator] + [runtime overhead measured]
```
