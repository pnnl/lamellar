//! UMAP (McInnes, Healy and Melville, arXiv:1802.03426) on Lamellar, stage by stage:
//!
//! - [`params`]: [`UmapParams`] (umap-learn's defaults), the layout mode and the resolved epoch count;
//! - [`ab`]: the `a, b` of the low-dimensional similarity `1 / (1 + a d^(2b))`, fitted to `min_dist`, `spread`;
//! - [`fuzzy`]: per-point `rho_i`, `sigma_i` by bisection and the directed membership strengths (umap-learn's
//!   compatibility path, constant for constant, in f32 where it is f32);
//! - [`symmetrize`]: the fuzzy union `A + A^T - A o A^T` (general `set_op_mix_ratio`), merged in place into the
//!   storage of `A`;
//! - [`layout`]: the compat-style SGD kernel, vertex-centric, with uniform negatives chosen by a hash of global
//!   ids, in two modes behind [`LayoutMode`].
//!
//! The algorithms follow umap-learn 0.6.1's compatibility pipeline (`umap/umap_.py`, `umap/layouts.py`, BSD-3); the
//! code is our own.

pub mod ab;
#[cfg(feature = "lamellar")]
pub mod fit;
pub mod fuzzy;
pub mod layout;
pub mod params;
pub mod symmetrize;

pub use params::{LayoutMode, UmapParams};
