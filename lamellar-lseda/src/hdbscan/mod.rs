//! HDBSCAN on a kNN graph:
//!
//! - core distances, local: `core_i = d(i, neighbour min_samples - 1)` with the point itself in column 0 (the
//!   convention of fast_hdbscan's kNN-graph path), `0` for `min_samples <= 1`, `inf` when the row is too short;
//! - mutual reachability on the symmetrized kNN graph, `w_ij = max(core_i, core_j, d_ij)` (feature `lamellar`:
//!   [`fit::mreach_graph_dist`], with `graph::transpose` and one row-granular fetch of the remote core distances);
//! - the minimum spanning forest by distributed Borůvka ([`crate::graph::boruvka`]); a disconnected kNN graph gives a
//!   spanning forest and `connected == false`, which the caller bridges ([`fit::bridge_exact`], or `+inf` edges as
//!   fast_hdbscan does) or reports;
//! - serial extraction on PE 0 ([`tree`]): single-linkage tree, condensed tree, EOM selection, labels.

pub mod tree;

#[cfg(feature = "lamellar")]
pub mod fit;

use crate::graph::KnnRows;
use serde::Serialize;

/// HDBSCAN parameters (fast_hdbscan's defaults: `min_samples = min_cluster_size = 10`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HdbscanParams {
    /// neighbours for the core distance, the point itself included (needs `k >= min_samples`)
    pub min_samples: usize,
    /// smallest cluster (at least 2)
    pub min_cluster_size: usize,
}

impl Default for HdbscanParams {
    fn default() -> Self {
        Self {
            min_samples: 10,
            min_cluster_size: 10,
        }
    }
}

/// Core distances of the owned kNN rows (see the [module documentation](self)).
pub fn core_distances(knn: &KnnRows, min_samples: usize) -> Vec<f32> {
    let nl = knn.len();
    if min_samples <= 1 {
        return vec![0.0; nl];
    }
    if min_samples > knn.k {
        return vec![f32::INFINITY; nl];
    }
    (0..nl)
        .map(|r| knn.dists[r * knn.k + min_samples - 1])
        .collect()
}

/// Sum of the finite weights in increasing order (the MST weight; every minimum spanning forest of a graph has the
/// same sorted weight sequence, so this sum is the same for all of them, bit for bit).
pub fn forest_weight(w: &mut [f64]) -> f64 {
    w.sort_by(f64::total_cmp);
    w.iter().filter(|x| x.is_finite()).sum()
}

/// Serial oracle of `fit::bridge_exact`: the minimum spanning tree of the trees of a forest of all `n` points
/// (`x` row-major with `d` features, `core` and `tree` per point), two trees joined by their lightest
/// mutual-reachability edge over all pairs, in the strict order `(w, min, max)`. Edges `(min, max, w)` in that order.
/// O(n^2 d): for tests.
pub fn bridge_exact_serial(
    x: &[f32],
    d: usize,
    core: &[f32],
    tree: &[u64],
) -> Vec<(u32, u32, f32)> {
    let n = core.len();
    let mut labels: Vec<u64> = tree.to_vec();
    labels.sort_unstable();
    labels.dedup();
    let t: Vec<usize> = tree
        .iter()
        .map(|v| labels.binary_search(v).unwrap_or(0))
        .collect();
    let mut best: std::collections::BTreeMap<(usize, usize), (u32, u32, u32)> = Default::default();
    for i in 0..n {
        for j in i + 1..n {
            if t[i] == t[j] {
                continue;
            }
            let mut acc = 0f64;
            for k in 0..d {
                let z = x[i * d + k] as f64 - x[j * d + k] as f64;
                acc += z * z;
            }
            let w = (acc.sqrt() as f32).max(core[i]).max(core[j]);
            if !w.is_finite() {
                continue;
            }
            let c = (w.to_bits(), i as u32, j as u32);
            let e = best.entry((t[i].min(t[j]), t[i].max(t[j]))).or_insert(c);
            if c < *e {
                *e = c;
            }
        }
    }
    let mut cand: Vec<(u32, u32, u32, usize, usize)> = best
        .into_iter()
        .map(|((a, b), (w, i, j))| (w, i, j, a, b))
        .collect();
    cand.sort_unstable();
    let mut ds = crate::graph::union_find::DisjointSet::new(labels.len());
    cand.into_iter()
        .filter(|c| ds.union(c.3 as u32, c.4 as u32))
        .map(|c| (c.1, c.2, f32::from_bits(c.0)))
        .collect()
}
