# Calling conventions: template for applications (lamellar-solvers 0.1)

Copy this file into the application's repository (e.g. `docs/LAMELLAR-SOLVERS.md`), fill in the brackets, and delete
what the application does not use. It records *how this application calls the library* and which version it pins;
the crate's README and rustdoc remain the authority.

```markdown
# Calling conventions: lamellar-solvers in [application]

## Version
- lamellar-solvers: [0.1.0 | tag | commit] (Lamellar repository, directory lamellar-solvers/)
- lamellar (runtime): [0.9.x or commit]; Lamellar features enabled by this application: [enable-ucx / enable-libfabric / srun-launcher / none]
- lamellar-solvers features: [default (rayon) | lamellar]
- Rust toolchain: [1.100.0]
- Build commands: [serial: cargo build --release -p ...; distributed: cargo build --release -p ... --features ...]

## Modules used
- [krylov: Evolver::evolve | evolve_resumable; Evolution::Unitary | Diffusive; Reorth::Full2 | Adaptive; ErrorEstimate::Leading | Guarded]
- [linalg::tridiag: ImplicitQl | own SymTridiagEigen impl: [name]]
- [comm: SerialComm | TeamComm | own Comm impl: [name, and why]]
- [layout: Partition::equal | from_offsets | from_local_rows; BlockLayout]
- [dist: HaloPlan, Halo<T> (T = [f64], width = [2 for c64]), gather_to_root]
- [checkpoint: Checkpointer (Slots::Two | One), write / load, or write_blocks / load_blocks with identity entries [..]]

## Operator
- Type implementing `HermitianOperator`: [name, file]; `Error` = [type | Infallible]
- Global dimension: [formula or parameter]; partition: [equal (ceil(n / P) rows) | offsets from ..]
- Hermitian: [how it is guaranteed / tested]
- `apply` is deterministic and makes the same collective calls on every PE: [yes; how]
- PE-local failures in `apply` are returned after `with_published` returns (all-or-none rule): [yes; which errors]
- `local_energy`: [default | overridden (row by row)]
- Halo geometry (`runs_of`): [what it returns]; `part_rows` = [value]; `gap` = [value]; `get_piece` = [value]

## Options
- m = [..], tol = [..] (absolute, per step), reorth = [Full2], estimate = [Leading], par = [true], eigensolver = [ImplicitQl]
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
