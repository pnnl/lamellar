# lamellar-solvers

Generic distributed numerical solvers built on [Lamellar](https://github.com/pnnl/lamellar). Version 0.1 provides
Krylov (Lanczos) time propagation for large matrix-free Hermitian operators, with the communication, layout, halo
and checkpoint infrastructure it needs. The same code runs serially (one process, with rayon threads) and
distributed over a Lamellar team.

- `krylov`: `psi(t) = exp(-i t H) psi(0)` (`Evolution::Unitary`) and `psi(t) = exp(-t A) psi(0)`
  (`Evolution::Diffusive`) with a posteriori step control, dense output at requested times, full or adaptive
  reorthogonalization, and resumable runs (`Evolver::evolve_resumable`, `Cursor`).
- `linalg::tridiag`: a symmetric tridiagonal eigensolver (implicit QL with Wilkinson shifts), behind the
  `SymTridiagEigen` trait so that an application can plug in another one.
- `comm`: the `Comm` trait, `SerialComm`, and (feature `lamellar`) `TeamComm`, the crate's own fixed-order
  all-reduce: `f64` sums and `u64` sum / max / or, a left fold in PE order on every Lamellar backend.
  `check_agreement` verifies that every PE passed the same values.
- `layout`: `Partition` (arbitrary row offsets, or built collectively from each PE's row count) and `BlockLayout`.
- `dist` (feature `lamellar`): `HaloPlan` and `Halo<T>`, a halo exchange of rows of `width` elements of `T`
  through one Lamellar array, with bounded gets; `gather_to_root`.
- `checkpoint`: crash-safe checkpoint/restart of a distributed vector, the cursor and the statistics, with
  checksums and collective refusal of a mismatched checkpoint; `write_blocks` / `load_blocks` for other element types.
- `modp` (feature `modp`): exact linear algebra over F_p: elimination, block Wiedemann (`block_wiedemann`) with the
  matrix Berlekamp-Massey step either iterative (O(N^2 b) field operations) or divide and conquer
  (`BmMethod::DivideAndConquer`, PM-basis over three-prime NTT products, O(b^w N log^2 N)), the column Popov form of a
  generator (`MatrixGenerator::popov`), certificates (`matrix_id`, `matrix_id_dist`), CRT; resumable Wiedemann runs
  (`WiedemannCheckpoint`) keep the sequence in an append-only, checksummed `seq.bin` and are bound to the operator's
  identity (`ModpOperator::ident`).

The scope, the numerical method and every contract are in the rustdoc (`cargo doc --open --features lamellar`).

## Features

| Feature | Default | What |
|---|---|---|
| `rayon` | yes | thread-parallel local kernels (`KrylovOpts::par`); results do not depend on the thread count |
| `lamellar` | no | `TeamComm`, `dist`; depends on `lamellar` 0.9.1 **without** default features |
| `modp` | no | `modp`; adds `num-bigint`, `num-integer`, `num-traits`, `sha2` |

The library never selects a Lamellar backend or launcher. The application does, through Lamellar's features
(`enable-ucx`, `enable-libfabric`, `srun-launcher`, ...). The `dist-tests` package of this workspace is such an
application: it has the features `ucx`, `libfabric`, `rofi` and `srun`.

```toml
[dependencies]
lamellar-solvers = { version = "0.1", features = ["lamellar"] }
lamellar = { version = "0.9.1", features = ["enable-ucx"] }
```

## Quick start

Serial (an XX / Heisenberg chain in the full `2^L` space, and the 2D heat equation, each checked against an exact
solution):

```sh
cargo run --release --example xx_chain -- 12
cargo run --release --example heat2d -- 64 48
```

Distributed: the operator reads remote rows through a `Halo` inside `apply`, and the propagator reduces through a
`TeamComm`. The operators in [`dist-tests/src/lib.rs`](dist-tests/src/lib.rs) (XX chain, XXZ chain, heat equation)
are complete examples. In outline:

```rust
let world = lamellar::LamellarWorldBuilder::new().build();
let team = world.team();
{
    let mut comm = TeamComm::new(&team)?;                       // collective
    let part = Partition::equal(n, team.num_pes())?;
    let me = team.team_pe_id()?;
    let plan = HaloPlan::build(&part, me, 0, 4, |rows| runs_read_by(rows))?;
    let halo = Halo::new_c64(&team, part, plan, HaloOpts::default())?;   // collective
    let mut op = MyOperator { halo, /* ... */ };                // apply: halo.with_published_c64(x, |p| ...)
    Evolver::new(opts)?.evolve(&mut op, &mut comm, &mut psi_block, &times, |op, comm, t, psi| Ok(()))?;
}   // drop the library objects before the world
```

Run the harness on one node with 4 PEs (shared memory), or inside a 2-node allocation:

```sh
cargo run --profile release-dev -p lamellar-solvers-dist-tests -- all /tmp/solvers-ck -- --pes 4 --lamellae shmem
cargo build --profile release-dev -p lamellar-solvers-dist-tests --features ucx
ci/two-node.sh target/release-dev/solvers-dist ucx <shared directory>
```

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

## Determinism

For a deterministic operator:

- **Tier 1, bitwise for a fixed configuration.** The same binary, PE count, partition and backend give identical
  bits, whatever the rayon thread count or `par` setting, including across kill and resume. Because `TeamComm` is
  the crate's own PE-order fold, this also holds **across Lamellar backends** at a fixed PE count (tested: shmem,
  UCX and libfabric at 2 and 4 PEs, on 1 and 2 nodes).
- **Tier 2, within a tolerance across PE counts and machines.** Local partial sums depend on the block
  boundaries, and other machines may have another libm. Documented bound, as tested: `max |psi_P - psi_1| <= 1e-13`
  relative to `|psi|`, for `tol <= 1e-10` (and at most about `N_steps * tol` if the step sequences differ). Measured
  in 0.1: at most 3e-15 at 2-4 PEs on one node and on 2 nodes.
- **Tier 3, bitwise across PE counts** (reproducible summation) is not provided in 0.1.

Every local reduction sums chunks of `VCHUNK = 8192` elements in chunk order; `VCHUNK` is recorded in checkpoints.

## Checkpoints

`Checkpointer` (collective) writes checkpoint `N` of every PE's block, the cursor, the deterministic statistics
and an optional application blob to a directory shared by all PEs, from the `ckpt` callback of `evolve_resumable`.
`load` returns `Fresh`, `NoValid` or `Resumed { cursor, stats, app_state, .. }`; resuming with that cursor continues
the run bitwise.

- `Slots::Two` (default) keeps the previous checkpoint until the new one is published: a crash at any point leaves a
  valid one. `Slots::One` needs space for one only; a crash during a write leaves none (`NoValid`).
- Every file carries its length and a CRC-32C; `LATEST` is written last; directories are fsynced after renames;
  stale temporary files are removed.
- A checkpoint is refused, on every PE, unless the identity, PE count, layout, step-determining options, `VCHUNK`
  and output times all match.

## Memory per PE

`16 (m + 1) L` bytes for the Krylov vectors (`L` = local length, including the caller's `psi`), plus `16 L` for
a `Halo` publish array, plus `16 L` if the operator uses the default `local_energy`, plus the operator's own data.
`TeamComm` adds 2 MiB of scratch.

## Status and versioning

0.1.0 is the first release, for Lamellar 0.9.x on stable Rust (1.100.0, `rust-toolchain.toml`). It is a separate
workspace in the Lamellar repository and does not change the runtime's dependencies. See [CHANGELOG.md](CHANGELOG.md)
and [docs/CALLING-CONVENTIONS.md](docs/CALLING-CONVENTIONS.md), a template that records how an application
calls the library.

## Checks

`ci/local-checks.sh` (same options as the runtime's; `--list` for the steps) runs fmt, build, tests with and without
rayon, the examples, clippy with `-D warnings`, rustdoc with `-D warnings`, the 1-4 PE launched tests, and checks
that the runtime's manifest and lock file are unchanged. `ci/two-node.sh` runs the 2-node checks on one backend.

## License

See [LICENSE](LICENSE) and [DISCLAIMER](DISCLAIMER). To cite Lamellar, see the repository's `CITATION.cff`.
