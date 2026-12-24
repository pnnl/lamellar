//! Generic distributed numerical solvers built on [Lamellar](https://github.com/pnnl/lamellar).
//!
//! **Experimental.** This crate ships with the Lamellar 0.9.x repository and release tag as an experimental
//! preview. Its API may still change, and it is not published on crates.io; the first crates.io release waits until
//! the API is final.
//!
//! Version 0.1 provides Krylov propagation, linear, nonlinear and block eigen solvers, time integrators, tall-skinny
//! QR and dense kernels, Riemannian L-BFGS and exact linear algebra mod `p`, all with one set of calling
//! conventions. The conventions are stated for the two families with their own error types:
//!
//! - [`krylov`] (floating point, `f64` / [`c64`]): Lanczos propagation `psi(t) = exp(-i t H) psi(0)`
//!   ([`krylov::Evolution::Unitary`]) and `psi(t) = exp(-t A) psi(0)` ([`krylov::Evolution::Diffusive`]) for a
//!   matrix-free Hermitian operator, with an a posteriori step-size control, dense output at requested times, and
//!   resumable runs.
//! - `modp` (feature `modp`; exact arithmetic mod word-size primes): ranks, minimal polynomials and kernels of large
//!   sparse integer matrices by block Wiedemann and elimination, with certificates and CRT lifting. See its module
//!   documentation for a quick start.
//!
//! the infrastructure every module shares:
//!
//! - [`linalg::tridiag`]: a symmetric tridiagonal eigensolver (implicit QL / QR with Wilkinson shifts).
//! - [`comm`]: the [`comm::Comm`] trait (sums over the PEs of a team: `f64`, and on the same transport `u64` sum /
//!   max / or with [`comm::Comm::allreduce_u64`]; barrier), [`comm::SerialComm`], and with the `lamellar` feature
//!   `comm::TeamComm`, a fixed-order all-reduce that gives the same bits on every PE and on every Lamellar backend at
//!   a given PE count.
//! - [`layout`]: [`DistOperator`](layout::DistOperator) (an operator's row layout), [`layout::Partition`]
//!   (arbitrary row offsets per PE, built collectively from local row counts with
//!   [`layout::Partition::from_local_rows`]), [`layout::BlockLayout`] (`ceil(n / P)` rows per PE) and
//!   [`layout::check_layout`].
//! - `dist` (feature `lamellar`): halo plans and a halo exchange `Halo<T>` (any array element type, `width`
//!   elements per row) over one Lamellar array, and `gather_to_root`.
//! - [`checkpoint`]: checkpoint/restart of a block-distributed vector, a cursor and statistics, with collective
//!   refusal of a mismatched checkpoint; `write_blocks` / `load_blocks` for blocks of other element types (`u64`,
//!   `f64`, ...) with the caller's identity entries.
//! - [`sparse`]: CSR matrices, and their distributed form.
//! - [`error`] ([`SolverError`]) and [`outcome`] ([`Outcome`], [`Start`]): the shared error and return types.
//!
//! and, generic over the [`Scalar`] `f64` / [`c64`]:
//!
//! - [`linear`]: linear operators ([`linear::LinearOperator`], [`linear::OpProps`], [`linear::Shifted`],
//!   [`linear::AsHermitian`] / [`linear::AsLinear`]), preconditioners ([`linear::Identity`], [`linear::Jacobi`])
//!   and the solvers CG / PCG, COCG and GMRES(m) ([`linear::LinearSolver`]).
//! - [`eigen`]: block eigensolvers (Chebyshev-filtered subspace iteration, LOBPCG, thick-restart Lanczos) for the
//!   lowest or highest eigenpairs of a Hermitian operator or a Hermitian-definite pencil.
//! - [`nonlinear`]: inexact Newton-Krylov (Eisenstat-Walker forcing, backtracking and nonmonotone line searches,
//!   JFNK) and parameter continuation.
//! - [`time`]: fixed-step integrators (the θ-method, Crank-Nicolson, RK4; leapfrog and Newmark for `u'' = -K u + f`), and
//!   [`time::compare`] (Crank-Nicolson against the Lanczos propagator on one operator).
//! - [`seed`]: a counter-based generator (SplitMix64 of `(seed, stream, index)`).
//! - [`optim`]: Riemannian L-BFGS on products of Stiefel manifolds (weighted metric, Polar or QR retraction, Armijo
//!   or Wolfe line searches, exact-slot reductions: bitwise across PE counts and owner maps).
//!
//! and dense linear algebra, generic over the [`Scalar`] `f64` / [`c64`]:
//!
//! - [`tsqr`]: distributed tall-skinny QR ([`tsqr::tsqr`], [`tsqr::tsqr_inplace`], [`tsqr::tsqr_r`]) and SVD
//!   ([`tsqr::tall_svd`]) of a matrix distributed by rows, with numerical rank and null space.
//! - [`dense`]: small row-major matrices ([`dense::Mat`], [`dense::MatRef`], [`dense::MatMut`]) and local kernels:
//!   Householder QR, one-sided Jacobi SVD, Hermitian eigenvalues and vectors.
//! - [`entropy`]: von Neumann entropy, relative entropy (with a defined `+inf`), Bregman divergence, the
//!   sector-block split, and entanglement spectra.
//!
//! # Quick start (serial)
//!
//! ```
//! use lamellar_solvers::c64;
//! use lamellar_solvers::comm::SerialComm;
//! use lamellar_solvers::krylov::{self, DistOperator, HermitianOperator, KrylovOpts};
//! use std::convert::Infallible;
//!
//! /// The open tight-binding chain (hopping 1): one excitation of an XX spin chain.
//! struct Chain(u64);
//!
//! impl DistOperator for Chain {
//!     fn global_len(&self) -> u64 {
//!         self.0
//!     }
//!     fn local_range(&self) -> std::ops::Range<u64> {
//!         0..self.0 // serial: this PE owns every row
//!     }
//! }
//!
//! impl HermitianOperator for Chain {
//!     type Error = Infallible;
//!     fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
//!         for (i, yi) in y.iter_mut().enumerate() {
//!             let left = if i > 0 { x[i - 1] } else { c64::new(0.0, 0.0) };
//!             let right = x.get(i + 1).copied().unwrap_or_default();
//!             *yi = left + right;
//!         }
//!         Ok(())
//!     }
//! }
//!
//! let mut psi = vec![c64::new(0.0, 0.0); 64];
//! psi[32] = c64::new(1.0, 0.0);
//! let opts = KrylovOpts::new(30, 1e-12);
//! let out = krylov::evolve(&mut Chain(64), &mut SerialComm, &mut psi, &[0.5, 1.0], &opts, |_, _, t, p| {
//!     let norm2: f64 = p.iter().map(|z| z.norm_sqr()).sum();
//!     println!("t = {t}: |psi|^2 = {norm2:.15}");
//!     Ok(())
//! })?;
//! assert!(out.stats.counts.max_norm_drift < 1e-12);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! The distributed form replaces [`comm::SerialComm`] by `comm::TeamComm` and reads remote rows through a
//! `dist::Halo` inside `apply`; see the README and the `dist-tests` package of the repository.
//!
//! # Conventions
//!
//! Both families follow the same rules; `docs/CALLING-CONVENTIONS.md` in the repository has them side by side.
//!
//! - **Errors.** One enum, [`SolverError<E, K>`](SolverError), with `E` the operator's error type and `K` the
//!   family's failures: [`KrylovError<E>`](KrylovError) = `SolverError<E, KrylovFailure>`, `ModpError<E>` =
//!   `SolverError<E, ModpFailure>`. The common variants are named through the aliases (`KrylovError::Remote`,
//!   `ModpError::Shape { .. }`); `InvalidOpts` and `Shape` are argument errors, `Remote` means another PE failed,
//!   `Method(K)` a numerical or algorithmic failure. Operator-free functions return `SolverError<Infallible, K>`,
//!   widened with [`SolverError::widen`].
//! - **Returns.** A collective solver returns [`Outcome { result, stats, resumed }`](Outcome). Its statistics split
//!   into `counts` (deterministic: identical on every PE, checkpointed and restored exactly, compared with
//!   `bitwise_eq`) and `timings` (this PE's seconds, informational). A resumed run starts from a
//!   [`Start { cursor, counts }`](Start).
//! - **Options.** `XOpts::new(..)` or `Default`, `with_*` builders (`#[must_use]`), `validate()`; not `Copy`. Solver
//!   functions borrow them (`&opts`), constructors take them by value. Every `par` option uses rayon on the
//!   caller's current pool; it is a no-op without the `rayon` feature, and never changes results. Every `par` is
//!   off by default (with 16 PEs of 4 Lamellar threads each on a node, rayon on top oversubscribes the cores); enable
//!   it inside `pool.install` with a pool sized to the cores left.
//! - **Operators.** [`krylov::HermitianOperator`] and `modp::wiedemann::ModpOperator` require `apply` (one
//!   column) and provide `apply_block` (a block of `b` columns, row-major `local_len x b`: element `(i, j)` at
//!   `i * b + j`). The default `apply_block` is the column loop over `apply`, and an override must give bitwise the
//!   same result (checked by `check_apply_block`). Both traits have the supertrait [`layout::DistOperator`]
//!   (`global_len`, `local_range`): contiguous rows per PE in PE order. Every collective entry point checks the
//!   layout on every PE, folded into its first agreement (`Shape { what: "layout", .. }` on the PE whose range does
//!   not fit, `Remote` elsewhere).
//! - **Elements.** krylov uses [`c64`] throughout. modp uses the field's internal `F::Elem` inside operator calls
//!   and field-typed containers only, and canonical `u64` residues at every API boundary (see the `modp` module).
//!
//! # Collective rules
//!
//! These hold for both families. Every function documented as **collective** must be called by every PE of the team, in the same order, with the
//! same arguments (except the PE-local blocks of vectors). The library makes every control decision from globally
//! reduced values, which [`comm::Comm::allreduce_sum`] makes bitwise identical on every PE, so every PE takes the same
//! branches and makes the same collective calls.
//!
//! **All or none.** Before a function or callback that makes collective calls returns an error, either every PE has
//! completed all of the collective calls it would make on success, or no PE has made any. "None" is only possible
//! for a condition that every PE detects identically (for example an argument checked on every PE); a **PE-local**
//! failure (an I/O error, a NaN in this PE's block, an injected fault) must be returned *after* the failing PE has
//! completed its collective calls, as the other PEs are already waiting in them. The library then agrees on the error
//! collectively (one all-reduce of an error flag), so that every PE returns: the PE that failed with its own error,
//! the others with a `Remote` error. An error returned in the middle of a sequence of collective calls, or before
//! the first one on one PE only, leaves the other PEs waiting in a collective that never completes.
//!
//! **One thread per PE.** On one PE, all calls into a [`comm::Comm`] or a `dist::Halo` must come from one thread at a
//! time (native collectives match calls by their issue order). Calling from a rayon worker inside `pool.install` is
//! fine. These are blocking calls: never call them from inside a Lamellar active message or async task.
//!
//! **Drop order (feature `lamellar`).** Drop every object that holds a Lamellar array or team handle
//! (`comm::TeamComm`, `dist::Halo`, application operators that own them) on every PE, before the
//! `LamellarWorld`. Scope them inside the world (see the distributed examples).
//!
//! # Determinism
//!
//! **modp** results are exact and bitwise identical across thread counts, PE counts, layouts, backends, machines
//! and kill / resume; seeds and the prime change them only in the Monte Carlo sense (see the `modp` module).
//!
//! **krylov**: see [`krylov`] for the full contract. In short, for a deterministic operator:
//!
//! - **Tier 1, bitwise:** for a fixed configuration (binary, PE count, block layout, rayon thread count or `par`
//!   setting, Lamellar backend), repeated runs and killed-and-resumed runs give identical bits. Because
//!   `comm::TeamComm` sums in PE order with its own algorithm, this holds across Lamellar backends at a fixed PE
//!   count, and across thread counts.
//! - **Tier 2, tolerance:** across PE counts and machines, results agree to rounding (local partial sums depend on the
//!   block boundaries); the tests bound the difference (see the README).
//! - **Tier 3**, bitwise across PE counts (binned or reproducible summation), is not provided in 0.1.
#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod checkpoint;
pub mod comm;
pub mod dense;
#[cfg(feature = "lamellar")]
pub mod dist;
pub mod eigen;
pub mod entropy;
pub mod error;
mod kernels;
pub mod krylov;
pub mod layout;
pub mod linalg;
pub mod linear;
#[cfg(feature = "modp")]
pub mod modp;
pub mod nonlinear;
pub mod optim;
pub mod outcome;
pub mod scalar;
pub mod seed;
#[cfg(target_arch = "x86_64")]
mod simd_avx2;
pub mod sparse;
pub mod time;
pub mod tsqr;

/// The complex scalar of the vectors: `num_complex::Complex<f64>` (the same type that faer re-exports as `c64`).
#[allow(non_camel_case_types)]
pub type c64 = num_complex::Complex<f64>;

/// The boxed error that callbacks return, in both families (reported as [`SolverError::Callback`]).
pub type CallbackError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Elements per chunk of every local reduction (dot products and norms). Partial sums over chunks of this many
/// elements are added in chunk order, whatever the thread count; it is part of the determinism contract and is
/// recorded in checkpoints.
pub const VCHUNK: usize = 1 << 13;

pub use error::SolverError;
pub use krylov::{KrylovError, KrylovFailure};
#[cfg(feature = "modp")]
pub use modp::{ModpError, ModpFailure};
pub use outcome::{Outcome, Start};
pub use scalar::Scalar;

#[cfg(feature = "lamellar")]
pub use lamellar;
pub use num_complex;
