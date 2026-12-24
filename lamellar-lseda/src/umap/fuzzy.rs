//! Bandwidths (`rho_i`, `sigma_i`) and directed membership strengths, as umap-learn's compatibility path computes
//! them (`_smooth_knn_dist_bisection` and `compute_membership_strengths` in `umap/umap_.py`, 0.6.1): the same
//! constants, the same iteration and the same precision per quantity (the bisection's `psum`, `lo`, `mid`, `hi` and the
//! memberships are f32 there and here), so that the result agrees to f32 rounding and usually bit for bit.
//!
//! Every row is independent; the only global quantity is the mean of all finite kNN distances, used for the
//! `sigma` floor of rows with `rho = 0` (one f64 all-reduce in the distributed driver; umap-learn computes it in f32,
//! so rows with `rho = 0`, i.e. with no positive distance, may differ in the floor's last bits).

use crate::graph::{KnnRows, LocalCsr};

/// Bisection tolerance on `sum exp(...)` (umap-learn's `SMOOTH_K_TOLERANCE`).
pub const SMOOTH_K_TOLERANCE: f64 = 1e-5;
/// `sigma >= MIN_K_DIST_SCALE * mean distance` (umap-learn's `MIN_K_DIST_SCALE`).
pub const MIN_K_DIST_SCALE: f64 = 1e-3;

/// `(sigma, rho)` of one kNN row (`dists` in increasing order, column 0 = the point itself; column 0 is skipped in
/// the sum, as in umap-learn). `k` is `n_neighbors` as a real number; `mean_all` the mean of all finite distances.
pub fn smooth_knn_row(
    dists: &[f32],
    k: f64,
    n_iter: usize,
    local_connectivity: f64,
    bandwidth: f64,
    mean_all: f64,
) -> (f32, f32) {
    let target = k.log2() * bandwidth;
    let mut rho: f32 = 0.0;
    let mut nz: [f32; 64] = [0.0; 64];
    let mut nnz = 0usize;
    let mut finite_sum: f32 = 0.0;
    let mut finite_cnt = 0usize;
    // the positive finite distances, in row order (only the first few are needed for rho)
    let mut nz_max: f32 = f32::NEG_INFINITY;
    let mut nz_total = 0usize;
    for &d in dists {
        if d.is_finite() {
            finite_sum += d;
            finite_cnt += 1;
            if d > 0.0 {
                if nnz < nz.len() {
                    nz[nnz] = d;
                    nnz += 1;
                }
                nz_total += 1;
                nz_max = nz_max.max(d);
            }
        }
    }
    if nz_total as f64 >= local_connectivity {
        let index = local_connectivity.floor() as usize;
        let interpolation = local_connectivity - index as f64;
        if index > 0 {
            rho = nz[index - 1];
            if interpolation > SMOOTH_K_TOLERANCE {
                rho =
                    (rho as f64 + interpolation * (nz[index] as f64 - nz[index - 1] as f64)) as f32;
            }
        } else if local_connectivity > 0.0 {
            rho = (interpolation * nz[0] as f64) as f32;
        }
    } else if nz_total > 0 {
        rho = nz_max;
    }
    let (mut lo, mut hi, mut mid): (f32, f32, f32) = (0.0, f32::MAX, 1.0);
    for _ in 0..n_iter {
        let mut psum: f32 = 0.0;
        for &dj in &dists[1.min(dists.len())..] {
            let d = dj - rho;
            if d > 0.0 {
                psum += (-(d / mid)).exp();
            } else {
                psum += 1.0;
            }
        }
        if (psum as f64 - target).abs() < SMOOTH_K_TOLERANCE {
            break;
        }
        if psum as f64 > target {
            hi = mid;
            mid = (lo + hi) / 2.0;
        } else {
            lo = mid;
            if hi >= f32::MAX {
                mid *= 2.0;
            } else {
                mid = (lo + hi) / 2.0;
            }
        }
    }
    let mut sigma = mid;
    if rho > 0.0 {
        let mean_ith = if finite_cnt > 0 {
            finite_sum as f64 / finite_cnt as f64
        } else {
            0.0
        };
        if (sigma as f64) < MIN_K_DIST_SCALE * mean_ith {
            sigma = (MIN_K_DIST_SCALE * mean_ith) as f32;
        }
    } else if (sigma as f64) < MIN_K_DIST_SCALE * mean_all {
        sigma = (MIN_K_DIST_SCALE * mean_all) as f32;
    }
    (sigma, rho)
}

