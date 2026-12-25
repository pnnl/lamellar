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
API: [docs.rs/lamellar-solvers](https://docs.rs/lamellar-solvers) ·
[CHANGELOG](https://github.com/pnnl/lamellar/blob/master/lamellar-solvers/CHANGELOG.md)

{: .note }
Experimental. The API may still change.

## Solver families

- **krylov** (`f64` / complex `f64`): Lanczos time evolution `exp(-i t H) psi` and `exp(-t A) psi` for large
  matrix-free Hermitian operators, with a posteriori step control, dense output at requested times and resumable
  runs.
- **linear**: CG / PCG, COCG and GMRES(m), with Jacobi preconditioning.
- **eigen**: block eigensolvers (Chebyshev-filtered subspace iteration, LOBPCG, thick-restart Lanczos) for the lowest
  or highest eigenpairs of a Hermitian operator or a Hermitian-definite pencil.
- **nonlinear**: inexact Newton-Krylov (Eisenstat-Walker forcing, line searches, Jacobian-free) and parameter
  continuation.
- **time**: fixed-step integrators (θ-method, Crank-Nicolson, RK4, leapfrog, Newmark).
- **optim**: Riemannian L-BFGS on products of Stiefel manifolds.
- **tsqr** and **dense**: distributed tall-skinny QR and SVD, and small dense kernels (Householder QR, Jacobi SVD,
  Hermitian eigenproblems); **entropy**: von Neumann and relative entropies and entanglement spectra.
- **modp** (feature `modp`; exact arithmetic modulo word-size primes): ranks, minimal polynomials and kernels
  of large sparse integer matrices, by elimination or block Wiedemann, with certificates, CRT and rational
  reconstruction, and checkpointed Wiedemann runs.

## Shared infrastructure

- `comm`: a `Comm` trait with a serial implementation and (feature `lamellar`) `TeamComm`, a fixed-order
  all-reduce, so at a fixed PE count reductions give the same bits on every backend and thread count.
- `layout`: row layouts of distributed operators and partitions.
- `dist` (feature `lamellar`): halo exchange of rows through a Lamellar array, and gather to a root PE.
- `checkpoint`: crash-safe checkpoint and restart of distributed vectors, with checksums.

The calling conventions of the krylov and modp families are compared side by side in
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
