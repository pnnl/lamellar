//! lamellar-lseda: **large-scale exploratory data analysis** on [Lamellar](https://github.com/pnnl/lamellar)
//! (not electronic design automation).
//!
//! **Experimental.** UMAP (graph construction and layout) and HDBSCAN, distributed by rows over a Lamellar team,
//! fed with a kNN graph computed elsewhere (umap-learn's, through `--knn-from`) or by the serial brute-force kNN of
//! [`graph::knn_bruteforce`]. The UMAP layout starts from a seeded random initialization or from a given one (for
//! example umap-learn's spectral initialization); the kNN graph itself is not computed in a distributed way.
//!
//! Modules:
//!
//! - [`data`]: loaders (`.npy`, `.npz` members, IDX/MNIST), writers, synthetic generators seeded from global ids, and
//!   a seeded bijective row permutation ([`data::Perm`]) applied before partitioning.
//! - [`graph`]: the crate-internal graph interface ([`graph::LocalCsr`], [`graph::KnnRows`]); `graph::transpose`
//!   (feature `lamellar`) is the distributed CSR transpose (per-destination aggregated active messages).
//! - [`umap`]: parameters, the `a, b` curve fit, bandwidths and memberships ([`umap::fuzzy`], umap-learn's bisection
//!   path), the fuzzy union merged in place ([`umap::symmetrize`]), and the layout ([`umap::layout`]): the
//!   compat-style SGD kernel, in the modes of [`umap::LayoutMode`]: on-demand reads (`e2`, the primary mode), the
//!   same reads through lamellar-solvers' halo (`e2h` by rows, `e2he` by elements), a per-round replica (`e1`, a
//!   small-scale reference that agrees with `e2` bit for bit), the reference's edge-ordered sweep per PE (`gs`) and
//!   uncoordinated updates (`e3`, nondeterministic); the `lseda-umap` runner adds `ref`, the serial reference sweep
//!   on one PE ([`umap::layout::serial_edge`]).
//! - [`hdbscan`]: HDBSCAN on a kNN graph: core distances, the mutual-reachability graph, the spanning forest by
//!   distributed Borůvka ([`graph::boruvka`]), optional exact bridging of a disconnected graph, and the serial
//!   extraction (condensed tree, EOM, labels and membership strengths, compatible with fast_hdbscan) on PE 0.
//! - [`metrics`]: kNN recall, trustworthiness, continuity and kNN preservation on a sample of query points.
//! - [`bench`](mod@bench): stage timers, peak RSS (VmHWM) and the [`bench::RunRecord`] JSON written by every run.
//!
//! Determinism: except in the layout mode `e3`, every result is bitwise identical across thread counts at a fixed
//! PE count (tier T1 in the run records); the random initialization and the negative samples are functions of
//! global ids and seeds only (`lamellar_solvers::seed`).

pub mod bench;
pub mod collective;
pub mod data;
pub mod error;
pub mod graph;
pub mod hdbscan;
pub mod metrics;
pub mod umap;

#[cfg(feature = "lamellar")]
pub mod comm;

pub use error::LsedaError;
