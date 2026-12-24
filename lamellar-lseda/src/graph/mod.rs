//! The crate-internal graph interface: owned rows of a kNN graph ([`KnnRows`]) and of a sparse weighted graph
//! ([`LocalCsr`]), a serial brute-force kNN for small inputs and tests ([`knn_bruteforce`]), a serial transpose (the
//! oracle of the distributed one), the kNN rows as a distance matrix ([`knn_to_csr`]), the min-merge of a matrix and
//! its transpose ([`merge_min`]), the serial minimum spanning forest ([`msf_kruskal`], the Borůvka oracle), a
//! disjoint-set forest ([`union_find`]), and with the feature `lamellar` the distributed [`transpose()`], pointer
//! jumping and Borůvka ([`boruvka`]).
//!
//! A later `lamellar-graph` crate replaces these implementations behind the same types; the swap must not change
//! results (the design's swap gate: same kNN recall, identical MST weight and labels with exact kNN).

#[cfg(feature = "lamellar")]
pub mod boruvka;
#[cfg(feature = "lamellar")]
mod transpose;
pub mod union_find;
#[cfg(feature = "lamellar")]
pub use transpose::{TransposeStats, transpose};

use crate::error::LsedaError;
use std::ops::Range;

/// The owned rows of a kNN graph: global ids `rows`, `k` neighbours per row (row-major), global neighbour ids
/// (`-1` for a missing neighbour) and distances. Column 0 is normally the point itself at distance 0.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KnnRows {
    /// global ids of the owned rows
    pub rows: Range<u64>,
    /// neighbours per row
    pub k: usize,
    /// neighbour ids (`rows.len() * k`)
    pub indices: Vec<i64>,
    /// distances (`rows.len() * k`)
    pub dists: Vec<f32>,
}

impl KnnRows {
    /// Number of owned rows.
    pub fn len(&self) -> usize {
        (self.rows.end - self.rows.start) as usize
    }

    /// No owned rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// Owned rows `rows` of a sparse matrix with global column ids: row `r` (local index) is
/// `indices[indptr[r]..indptr[r + 1]]` with weights `data[..]`, columns strictly increasing within a row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalCsr {
    /// global ids of the owned rows
    pub rows: Range<u64>,
    /// row pointers (`rows.len() + 1`)
    pub indptr: Vec<u64>,
    /// global column ids
    pub indices: Vec<u32>,
    /// weights
    pub data: Vec<f32>,
}

impl LocalCsr {
    /// An empty matrix with rows `rows`.
    pub fn empty(rows: Range<u64>) -> Self {
        let n = (rows.end - rows.start) as usize;
        Self {
            rows,
            indptr: vec![0; n + 1],
            indices: Vec::new(),
            data: Vec::new(),
        }
    }

    /// Number of owned rows.
    pub fn n_rows(&self) -> usize {
        self.indptr.len().saturating_sub(1)
    }

    /// Stored entries.
    pub fn nnz(&self) -> usize {
        self.indices.len()
    }

    /// Range of local row `r` in `indices` / `data`.
    #[inline]
    pub fn row_range(&self, r: usize) -> Range<usize> {
        self.indptr[r] as usize..self.indptr[r + 1] as usize
    }

    /// Check the invariants (lengths, monotone pointers, strictly increasing columns below `n_cols`).
    pub fn validate(&self, n_cols: u64) -> Result<(), LsedaError> {
        let bad = |s: &str| Err(LsedaError::InvalidArgument(format!("LocalCsr: {s}")));
        if self.indptr.len() != (self.rows.end - self.rows.start) as usize + 1 {
            return bad("indptr length");
        }
        if self.indices.len() != self.data.len()
            || self.indptr.last().copied() != Some(self.indices.len() as u64)
        {
            return bad("lengths");
        }
        for r in 0..self.n_rows() {
            if self.indptr[r] > self.indptr[r + 1] {
                return bad("indptr not monotone");
            }
            let row = &self.indices[self.row_range(r)];
            if row.windows(2).any(|w| w[0] >= w[1])
                || row.last().is_some_and(|&c| c as u64 >= n_cols)
            {
                return bad("columns not strictly increasing or out of range");
            }
        }
        Ok(())
    }
}