/// Membership strength of neighbour `j` (distance `d`) of point `i`: 0 for `j == i`, 1 when `d <= rho` or
/// `sigma == 0`, else `exp(-(d - rho) / sigma)`, in f32.
#[inline]
pub fn membership(i: i64, j: i64, d: f32, sigma: f32, rho: f32) -> f32 {
    if j == i {
        0.0
    } else if d - rho <= 0.0 || sigma == 0.0 {
        1.0
    } else {
        (-((d - rho) / sigma)).exp()
    }
}

/// Sum and count of the finite distances of `knn` (for the global mean).
pub fn finite_sum(knn: &KnnRows) -> (f64, u64) {
    knn.dists
        .iter()
        .filter(|d| d.is_finite())
        .fold((0.0, 0), |(s, c), &d| (s + d as f64, c + 1))
}

/// One row: sigma, rho and the (column, membership) entries.
type FuzzyRow = (f32, f32, Vec<(u32, f32)>);

/// Output of [`fuzzy_rows`].
#[derive(Clone, Debug, Default)]
pub struct FuzzyRows {
    /// `sigma_i` of the owned rows
    pub sigmas: Vec<f32>,
    /// `rho_i` of the owned rows
    pub rhos: Vec<f32>,
    /// the directed membership graph `A` (owned rows; zeros dropped; duplicates summed; columns increasing)
    pub graph: LocalCsr,
}

/// Bandwidths and memberships of the owned rows of `knn` (local; `mean_all` from all rows, see the module
/// documentation). Missing neighbours (`-1`) are skipped.
pub fn fuzzy_rows(
    knn: &KnnRows,
    n_neighbors: usize,
    n_iter: usize,
    local_connectivity: f64,
    bandwidth: f64,
    mean_all: f64,
) -> FuzzyRows {
    let k = knn.k;
    let nl = knn.len();
    let row = |r: usize| -> (f32, f32, Vec<(u32, f32)>) {
        let d = &knn.dists[r * k..(r + 1) * k];
        let idx = &knn.indices[r * k..(r + 1) * k];
        let (sigma, rho) = smooth_knn_row(
            d,
            n_neighbors as f64,
            n_iter,
            local_connectivity,
            bandwidth,
            mean_all,
        );
        let i = (knn.rows.start + r as u64) as i64;
        let mut e: Vec<(u32, f32)> = Vec::with_capacity(k);
        for t in 0..k {
            if idx[t] < 0 {
                continue;
            }
            e.push((idx[t] as u32, membership(i, idx[t], d[t], sigma, rho)));
        }
        // CSR conversion: sort by column (stable, so duplicates sum in row order), sum duplicates, drop zeros
        e.sort_by_key(|p| p.0);
        let mut out: Vec<(u32, f32)> = Vec::with_capacity(e.len());
        for (c, w) in e {
            match out.last_mut() {
                Some(l) if l.0 == c => l.1 += w,
                _ => out.push((c, w)),
            }
        }
        out.retain(|p| p.1 != 0.0);
        (sigma, rho, out)
    };
    let rows: Vec<usize> = (0..nl).collect();
    #[cfg(feature = "rayon")]
    let per: Vec<FuzzyRow> = {
        use rayon::prelude::*;
        rows.par_iter().map(|&r| row(r)).collect()
    };
    #[cfg(not(feature = "rayon"))]
    let per: Vec<FuzzyRow> = rows.iter().map(|&r| row(r)).collect();
    let mut out = FuzzyRows {
        sigmas: Vec::with_capacity(nl),
        rhos: Vec::with_capacity(nl),
        graph: LocalCsr::empty(knn.rows.clone()),
    };
    let nnz: usize = per.iter().map(|p| p.2.len()).sum();
    out.graph.indices.reserve_exact(nnz);
    out.graph.data.reserve_exact(nnz);
    for (r, (s, rho, e)) in per.into_iter().enumerate() {
        out.sigmas.push(s);
        out.rhos.push(rho);
        for (c, w) in e {
            out.graph.indices.push(c);
            out.graph.data.push(w);
        }
        out.graph.indptr[r + 1] = out.graph.indices.len() as u64;
    }
    out
}
