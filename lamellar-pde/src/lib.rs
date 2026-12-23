//! Structured-grid PDEs on [Lamellar](https://github.com/pnnl/lamellar) and `lamellar-solvers`.
//!
//! **Experimental.** This crate ships with the Lamellar 0.9.x repository and release tag as an experimental
//! preview. Its API may still change, and it is not published on crates.io; the first crates.io release waits until
//! the API is final.
//!
//! - [`grid`]: grids, box decompositions with PE-blocked numbering ([`grid::GridLayout`] is a `DistOperator`),
//!   field views, [`grid::gather_grid`].
//! - [`bc`]: Dirichlet boundary data (homogeneous, functions) and the affine split.
//! - `halo` (feature `lamellar`): `GridHalo`, the one-sided pack/publish/pull halo exchange with registered ghost
//!   buffers, two slots, `HaloSync::TeamBarrier` (default) or neighbour-flag synchronization.
//! - [`stencil`]: the [`stencil::Stencil`] trait, [`stencil::Taps`], [`stencil::Laplacian`] (FD2, FD4), and
//!   [`stencil::StencilOperator`], a `LinearOperator<S>` with `Error = Infallible`, bitwise equal to the serial
//!   operator on every decomposition.
//! - [`disc`] holds the Schrödinger operator [`disc::Schrodinger`].
//! - [`report`], [`cases`]: verification reports and the cases with exact references.
//!
//! The solvers (CG, COCG, GMRES, the θ-method, the Lanczos propagator) come from `lamellar-solvers` and apply to
//! these operators unchanged. Calling conventions and determinism tiers are `lamellar-solvers`'.
#![deny(missing_docs)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod bc;
pub mod cases;
pub mod disc;
pub mod error;
pub mod grid;
#[cfg(feature = "lamellar")]
pub mod halo;
mod kernels;
pub mod mg;
pub mod prelude;
#[cfg(feature = "lamellar")]
mod redist;
pub mod report;
pub mod stencil;

pub use error::{PdeError, PdeFailure, PdeLocalError};
pub use lamellar_solvers;
pub use lamellar_solvers::{Scalar, c64};
