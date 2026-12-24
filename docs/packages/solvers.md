---
title: lamellar-solvers
parent: Packages
nav_order: 1
---

# lamellar-solvers

Generic distributed numerical solvers on Lamellar. The same code runs serially (one process, with rayon
threads) and distributed over a Lamellar team.
{: .fs-5 .fw-300 }

Source: [`lamellar-solvers/`](https://github.com/pnnl/lamellar/tree/master/lamellar-solvers) ·
API: [docs.rs/lamellar-solvers](https://docs.rs/lamellar-solvers) (from the 0.9.2 release) ·
[CHANGELOG](https://github.com/pnnl/lamellar/blob/master/lamellar-solvers/CHANGELOG.md)

{: .note }
Experimental. The API may still change.

## Solver families

- **krylov** (`f64` / complex `f64`): time evolution `exp(-i t H) psi` and `exp(-t A) psi` for large
  matrix-free Hermitian operators, with a posteriori step control, dense output at requested times, full or
  adaptive reorthogonalization, and resumable runs.
- **modp** (feature `modp`; exact arithmetic modulo word-size primes): ranks, minimal polynomials and kernels
  of large sparse integer matrices, by elimination or block Wiedemann, with certificates, CRT and rational
  reconstruction, and checkpointed Wiedemann runs.

## Shared infrastructure

- `comm`: a `Comm` trait with a serial implementation and (feature `lamellar`) `TeamComm`, a fixed-order
  all-reduce, so reductions give the same bits on every backend.
- `layout`: row layouts of distributed operators and partitions.
- `dist` (feature `lamellar`): halo exchange of rows through a Lamellar array, and gather to a root PE.
- `checkpoint`: crash-safe checkpoint and restart of distributed vectors, with checksums.

The calling conventions of both families are compared side by side in
[docs/CALLING-CONVENTIONS.md](https://github.com/pnnl/lamellar/blob/master/lamellar-solvers/docs/CALLING-CONVENTIONS.md).

## Using it

| Feature | Default | What |
|---|---|---|
| `rayon` | yes | Thread-parallel local kernels; results do not depend on the thread count |
| `lamellar` | no | Distributed parts (`TeamComm`, `dist`) |
| `modp` | no | The exact-arithmetic family |

```sh
cargo add lamellar-solvers --features lamellar
cargo add lamellar --features enable-ucx      # the application picks the backend
```

or in `Cargo.toml`:

```toml
[dependencies]
lamellar-solvers = { version = "0.1", features = ["lamellar"] }
lamellar = { version = "{{ site.lamellar_version }}", features = ["enable-ucx"] }
```

The kernels behind the Krylov and GMRES solvers are described in
[SIMD kernels in lamellar-solvers](../notes/simd-kernels.md).
