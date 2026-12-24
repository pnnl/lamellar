# lamellar-solvers

> **Experimental.** This crate ships with the Lamellar 0.9.x repository and release tag as an experimental preview. Its API may still change, and it is not published on crates.io; the first crates.io release waits until the API is final.

Generic distributed numerical solvers built on [Lamellar](https://github.com/pnnl/lamellar). Version 0.1 has two
solver families with one set of calling conventions, and the communication, layout, halo and checkpoint
infrastructure they share. The same code runs serially (one process, with rayon threads) and distributed over a
Lamellar team.

- **krylov** (floating point, `f64` / `c64`): `psi(t) = exp(-i t H) psi(0)` (`Evolution::Unitary`) and
  `psi(t) = exp(-t A) psi(0)` (`Evolution::Diffusive`) for large matrix-free Hermitian operators, with a posteriori
  step control, dense output at requested times, full or adaptive reorthogonalization, and resumable runs
  (`Evolver::evolve_resumable`, `Cursor`). `linalg::tridiag` holds its tridiagonal eigensolver (implicit QL with
  Wilkinson shifts), behind the `SymTridiagEigen` trait so that an application can plug in another one.
- **modp** (feature `modp`; exact arithmetic mod word-size primes): ranks, minimal polynomials and kernels of large
  sparse integer matrices. Elimination (dense, structured), block Wiedemann (`block_wiedemann`) over the
  preconditioned `RankOperator` with the matrix Berlekamp-Massey step either divide and conquer (the default,
  `BmMethod::DivideAndConquer`: PM-basis over three-prime NTT products, O(b^w N log^2 N)) or iterative
  (`BmMethod::Iterative`, O(N^2 b) field operations; bitwise the same generator), the column Popov form of a
  generator (`MatrixGenerator::popov`), certificates (`matrix_id`, `matrix_id_dist`), CRT and rational
  reconstruction. Resumable Wiedemann runs (`block_wiedemann_checkpointed`, `WiedemannCheckpoint`) keep the
  sequence in an append-only, checksummed `seq.bin` and are bound to the operator's identity
  (`ModpOperator::ident`).

Shared infrastructure:

- `comm`: the `Comm` trait, `SerialComm`, and (feature `lamellar`) `TeamComm`, the crate's own fixed-order
  all-reduce: `f64` sums and `u64` sum / max / or, a left fold in PE order on every Lamellar backend.
  `check_agreement` verifies that every PE passed the same values.
- `layout`: `DistOperator` (an operator's row layout, the supertrait of both operator traits), `Partition`
  (arbitrary row offsets, or built collectively from each PE's row count), `BlockLayout`, `check_layout`.
- `dist` (feature `lamellar`): `HaloPlan` and `Halo<T>`, a halo exchange of rows of `width` elements of `T`
  through one Lamellar array, with bounded gets; `gather_to_root`.
- `checkpoint`: crash-safe checkpoint/restart of a distributed vector, the cursor and the statistics, with
  checksums and collective refusal of a mismatched checkpoint; `write_blocks` / `load_blocks` for other element types.
- `error` (`SolverError`, with the aliases `KrylovError` and `ModpError`) and `outcome` (`Outcome`, `Start`).

The calling conventions of both families are side by side in
[docs/CALLING-CONVENTIONS.md](docs/CALLING-CONVENTIONS.md). The scope, the numerical methods and every contract are
in the rustdoc (`cargo doc --open --features lamellar,modp`).

## Features

| Feature | Default | What |
|---|---|---|
| `rayon` | yes | thread-parallel local kernels (every `par` option, off by default: enable it inside `pool.install`); without the feature `par` is a no-op; results never depend on it or on the thread count |
| `lamellar` | no | `TeamComm`, `dist`; depends on `lamellar` 0.9.1 **without** default features |
| `modp` | no | `modp`; adds `num-bigint`, `num-integer`, `num-traits`, `sha2`; with `lamellar`, its distributed parts |

The library never selects a Lamellar backend or launcher. The application does, through Lamellar's features
(`enable-ucx`, `enable-libfabric`, `srun-launcher`, ...). The `dist-tests` package of this workspace is such an
application: it has the features `ucx`, `libfabric`, `rofi` and `srun`.

```toml
[dependencies]
lamellar-solvers = { version = "0.1", features = ["lamellar"] }
lamellar = { version = "0.9.1", features = ["enable-ucx"] }
```

## krylov

### Quick start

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

let mut psi = vec![c64::new(0.0, 0.0); 64];
psi[32] = c64::new(1.0, 0.0);
let opts = KrylovOpts::new(30, 1e-12);
let out = krylov::evolve(&mut Chain(64), &mut SerialComm, &mut psi, &[0.5, 1.0], &opts, |_, _, _t, _psi| Ok(()))?;
assert!(out.stats.counts.max_norm_drift < 1e-12);
```

(The crate-root rustdoc has this example as a doctest.) The examples check against exact solutions (an XX /
Heisenberg chain in the full `2^L` space, and the 2D heat equation):

```sh
cargo run --release --example xx_chain -- 12
cargo run --release --example heat2d -- 64 48
```

### Distributed

The operator reads remote rows through a `Halo` inside `apply`, and the propagator reduces through a `TeamComm`.
The operators in [`dist-tests/src/lib.rs`](dist-tests/src/lib.rs) (XX chain, XXZ chain, heat equation) are
complete examples. In outline:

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
    // impl DistOperator (global_len, local_range) and HermitianOperator (apply) for MyOperator
    let out = Evolver::new(opts)?.evolve(&mut op, &mut comm, &mut psi_block, &times, |op, comm, t, psi| Ok(()))?;
}   // drop the library objects before the world
```

## modp

### Quick start

The rank of an integer matrix mod `p` by block Wiedemann: a lower bound after a full-length run, equal to the rank
with high probability (elimination, `modp::elim`, gives a proven rank for matrices small enough to eliminate).

```rust
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::modp::field::Barrett31;
use lamellar_solvers::modp::wiedemann::{
    MinPolyOrRank, RankOperator, RankOperatorOpts, Target, WiedemannOpts, block_wiedemann,
};
use lamellar_solvers::sparse::CsrMatrix;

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
```

(The `modp` module rustdoc has this example as a doctest, run by `cargo test --features modp`.)

### Distributed

Build a `sparse::dist::DistCsr` (from each PE's rows, or from a global matrix), a `modp::dist::DistSpmv` over it
with `SpmvOpts::default().with_block(b).with_transpose(Transpose::ScatterAdd)`, then
`RankOperator::new(spmv, RankOperatorOpts::default())`, and call `block_wiedemann` (or
`block_wiedemann_checkpointed`) with a `TeamComm`, on every PE. The modp tests in
[`dist-tests/src/modp_tests.rs`](dist-tests/src/modp_tests.rs) are complete examples. Results are bitwise the same
at every PE count.

## Running the harness

Run the distributed test harness on one node with 4 PEs (shared memory), or inside a 2-node allocation:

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

**modp** results are exact and bitwise identical across thread counts and `par`, PE counts and layouts, Lamellar
backends, machines and kill / resume. Seeds, block sizes, the preconditioner and the prime change results only in
the Monte Carlo sense.

**krylov**, for a deterministic operator:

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
- The AVX2 code is the crate's only `unsafe`: one module, every block with a SAFETY comment. On other
  architectures only the portable model is compiled, and `simd = true` means the default kernels.

## Checkpoints

krylov (caller-driven): `Checkpointer` (collective) writes checkpoint `N` of every PE's block, the cursor, the
deterministic counts (and this PE's timings) and an optional application blob to a directory shared by all PEs, from
the `ckpt` callback of `evolve_resumable`. `load` returns `Fresh`, `NoValid` or `Resumed { start, app_state, .. }`;
passing that `start` (a `Start { cursor, counts }`) continues the run bitwise, with `Outcome::resumed` set.

modp (library-managed): `block_wiedemann_checkpointed` writes the iterate blocks, the counts and the root's sequence
(`seq.bin`, append-only) under a `WiedemannCheckpoint`, bound to the operator identity (`ModpOperator::ident`) and
the options, and resumes from the latest valid record bitwise. `sequence` with its `ckpt` callback and `Start` is the
caller-driven form. The same file protocol below applies to both.

- `Slots::Two` (default) keeps the previous checkpoint until the new one is published: a crash at any point leaves a
  valid one. `Slots::One` needs space for one only; a crash during a write leaves none (`NoValid`).
- Every file carries its length and a CRC-32C; `LATEST` is written last; directories are fsynced after renames;
  stale temporary files are removed.
- A checkpoint is refused, on every PE, unless the identity, PE count, layout, step-determining options, `VCHUNK`
  and output times all match.

## Memory per PE

krylov: `16 (m + 1) L` bytes for the Krylov vectors (`L` = local length, including the caller's `psi`), plus `16 L`
for a `Halo` publish array, plus `16 L` if the operator uses the default `local_energy`, plus `2 * 16 L` per call of
the default `apply_block` (freed on return), plus the operator's own data. `TeamComm` adds 2 MiB of scratch.

modp: about `(2 + c) b` vectors of the operator's local length (`b` the block width), the halo of the distributed
product, and on the root PE the sequence, `2 b N` residues for `N` steps (see the `modp` rustdoc).

## Status and versioning

0.1.0 is the first release, for Lamellar 0.9.x on stable Rust (1.100.0, `rust-toolchain.toml`). It is a separate
workspace in the Lamellar repository and does not change the runtime's dependencies. See [CHANGELOG.md](CHANGELOG.md)
and [docs/CALLING-CONVENTIONS.md](docs/CALLING-CONVENTIONS.md) (the conventions side by side, and a template that
records how an application calls the library).

## Checks

`ci/local-checks.sh` (same options as the runtime's; `--list` for the steps) runs fmt, build, tests with and without
rayon, the examples, clippy with `-D warnings`, rustdoc with `-D warnings`, the 1-4 PE launched tests, and checks
that the runtime's manifest and lock file are unchanged. `ci/two-node.sh` runs the 2-node checks on one backend.

## License

See [LICENSE](LICENSE) and [DISCLAIMER](DISCLAIMER). To cite Lamellar, see the repository's `CITATION.cff`.
