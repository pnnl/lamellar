//! Quality metrics of an embedding and of a kNN graph, evaluated on `S` query points against all `n` points with
//! exact ranks (squared euclidean distances accumulated in f64; ties broken by id):
//!
//! - kNN recall: the fraction of the exact `k` nearest neighbours (self excluded) found by an approximate kNN row;
//! - trustworthiness `T(k) = 1 - 2 / (S k (2n - 3k - 1)) sum_i sum_{j in E_k(i) \ N_k(i)} (r(i, j) - k)` (Venna and
//!   Kaski), with `N_k` the input neighbours, `E_k` the embedding neighbours and `r` the rank in the input space
//!   (1 = nearest); continuity `C(k)` exchanges the two spaces; for `S = n` these are sklearn's definitions;
//! - kNN preservation: the mean of `|N_k(i) and E_k(i)| / k`.
//!
//! The query sample is `q_j = floor(j n / S)`, `j = 0..S` (the same rule in `examples/umap/baseline_umap.py`, so both
//! sides evaluate the same points).

use serde::Serialize;

/// The query sample `floor(j n / s)`, `j < s` (all points when `s >= n`).
pub fn sample_queries(n: usize, s: usize) -> Vec<usize> {
    if s >= n {
        return (0..n).collect();
    }
    (0..s)
        .map(|j| (j as u128 * n as u128 / s as u128) as usize)
        .collect()
}

fn sqd(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| (x as f64 - y as f64) * (x as f64 - y as f64))
        .sum()
}

/// Squared distances from point `q` to all points of `x` (`n x d`), self = +inf.
fn row_dists(x: &[f32], d: usize, q: usize) -> Vec<f64> {
    let xq = &x[q * d..(q + 1) * d];
    let n = x.len() / d;
    let mut v: Vec<f64> = (0..n).map(|j| sqd(xq, &x[j * d..(j + 1) * d])).collect();
    v[q] = f64::INFINITY;
    v
}

fn topk(dist: &[f64], k: usize) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..dist.len()).collect();
    let k = k.min(dist.len());
    let cmp = |a: &usize, b: &usize| dist[*a].total_cmp(&dist[*b]).then(a.cmp(b));
    idx.select_nth_unstable_by(k.saturating_sub(1), cmp);
    idx.truncate(k);
    idx.sort_unstable_by(cmp);
    idx
}

/// Per query: (trust, continuity, preservation) sums per `k`, and kNN hits.
type PerQuery = (Vec<(f64, f64, f64)>, u64);

/// Embedding metrics at each `k` of `ks`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct EmbeddingMetrics {
    /// queries
    pub sample: usize,
    /// `(k, trustworthiness, continuity, knn preservation)`
    pub at: Vec<(usize, f64, f64, f64)>,
    /// kNN recall of the given kNN rows on the same queries (when given)
    pub knn_recall: Option<f64>,
}

/// Metrics of embedding `emb` (`n x m`) of data `x` (`n x d`) on the sample `queries`; `knn` (original ids, `n x
/// kk` with self in column 0) adds its recall against the exact `kk - 1` neighbours.
pub fn embedding_metrics(
    x: &[f32],
    d: usize,
    emb: &[f32],
    m: usize,
    queries: &[usize],
    ks: &[usize],
    knn: Option<(&[i64], usize)>,
) -> EmbeddingMetrics {
    let n = x.len() / d;
    let kmax = ks.iter().copied().max().unwrap_or(15);
    let kk = knn.map_or(0, |(_, k)| k.saturating_sub(1));
    let one = |&q: &usize| -> (Vec<(f64, f64, f64)>, u64) {
        let dx = row_dists(x, d, q);
        let de = row_dists(emb, m, q);
        let nx = topk(&dx, kmax.max(kk));
        let ne = topk(&de, kmax);
        // rank = 1 + the number of points strictly closer (as the baseline script counts it)
        let rank = |dist: &[f64], j: usize| -> f64 {
            let t = dist[j];
            dist.iter().filter(|&&v| v < t).count() as f64 + 1.0
        };
        let mut per = Vec::with_capacity(ks.len());
        for &k in ks {
            let sx: std::collections::BTreeSet<usize> = nx[..k].iter().copied().collect();
            let se: std::collections::BTreeSet<usize> = ne[..k].iter().copied().collect();
            let t: f64 = se.difference(&sx).map(|&j| rank(&dx, j) - k as f64).sum();
            let c: f64 = sx.difference(&se).map(|&j| rank(&de, j) - k as f64).sum();
            let p = sx.intersection(&se).count() as f64 / k as f64;
            per.push((t, c, p));
        }
        let hits = match knn {
            Some((idx, k)) => {
                let sx: std::collections::BTreeSet<usize> = nx[..kk].iter().copied().collect();
                idx[q * k + 1..(q + 1) * k]
                    .iter()
                    .filter(|&&j| j >= 0 && sx.contains(&(j as usize)))
                    .count() as u64
            }
            None => 0,
        };
        (per, hits)
    };
    #[cfg(feature = "rayon")]
    let all: Vec<PerQuery> = {
        use rayon::prelude::*;
        queries.par_iter().map(one).collect()
    };
    #[cfg(not(feature = "rayon"))]
    let all: Vec<PerQuery> = queries.iter().map(one).collect();
    let s = queries.len() as f64;
    let mut out = EmbeddingMetrics {
        sample: queries.len(),
        ..Default::default()
    };
    for (ki, &k) in ks.iter().enumerate() {
        let (mut t, mut c, mut p) = (0.0, 0.0, 0.0);
        for (per, _) in &all {
            t += per[ki].0;
            c += per[ki].1;
            p += per[ki].2;
        }
        let norm = 2.0 / (s * k as f64 * (2.0 * n as f64 - 3.0 * k as f64 - 1.0));
        out.at.push((k, 1.0 - norm * t, 1.0 - norm * c, p / s));
    }
    if knn.is_some() {
        out.knn_recall = Some(all.iter().map(|a| a.1).sum::<u64>() as f64 / (s * kk as f64));
    }
    out
}

/// kNN recall of approximate rows against exact rows (both `rows x k`, self in column 0 excluded).
pub fn knn_recall(approx: &[i64], exact: &[i64], k: usize) -> f64 {
    let rows = approx.len() / k;
    let mut hits = 0usize;
    for r in 0..rows {
        let e: std::collections::BTreeSet<i64> =
            exact[r * k + 1..(r + 1) * k].iter().copied().collect();
        hits += approx[r * k + 1..(r + 1) * k]
            .iter()
            .filter(|j| e.contains(j))
            .count();
    }
    hits as f64 / (rows * (k - 1)).max(1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_embedding_is_perfect() {
        let n = 200;
        let d = 2;
        let x: Vec<f32> = (0..n * d)
            .map(|i| lamellar_solvers::seed::uniform(3, 0, i as u64) as f32)
            .collect();
        let q = sample_queries(n, 50);
        let m = embedding_metrics(&x, d, &x, d, &q, &[5, 10], None);
        for &(_, t, c, p) in &m.at {
            assert!((t - 1.0).abs() < 1e-12 && (c - 1.0).abs() < 1e-12 && (p - 1.0).abs() < 1e-12);
        }
    }
}
