//! Generic distributed numerical solvers built on [Lamellar](https://github.com/pnnl/lamellar).
//!
//! Version 0.1 provides:
//!
//! - [`krylov`]: Lanczos propagation `psi(t) = exp(-i t H) psi(0)` ([`krylov::Evolution::Unitary`]) and
//!   `psi(t) = exp(-t A) psi(0)` ([`krylov::Evolution::Diffusive`]) for a matrix-free Hermitian operator, with an a
//!   posteriori step-size control, dense output at requested times, and resumable runs.
//! - [`linalg::tridiag`]: a symmetric tridiagonal eigensolver (implicit QL with Wilkinson shifts).
//! - [`comm`]: the [`comm::Comm`] trait (sum over the PEs of a team, barrier), [`comm::SerialComm`], and with the
//!   `lamellar` feature [`comm::TeamComm`], a fixed-order all-reduce that gives the same bits on every PE and on every
//!   Lamellar backend at a given PE count.
//! - [`checkpoint`]: checkpoint/restart of a block-distributed vector, a cursor and statistics, with collective
//!   refusal of a mismatched checkpoint; `write_blocks` / `load_blocks` for blocks of other element types (`u64`,
//!   `f64`, ...) with the caller's identity entries.
//!
//! The [`comm::Comm`] all-reduce covers `f64` sums and, on the same transport, `u64` sum / max / or
//! ([`comm::Comm::allreduce_u64`]).
//! - [`layout`]: [`layout::Partition`] (arbitrary row offsets per PE, built collectively from local row counts with
//!   [`layout::Partition::from_local_rows`]) and [`layout::BlockLayout`] (`ceil(n / P)` rows per PE).
//! - [`dist`] (feature `lamellar`): halo plans and a halo exchange `Halo<T>` (any array element type, `width`
//!   elements per row) over one Lamellar array, and `gather_to_root`.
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
//! The distributed form replaces [`comm::SerialComm`] by [`comm::TeamComm`] and reads remote rows through a
//! `dist::Halo` inside `apply`; see the README and the `dist-tests` package of the repository.
//!
//! # Collective rules
//!
//! Every function documented as **collective** must be called by every PE of the team, in the same order, with the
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
//! ([`comm::TeamComm`], `dist::Halo`, application operators that own them) on every PE, before the
//! `LamellarWorld`. Scope them inside the world (see the distributed examples).
//!
//! # Determinism
//!
//! See [`krylov`] for the full contract. In short, for a deterministic operator:
//!
//! - **Tier 1, bitwise:** for a fixed configuration (binary, PE count, block layout, rayon thread count or `par`
//!   setting, Lamellar backend), repeated runs and killed-and-resumed runs give identical bits. Because
//!   [`comm::TeamComm`] sums in PE order with its own algorithm, this holds across Lamellar backends at a fixed PE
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
#[cfg(feature = "lamellar")]
pub mod dist;
pub mod error;
mod kernels;
pub mod krylov;
pub mod layout;
pub mod linalg;
#[cfg(feature = "modp")]
pub mod modp;
pub mod outcome;
pub mod sparse;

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

#[cfg(feature = "lamellar")]
pub use lamellar;
pub use num_complex;