/// Serial brute-force kNN of rows `rows` (global ids) of `x` (`n x d`, all points) against all points, squared
/// euclidean in f64 then `sqrt` to f32; each row's `k` nearest including the point itself at column 0 (ties by id).
pub fn knn_bruteforce(x: &[f32], d: usize, rows: Range<u64>, k: usize) -> KnnRows {
    let n = x.len() / d.max(1);
    let k = k.min(n);
    let one = |i: usize| -> (Vec<i64>, Vec<f32>) {
        let xi = &x[i * d..(i + 1) * d];
        let mut c: Vec<(f64, usize)> = (0..n)
            .map(|j| {
                let xj = &x[j * d..(j + 1) * d];
                let s: f64 = xi
                    .iter()
                    .zip(xj)
                    .map(|(&a, &b)| (a as f64 - b as f64) * (a as f64 - b as f64))
                    .sum();
                (if j == i { -1.0 } else { s }, j)
            })
            .collect();
        c.select_nth_unstable_by(k - 1, |a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        c.truncate(k);
        c.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        (
            c.iter().map(|p| p.1 as i64).collect(),
            c.iter().map(|p| p.0.max(0.0).sqrt() as f32).collect(),
        )
    };
    let ids: Vec<usize> = (rows.start as usize..rows.end as usize).collect();
    #[cfg(feature = "rayon")]
    let per: Vec<(Vec<i64>, Vec<f32>)> = {
        use rayon::prelude::*;
        ids.par_iter().map(|&i| one(i)).collect()
    };
    #[cfg(not(feature = "rayon"))]
    let per: Vec<(Vec<i64>, Vec<f32>)> = ids.iter().map(|&i| one(i)).collect();
    let mut out = KnnRows {
        rows,
        k,
        indices: Vec::with_capacity(ids.len() * k),
        dists: Vec::with_capacity(ids.len() * k),
    };
    for (a, b) in per {
        out.indices.extend(a);
        out.dists.extend(b);
    }
    out
}

/// Serial transpose of a matrix given by all of its rows (`g.rows` must be `0..n_rows`): the rows of `g^T` for
/// columns `0..n_cols`, sources increasing within a row.
pub fn transpose_local(g: &LocalCsr, n_cols: u64) -> LocalCsr {
    let nc = n_cols as usize;
    let mut cnt = vec![0u64; nc + 1];
    for &c in &g.indices {
        cnt[c as usize + 1] += 1;
    }
    for i in 0..nc {
        cnt[i + 1] += cnt[i];
    }
    let mut at = cnt.clone();
    let mut indices = vec![0u32; g.nnz()];
    let mut data = vec![0f32; g.nnz()];
    for r in 0..g.n_rows() {
        let src = (g.rows.start + r as u64) as u32;
        for e in g.row_range(r) {
            let c = g.indices[e] as usize;
            let p = at[c] as usize;
            indices[p] = src;
            data[p] = g.data[e];
            at[c] += 1;
        }
    }
    LocalCsr {
        rows: 0..n_cols,
        indptr: cnt,
        indices,
        data,
    }
}

/// The rows of a kNN graph as a sparse distance matrix: row `i` holds `(j, d_ij)` for its neighbours `j != i`
/// (missing neighbours `-1` skipped), columns increasing; a neighbour listed twice keeps its smaller distance.
pub fn knn_to_csr(knn: &KnnRows) -> LocalCsr {
    let nl = knn.len();
    let mut out = LocalCsr::empty(knn.rows.clone());
    let mut row: Vec<(u32, f32)> = Vec::with_capacity(knn.k);
    for r in 0..nl {
        let i = knn.rows.start + r as u64;
        row.clear();
        for s in 0..knn.k {
            let j = knn.indices[r * knn.k + s];
            if j >= 0 && j as u64 != i {
                row.push((j as u32, knn.dists[r * knn.k + s]));
            }
        }
        row.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        row.dedup_by_key(|e| e.0);
        for &(j, d) in &row {
            out.indices.push(j);
            out.data.push(d);
        }
        out.indptr[r + 1] = out.indices.len() as u64;
    }
    out
}

/// The union of two matrices with the same rows (columns increasing in both), the smaller weight where both hold an
/// entry: `min(A, A^T)` symmetrizes a distance graph.
pub fn merge_min(a: &LocalCsr, b: &LocalCsr) -> Result<LocalCsr, LsedaError> {
    if a.rows != b.rows {
        return Err(LsedaError::InvalidArgument(
            "merge_min: different rows".into(),
        ));
    }
    let mut out = LocalCsr::empty(a.rows.clone());
    out.indices.reserve(a.nnz() + b.nnz());
    out.data.reserve(a.nnz() + b.nnz());
    for r in 0..a.n_rows() {
        let (ra, rb) = (a.row_range(r), b.row_range(r));
        let (mut i, mut j) = (ra.start, rb.start);
        while i < ra.end || j < rb.end {
            let ca = (i < ra.end).then(|| a.indices[i]);
            let cb = (j < rb.end).then(|| b.indices[j]);
            match (ca, cb) {
                (Some(x), Some(y)) if x == y => {
                    out.indices.push(x);
                    let (wa, wb) = (a.data[i], b.data[j]);
                    out.data
                        .push(if wb.total_cmp(&wa).is_lt() { wb } else { wa });
                    i += 1;
                    j += 1;
                }
                (Some(x), Some(y)) if x < y => {
                    out.indices.push(x);
                    out.data.push(a.data[i]);
                    i += 1;
                }
                (Some(x), None) => {
                    out.indices.push(x);
                    out.data.push(a.data[i]);
                    i += 1;
                }
                (_, Some(y)) => {
                    out.indices.push(y);
                    out.data.push(b.data[j]);
                    j += 1;
                }
                (None, None) => break,
            }
        }
        out.indptr[r + 1] = out.indices.len() as u64;
    }
    Ok(out)
}

/// Serial minimum spanning forest of a symmetric graph given by all of its rows (`g.rows == 0..n`), by Kruskal with
/// the order `(w, min, max)` of [`boruvka`](self) (IEEE totalOrder on `w`): the oracle of the distributed Borůvka,
/// which must return the same edge set. Edges as `(min, max, w)`, in increasing order; plus the number of trees.
pub fn msf_kruskal(g: &LocalCsr) -> (Vec<(u32, u32, f32)>, u64) {
    let n = g.n_rows();
    let mut e: Vec<(u32, u32, f32)> = Vec::with_capacity(g.nnz() / 2);
    for r in 0..n {
        for k in g.row_range(r) {
            let c = g.indices[k];
            if (c as usize) > r {
                e.push((r as u32, c, g.data[k]));
            }
        }
    }
    e.sort_unstable_by(|x, y| x.2.total_cmp(&y.2).then(x.0.cmp(&y.0)).then(x.1.cmp(&y.1)));
    let mut ds = union_find::DisjointSet::new(n);
    let mut out = Vec::with_capacity(n.saturating_sub(1));
    for (a, b, w) in e {
        if ds.union(a, b) {
            out.push((a, b, w));
        }
    }
    let trees = n as u64 - out.len() as u64;
    (out, trees)
}

/// [`merge_min`] with a tie key per entry (`ka` aligned with `a.indices`, `kb` with `b.indices`): where both hold an
/// entry, the one with the smaller `(weight, key)` is kept, with its key.
pub fn merge_min_keyed(
    a: &LocalCsr,
    ka: &[u64],
    b: &LocalCsr,
    kb: &[u64],
) -> Result<(LocalCsr, Vec<u64>), LsedaError> {
    if a.rows != b.rows || ka.len() != a.nnz() || kb.len() != b.nnz() {
        return Err(LsedaError::InvalidArgument(
            "merge_min_keyed: different rows or key lengths".into(),
        ));
    }
    let mut out = LocalCsr::empty(a.rows.clone());
    let mut keys = Vec::with_capacity(a.nnz() + b.nnz());
    for r in 0..a.n_rows() {
        let (ra, rb) = (a.row_range(r), b.row_range(r));
        let (mut i, mut j) = (ra.start, rb.start);
        while i < ra.end || j < rb.end {
            let ca = (i < ra.end).then(|| a.indices[i]);
            let cb = (j < rb.end).then(|| b.indices[j]);
            let take_a = match (ca, cb) {
                (Some(x), Some(y)) if x == y => {
                    let lt = b.data[j]
                        .total_cmp(&a.data[i])
                        .then(kb[j].cmp(&ka[i]))
                        .is_lt();
                    if lt {
                        i += 1;
                        false
                    } else {
                        j += 1;
                        true
                    }
                }
                (Some(x), Some(y)) => x < y,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if take_a {
                out.indices.push(a.indices[i]);
                out.data.push(a.data[i]);
                keys.push(ka[i]);
                i += 1;
            } else {
                out.indices.push(b.indices[j]);
                out.data.push(b.data[j]);
                keys.push(kb[j]);
                j += 1;
            }
        }
        out.indptr[r + 1] = out.indices.len() as u64;
    }
    Ok((out, keys))
}

/// [`msf_kruskal`] with the order `(w, key)` (`keys` aligned with `g.indices`, equal on both directions of an
/// edge): the oracle of [`boruvka::boruvka_msf_keyed`]. Edges as `(min, max, w)` in increasing `(w, key)` order.
pub fn msf_kruskal_keyed(g: &LocalCsr, keys: &[u64]) -> (Vec<(u32, u32, f32)>, u64) {
    let n = g.n_rows();
    let mut e: Vec<(u32, u32, f32, u64)> = Vec::with_capacity(g.nnz() / 2);
    for r in 0..n {
        for k in g.row_range(r) {
            let c = g.indices[k];
            if (c as usize) > r {
                e.push((r as u32, c, g.data[k], keys[k]));
            }
        }
    }
    e.sort_unstable_by(|x, y| x.2.total_cmp(&y.2).then(x.3.cmp(&y.3)));
    let mut ds = union_find::DisjointSet::new(n);
    let mut out = Vec::with_capacity(n.saturating_sub(1));
    for (a, b, w, _) in e {
        if ds.union(a, b) {
            out.push((a, b, w));
        }
    }
    let trees = n as u64 - out.len() as u64;
    (out, trees)
}

/// The remote columns of a CSR's entries held on the PE of rows `rows`: the sorted distinct remote ids `rem` and,
/// for every entry, its slot in a table of `rows.len() + rem.len()` values (`c - rows.start` for a local column,
/// `rows.len() + i` for `rem[i]`). One sort of the remote entries (parallel with `rayon`), no search per entry.
pub fn column_slots(indices: &[u32], rows: std::ops::Range<u64>) -> (Vec<u64>, Vec<u32>) {
    let (lo, nl) = (rows.start, (rows.end - rows.start) as usize);
    let mut slot = vec![0u32; indices.len()];
    let mut remote: Vec<(u32, u32)> = Vec::new();
    for (e, &c) in indices.iter().enumerate() {
        if rows.contains(&(c as u64)) {
            slot[e] = (c as u64 - lo) as u32;
        } else {
            remote.push((c, e as u32));
        }
    }
    #[cfg(feature = "rayon")]
    {
        use rayon::prelude::*;
        remote.par_sort_unstable();
    }
    #[cfg(not(feature = "rayon"))]
    remote.sort_unstable();
    let mut rem: Vec<u64> = Vec::new();
    for &(c, e) in &remote {
        if rem.last() != Some(&(c as u64)) {
            rem.push(c as u64);
        }
        slot[e as usize] = (nl + rem.len() - 1) as u32;
    }
    (rem, slot)
}
