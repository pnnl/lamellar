//! Structured Gaussian elimination mod p with a dense finish (port of the application's `structured.rs`, with
//! original row/column indices tracked for certificates).
//!
//! Each round:
//! 0. **Deduplicate** rows and columns up to a nonzero scalar (hash of the normalised vector, then an exact
//!    comparison): proportional rows or columns do not change the rank. The first of each class in index order is
//!    kept.
//! 1. **Peel** singletons, without arithmetic: a column with one entry makes its row a pivot; a row with one entry
//!    makes its column a pivot. Repeat; drop empty rows and columns.
//! 2. **Dense finish** by the [`DenseRank`] engine when the remainder is small, or dense enough and not too large
//!    (integer density test).
//! 3. Otherwise one round of pivots ([`PivotRule`]) and the Schur complement on the non-pivot rows and columns.
//!
//! If the Schur complement would exceed `fill_limit` entries, or the rounds run out, the remainder goes to the
//! sparse [`incremental_echelon`](super::incremental_echelon).
//!
//! **Why the pivots are a certificate.** Every step is a Gaussian elimination step on the current Schur complement
//! (dedup drops rows or columns that are multiples of kept ones; a column singleton `(r, c)` leaves the other rows
//! unchanged; a row singleton `(r, c)` zeroes column `c` of the other rows, which is their Schur complement; the
//! pivot rounds and the finishes pick a nonsingular pivot block of the current matrix). So the union of the pivots,
//! in original indices, is a nonsingular `r x r` submatrix of the input.

use super::ElimError;
use super::dense::{DenseMat, DenseRank};
use super::echelon::incremental_echelon_rows;
use crate::modp::field::{PrimeField, mix64};
use crate::modp::spmm::ModpValue;
use crate::sparse::CsrMatrix;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::time::Instant;

/// The pivot rule of the sparse rounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PivotRule {
    /// Faugère-Lachartre style (the application's rule): columns by increasing weight, each row leads with its
    /// lightest column, each leading column takes the sparsest row; the pivot rows are triangular, so all are accepted
    /// in one round and the Schur complement is formed in parallel.
    LightColumn,
    /// Markowitz: accept pivots of minimal `(r_i - 1)(c_j - 1)` among `candidates` per round, subject to the pivots of
    /// one round being independent (each accepted pivot row is zero on the other accepted pivot columns). Less
    /// fill-in, more rounds.
    Markowitz {
        /// pivots tried per round (at least 1)
        candidates: usize,
    },
}

/// Options of [`structured_rank`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct StructuredOpts {
    /// Drop rows and columns proportional to an earlier one.
    pub dedup: bool,
    /// The pivot rule of the sparse rounds.
    pub pivot: PivotRule,
    /// Rounds before the sparse fallback.
    pub max_rounds: usize,
    /// Stop the sparse rounds when a Schur complement would exceed this many stored entries.
    pub fill_limit: u64,
    /// Dense finish when `rows * cols <= dense_small`, or when `rows * cols <= dense_max` and
    /// `nnz * 1_000_000 >= dense_min_density_ppm * rows * cols` (integer test).
    pub dense_small: u64,
    /// See `dense_small`.
    pub dense_max: u64,
    /// See `dense_small`.
    pub dense_min_density_ppm: u64,
    /// Keep original row/column indices (for certificates; one u32 per row and column per round).
    pub track_indices: bool,
    /// Use rayon. A no-op without the `rayon` feature; never changes results.
    pub par: bool,
}

impl Default for StructuredOpts {
    fn default() -> Self {
        Self {
            dedup: true,
            pivot: PivotRule::LightColumn,
            max_rounds: 64,
            fill_limit: 400_000_000,
            dense_small: 1_000_000,
            dense_max: 150_000_000,
            dense_min_density_ppm: 200_000,
            track_indices: false,
            par: true,
        }
    }
}

impl StructuredOpts {
    /// The defaults ([`Default`]): dedup, `LightColumn`, 64 rounds, fill limit `4e8`, dense finish below `1e6`
    /// entries (or `1.5e8` at density 20 %), no index tracking, `par = true`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set [`Self::dedup`].
    #[must_use]
    pub fn with_dedup(mut self, v: bool) -> Self {
        self.dedup = v;
        self
    }

    /// Set [`Self::pivot`].
    #[must_use]
    pub fn with_pivot(mut self, v: PivotRule) -> Self {
        self.pivot = v;
        self
    }

    /// Set [`Self::max_rounds`].
    #[must_use]
    pub fn with_max_rounds(mut self, v: usize) -> Self {
        self.max_rounds = v;
        self
    }

    /// Set [`Self::fill_limit`].
    #[must_use]
    pub fn with_fill_limit(mut self, v: u64) -> Self {
        self.fill_limit = v;
        self
    }

    /// Set [`Self::dense_small`].
    #[must_use]
    pub fn with_dense_small(mut self, v: u64) -> Self {
        self.dense_small = v;
        self
    }

    /// Set [`Self::dense_max`].
    #[must_use]
    pub fn with_dense_max(mut self, v: u64) -> Self {
        self.dense_max = v;
        self
    }

    /// Set [`Self::dense_min_density_ppm`].
    #[must_use]
    pub fn with_dense_min_density_ppm(mut self, v: u64) -> Self {
        self.dense_min_density_ppm = v;
        self
    }

    /// Set [`Self::track_indices`].
    #[must_use]
    pub fn with_track_indices(mut self, v: bool) -> Self {
        self.track_indices = v;
        self
    }

    /// Set [`Self::par`].
    #[must_use]
    pub fn with_par(mut self, v: bool) -> Self {
        self.par = v;
        self
    }

    /// Check the options: `Markowitz { candidates }` at least 1.
    pub fn validate(&self) -> Result<(), &'static str> {
        if let PivotRule::Markowitz { candidates: 0 } = self.pivot {
            return Err("Markowitz candidates must be >= 1");
        }
        Ok(())
    }
}

/// One round of [`structured_rank`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RoundReport {
    /// (rows, cols, nnz) at the start
    pub before: (u64, u64, u64),
    /// after dedup
    pub after_dedup: (u64, u64, u64),
    /// pivots found by peeling
    pub peeled: u64,
    /// after peeling
    pub after_peel: (u64, u64, u64),
    /// pivots of the sparse round
    pub pivots: u64,
    /// seconds
    pub seconds: u64,
}

/// A dense or sparse finish.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DenseReport {
    /// rows
    pub rows: u64,
    /// cols
    pub cols: u64,
    /// stored entries
    pub nnz: u64,
    /// its rank
    pub rank: u64,
    /// milliseconds
    pub millis: u64,
}

/// The result of [`structured_rank`].
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct StructuredReport {
    /// the rank mod p
    pub rank: u64,
    /// one entry per round
    pub rounds: Vec<RoundReport>,
    /// the dense finish
    pub dense: Option<DenseReport>,
    /// the sparse (incremental echelon) finish
    pub sparse_tail: Option<DenseReport>,
    /// original `(row, col)` of every pivot, if `track_indices`: a nonsingular `rank x rank` submatrix
    pub pivots: Option<Vec<(u32, u32)>>,
}

/// The working matrix and the original indices of its rows and columns.
struct Work<E> {
    m: CsrMatrix<E>,
    rid: Vec<u32>,
    cid: Vec<u32>,
}

fn from_rows<E: Copy>(ncols: usize, rows: Vec<(Vec<u32>, Vec<E>)>) -> CsrMatrix<E> {
    let mut indptr = Vec::with_capacity(rows.len() + 1);
    indptr.push(0u64);
    let nnz: usize = rows.iter().map(|r| r.0.len()).sum();
    let (mut indices, mut vals) = (Vec::with_capacity(nnz), Vec::with_capacity(nnz));
    for (c, v) in rows {
        indices.extend_from_slice(&c);
        vals.extend_from_slice(&v);
        indptr.push(indices.len() as u64);
    }
    CsrMatrix {
        nrows: indptr.len() - 1,
        ncols,
        indptr,
        indices,
        vals,
    }
}

fn shape<E>(m: &CsrMatrix<E>) -> (u64, u64, u64) {
    (m.nrows as u64, m.ncols as u64, m.indices.len() as u64)
}

/// Keep one row of every class of rows equal up to a nonzero scalar (the first in row order); drop empty rows.
fn dedup_rows<F: PrimeField>(w: Work<F::Elem>, f: &F) -> Work<F::Elem> {
    let m = &w.m;
    let norm = |i: usize| -> (u64, Vec<F::Elem>) {
        let (c, v) = m.row(i);
        let inv = f.inv(v[0]).unwrap_or(f.one()); // stored entries are nonzero
        let nv: Vec<F::Elem> = v.iter().map(|&x| f.mul(x, inv)).collect();
        let h = c.iter().zip(&nv).fold(c.len() as u64, |h, (&c, &x)| {
            mix64(h ^ mix64(c as u64 ^ (f.to_canonical(x) << 20)))
        });
        (h, nv)
    };
    let mut keyed: Vec<(u64, u32)> = (0..m.nrows)
        .filter(|&i| m.indptr[i + 1] > m.indptr[i])
        .map(|i| (norm(i).0, i as u32))
        .collect();
    keyed.sort_unstable();
    let mut keep = vec![false; m.nrows];
    let mut g = 0;
    while g < keyed.len() {
        let mut e = g + 1;
        while e < keyed.len() && keyed[e].0 == keyed[g].0 {
            e += 1;
        }
        if e == g + 1 {
            keep[keyed[g].1 as usize] = true;
        } else {
            // keyed is sorted by (hash, row), so the first of each distinct row is kept
            let mut reps: Vec<(usize, Vec<F::Elem>)> = Vec::new();
            for &(_, i) in &keyed[g..e] {
                let (i, nv) = (i as usize, norm(i as usize).1);
                if !reps
                    .iter()
                    .any(|(j, v)| m.row(*j).0 == m.row(i).0 && *v == nv)
                {
                    reps.push((i, nv));
                    keep[i] = true;
                }
            }
        }
        g = e;
    }
    let idx: Vec<usize> = (0..m.nrows).filter(|&i| keep[i]).collect();
    let rows = idx
        .iter()
        .map(|&i| {
            let (c, v) = m.row(i);
            (c.to_vec(), v.to_vec())
        })
        .collect();
    Work {
        m: from_rows(m.ncols, rows),
        rid: idx.iter().map(|&i| w.rid[i]).collect(),
        cid: w.cid,
    }
}

fn transpose_work<E: crate::sparse::SparseValue>(w: Work<E>) -> Work<E> {
    Work {
        m: w.m.transpose(),
        rid: w.cid,
        cid: w.rid,
    }
}

/// Peel singletons. Returns the pivots (current indices) and the remainder on compacted rows and columns.
fn peel<E: Copy>(w: Work<E>) -> (Vec<(u32, u32)>, Work<E>) {
    let m = &w.m;
    let (nr, nc) = (m.nrows, m.ncols);
    let mut col_rows: Vec<Vec<u32>> = vec![Vec::new(); nc];
    for i in 0..nr {
        for &c in m.row(i).0 {
            col_rows[c as usize].push(i as u32);
        }
    }
    let mut row_cnt: Vec<u32> = (0..nr)
        .map(|i| (m.indptr[i + 1] - m.indptr[i]) as u32)
        .collect();
    let mut col_cnt: Vec<u32> = col_rows.iter().map(|r| r.len() as u32).collect();
    let mut row_alive: Vec<bool> = row_cnt.iter().map(|&n| n > 0).collect();
    let mut col_alive: Vec<bool> = col_cnt.iter().map(|&n| n > 0).collect();
    enum It {
        Col(u32),
        Row(u32),
    }
    let mut stack: Vec<It> = Vec::new();
    stack.extend(
        (0..nc as u32)
            .filter(|&c| col_cnt[c as usize] == 1)
            .map(It::Col),
    );
    stack.extend(
        (0..nr as u32)
            .filter(|&r| row_cnt[r as usize] == 1)
            .map(It::Row),
    );
    let mut piv = Vec::new();
    while let Some(it) = stack.pop() {
        match it {
            It::Col(c) => {
                let c = c as usize;
                if !col_alive[c] || col_cnt[c] != 1 {
                    continue;
                }
                let Some(&r) = col_rows[c].iter().find(|&&r| row_alive[r as usize]) else {
                    continue;
                };
                let r = r as usize;
                piv.push((r as u32, c as u32));
                row_alive[r] = false;
                col_alive[c] = false;
                for &c2 in m.row(r).0 {
                    let c2 = c2 as usize;
                    if col_alive[c2] {
                        col_cnt[c2] -= 1;
                        match col_cnt[c2] {
                            0 => col_alive[c2] = false,
                            1 => stack.push(It::Col(c2 as u32)),
                            _ => {}
                        }
                    }
                }
            }
            It::Row(r) => {
                let r = r as usize;
                if !row_alive[r] || row_cnt[r] != 1 {
                    continue;
                }
                let Some(&c) = m.row(r).0.iter().find(|&&c| col_alive[c as usize]) else {
                    continue;
                };
                let c = c as usize;
                piv.push((r as u32, c as u32));
                row_alive[r] = false;
                col_alive[c] = false;
                for &r2 in &col_rows[c] {
                    let r2 = r2 as usize;
                    if row_alive[r2] {
                        row_cnt[r2] -= 1;
                        match row_cnt[r2] {
                            0 => row_alive[r2] = false,
                            1 => stack.push(It::Row(r2 as u32)),
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    let mut newcol = vec![u32::MAX; nc];
    let mut cid = Vec::new();
    for c in 0..nc {
        if col_alive[c] {
            newcol[c] = cid.len() as u32;
            cid.push(w.cid[c]);
        }
    }
    let mut rid = Vec::new();
    let mut rows = Vec::new();
    for i in 0..nr {
        if !row_alive[i] {
            continue;
        }
        let (c, v) = m.row(i);
        let mut out = (Vec::new(), Vec::new());
        for (&c, &v) in c.iter().zip(v) {
            if col_alive[c as usize] {
                out.0.push(newcol[c as usize]);
                out.1.push(v);
            }
        }
        if !out.0.is_empty() {
            rows.push(out);
            rid.push(w.rid[i]);
        }
    }
    let piv = piv
        .into_iter()
        .map(|(r, c)| (w.rid[r as usize], w.cid[c as usize]))
        .collect();
    (
        piv,
        Work {
            m: from_rows(cid.len(), rows),
            rid,
            cid,
        },
    )
}

/// Choose the pivots of one round: `(row, col)` in current indices, and the column order (`pos`) under which every
/// pivot row is zero on the pivot columns before its own.
fn choose_pivots<E: Copy>(m: &CsrMatrix<E>, rule: PivotRule) -> (Vec<(u32, u32)>, Vec<u32>) {
    let (nr, nc) = (m.nrows, m.ncols);
    let mut cnt = vec![0u32; nc];
    for &c in &m.indices {
        cnt[c as usize] += 1;
    }
    let len = |r: usize| m.indptr[r + 1] - m.indptr[r];
    match rule {
        PivotRule::LightColumn => {
            let mut by_weight: Vec<u32> = (0..nc as u32).collect();
            by_weight.sort_by_key(|&c| (cnt[c as usize], c));
            let mut pos = vec![0u32; nc];
            for (p, &c) in by_weight.iter().enumerate() {
                pos[c as usize] = p as u32;
            }
            let mut lead_row = vec![u32::MAX; nc];
            for i in 0..nr {
                let (c, _) = m.row(i);
                let Some(&l) = c.iter().min_by_key(|&&c| pos[c as usize]) else {
                    continue;
                };
                let cur = lead_row[l as usize];
                if cur == u32::MAX || len(i) < len(cur as usize) {
                    lead_row[l as usize] = i as u32;
                }
            }
            let piv = (0..nc)
                .filter(|&c| lead_row[c] != u32::MAX)
                .map(|c| (lead_row[c], c as u32))
                .collect();
            (piv, pos)
        }
        PivotRule::Markowitz { candidates } => {
            let mut cand: Vec<(u64, u32, u32)> = Vec::new();
            for i in 0..nr {
                let (c, _) = m.row(i);
                for &cj in c {
                    let cost = (len(i) - 1) * (cnt[cj as usize] as u64 - 1);
                    cand.push((cost, i as u32, cj));
                }
            }
            cand.sort_unstable();
            let mut row_used = vec![false; nr];
            let mut col_used = vec![false; nc];
            // a pivot row must be zero on every accepted pivot column, and accepted rows zero on its column
            let mut col_blocked = vec![false; nc];
            let mut piv: Vec<(u32, u32)> = Vec::new();
            let mut col_rows: Vec<Vec<u32>> = vec![Vec::new(); nc];
            for i in 0..nr {
                for &c in m.row(i).0 {
                    col_rows[c as usize].push(i as u32);
                }
            }
            let mut row_blocked = vec![false; nr];
            for &(_, i, c) in cand.iter() {
                if piv.len() >= candidates.max(1) {
                    break;
                }
                let (iu, cu) = (i as usize, c as usize);
                if row_used[iu] || col_used[cu] || row_blocked[iu] || col_blocked[cu] {
                    continue;
                }
                piv.push((i, c));
                row_used[iu] = true;
                col_used[cu] = true;
                for &c2 in m.row(iu).0 {
                    col_blocked[c2 as usize] = true;
                }
                for &r2 in &col_rows[cu] {
                    row_blocked[r2 as usize] = true;
                }
            }
            let pos = (0..nc as u32).collect();
            (piv, pos)
        }
    }
}

/// Schur complement after the pivots (current indices). Returns None if it would exceed `fill_limit` entries.
fn schur<F: PrimeField>(
    w: &Work<F::Elem>,
    f: &F,
    piv: &[(u32, u32)],
    pos: &[u32],
    fill_limit: u64,
    par: bool,
) -> Result<Option<Work<F::Elem>>, ElimError> {
    let m = &w.m;
    let (nr, nc) = (m.nrows, m.ncols);
    let mut by_pos = vec![0u32; nc];
    for (c, &p) in pos.iter().enumerate() {
        by_pos[p as usize] = c as u32;
    }
    let mut piv_of_col = vec![u32::MAX; nc];
    let mut is_piv_row = vec![false; nr];
    let mut prow: Vec<(Vec<u32>, Vec<F::Elem>)> = Vec::with_capacity(piv.len());
    for &(r, c) in piv {
        is_piv_row[r as usize] = true;
        piv_of_col[c as usize] = prow.len() as u32;
        let (cs, vs) = m.row(r as usize);
        let k = cs
            .iter()
            .position(|&x| x == c)
            .ok_or(ElimError::Internal("pivot not stored"))?;
        let inv = f.inv(vs[k]).ok_or(ElimError::Internal("zero pivot"))?;
        prow.push((cs.to_vec(), vs.iter().map(|&v| f.mul(v, inv)).collect()));
    }
    let mut newcol = vec![u32::MAX; nc];
    let mut cid = Vec::new();
    for c in 0..nc {
        if piv_of_col[c] == u32::MAX {
            newcol[c] = cid.len() as u32;
            cid.push(w.cid[c]);
        }
    }
    let others: Vec<u32> = (0..nr as u32)
        .filter(|&i| !is_piv_row[i as usize])
        .collect();
    let reduce = |acc: &mut Vec<F::Elem>,
                  stamp: &mut Vec<u32>,
                  nzl: &mut Vec<u32>,
                  heap: &mut BinaryHeap<Reverse<u32>>,
                  i: u32| {
        nzl.clear();
        let (cs, vs) = m.row(i as usize);
        for (&c, &v) in cs.iter().zip(vs) {
            stamp[c as usize] = i;
            acc[c as usize] = v;
            nzl.push(c);
            if piv_of_col[c as usize] != u32::MAX {
                heap.push(Reverse(pos[c as usize]));
            }
        }
        while let Some(Reverse(p)) = heap.pop() {
            let c = by_pos[p as usize] as usize;
            let fct = acc[c];
            if f.is_zero(fct) {
                continue;
            }
            let (pc, pv) = &prow[piv_of_col[c] as usize];
            for (&c2, &v2) in pc.iter().zip(pv) {
                let c2u = c2 as usize;
                if stamp[c2u] != i {
                    stamp[c2u] = i;
                    acc[c2u] = f.zero();
                    nzl.push(c2);
                    if piv_of_col[c2u] != u32::MAX {
                        heap.push(Reverse(pos[c2u]));
                    }
                }
                acc[c2u] = f.sub(acc[c2u], f.mul(fct, v2));
            }
        }
        let mut e: Vec<(u32, F::Elem)> = nzl
            .iter()
            .filter(|&&c| piv_of_col[c as usize] == u32::MAX && !f.is_zero(acc[c as usize]))
            .map(|&c| (newcol[c as usize], acc[c as usize]))
            .collect();
        e.sort_unstable_by_key(|x| x.0);
        e.dedup_by_key(|x| x.0);
        e.into_iter()
            .unzip::<u32, F::Elem, Vec<u32>, Vec<F::Elem>>()
    };
    let init = || {
        (
            vec![f.zero(); nc],
            vec![u32::MAX; nc],
            Vec::<u32>::new(),
            BinaryHeap::<Reverse<u32>>::new(),
        )
    };
    let rows: Vec<(Vec<u32>, Vec<F::Elem>)>;
    #[cfg(feature = "rayon")]
    {
        use rayon::prelude::*;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
        let total = AtomicU64::new(0);
        let over = AtomicBool::new(false);
        #[allow(clippy::type_complexity)]
        let work = |st: &mut (Vec<F::Elem>, Vec<u32>, Vec<u32>, BinaryHeap<Reverse<u32>>),
                    i: &u32| {
            if over.load(Relaxed) {
                return (Vec::new(), Vec::new());
            }
            let r = reduce(&mut st.0, &mut st.1, &mut st.2, &mut st.3, *i);
            if total.fetch_add(r.0.len() as u64, Relaxed) + r.0.len() as u64 > fill_limit {
                over.store(true, Relaxed);
            }
            r
        };
        rows = if par {
            others.par_iter().map_init(init, work).collect()
        } else {
            let mut st = init();
            others.iter().map(|i| work(&mut st, i)).collect()
        };
        if over.load(Relaxed) {
            return Ok(None);
        }
    }
    #[cfg(not(feature = "rayon"))]
    {
        let _ = par;
        let mut st = init();
        let mut total = 0u64;
        let mut r = Vec::with_capacity(others.len());
        for &i in &others {
            let x = reduce(&mut st.0, &mut st.1, &mut st.2, &mut st.3, i);
            total += x.0.len() as u64;
            if total > fill_limit {
                return Ok(None);
            }
            r.push(x);
        }
        rows = r;
    }
    let mut rid = Vec::new();
    let mut keep = Vec::new();
    for (k, r) in rows.into_iter().enumerate() {
        if !r.0.is_empty() {
            rid.push(w.rid[others[k] as usize]);
            keep.push(r);
        }
    }
    Ok(Some(Work {
        m: from_rows(cid.len(), keep),
        rid,
        cid,
    }))
}

fn millis(t: Instant) -> u64 {
    t.elapsed().as_millis() as u64
}

/// Rank by structured elimination: dedup, peel, pivot rounds with Schur complements, dense finish by `dense` (or
/// the sparse incremental echelon if the fill limit is hit or the rounds run out).
pub fn structured_rank<F: PrimeField, V: ModpValue<F>, D: DenseRank<F>>(
    a: &CsrMatrix<V>,
    f: &F,
    opts: &StructuredOpts,
    dense: &mut D,
) -> Result<StructuredReport, ElimError> {
    opts.validate().map_err(ElimError::InvalidOpts)?;
    if a.nrows >= u32::MAX as usize || a.ncols >= u32::MAX as usize {
        return Err(ElimError::TooLarge);
    }
    let m = CsrMatrix {
        nrows: a.nrows,
        ncols: a.ncols,
        indptr: a.indptr.clone(),
        indices: a.indices.clone(),
        vals: a.vals.iter().map(|&v| V::elem(f, v)).collect(),
    };
    // drop zeros mod p (small-integer values can be 0 mod p)
    let rows = (0..m.nrows)
        .map(|i| {
            let (c, v) = m.row(i);
            c.iter()
                .zip(v)
                .filter(|(_, v)| !f.is_zero(**v))
                .map(|(&c, &v)| (c, v))
                .unzip()
        })
        .collect();
    let mut w = Work {
        m: from_rows(a.ncols, rows),
        rid: (0..a.nrows as u32).collect(),
        cid: (0..a.ncols as u32).collect(),
    };
    let mut rep = StructuredReport::default();
    let mut pivots: Vec<(u32, u32)> = Vec::new();
    for _ in 0..opts.max_rounds {
        let t = Instant::now();
        let mut rd = RoundReport {
            before: shape(&w.m),
            ..Default::default()
        };
        if opts.dedup {
            w = dedup_rows(w, f);
            w = transpose_work(dedup_rows(transpose_work(w), f));
        }
        rd.after_dedup = shape(&w.m);
        let (pp, w2) = peel(w);
        rd.peeled = pp.len() as u64;
        pivots.extend(pp);
        w = w2;
        rd.after_peel = shape(&w.m);
        if w.m.nnz() == 0 {
            rd.seconds = t.elapsed().as_secs();
            rep.rounds.push(rd);
            w.m = CsrMatrix::zeros(0, 0);
            break;
        }
        let area = w.m.nrows as u128 * w.m.ncols as u128;
        if area <= opts.dense_small as u128
            || (area <= opts.dense_max as u128
                && w.m.nnz() as u128 * 1_000_000 >= opts.dense_min_density_ppm as u128 * area)
        {
            rd.seconds = t.elapsed().as_secs();
            rep.rounds.push(rd);
            let t = Instant::now();
            let d = DenseMat::from_elems(*f, &w.m)?;
            let out = dense.rank(d)?;
            rep.dense = Some(DenseReport {
                rows: w.m.nrows as u64,
                cols: w.m.ncols as u64,
                nnz: w.m.nnz(),
                rank: out.rank as u64,
                millis: millis(t),
            });
            pivots.extend(
                out.pivots
                    .iter()
                    .map(|&(r, c)| (w.rid[r as usize], w.cid[c as usize])),
            );
            w.m = CsrMatrix::zeros(0, 0);
            break;
        }
        let (pv, pos) = choose_pivots(&w.m, opts.pivot);
        let Some(s) = schur(&w, f, &pv, &pos, opts.fill_limit, opts.par)? else {
            rd.seconds = t.elapsed().as_secs();
            rep.rounds.push(rd);
            break;
        };
        rd.pivots = pv.len() as u64;
        pivots.extend(
            pv.iter()
                .map(|&(r, c)| (w.rid[r as usize], w.cid[c as usize])),
        );
        w = s;
        rd.seconds = t.elapsed().as_secs();
        rep.rounds.push(rd);
    }
    if w.m.nnz() > 0 {
        let t = Instant::now();
        let (e, _) = incremental_echelon_rows(&w.m, f, |v| v, false)?;
        rep.sparse_tail = Some(DenseReport {
            rows: w.m.nrows as u64,
            cols: w.m.ncols as u64,
            nnz: w.m.nnz(),
            rank: e.rank as u64,
            millis: millis(t),
        });
        pivots.extend(
            e.pivot_rows
                .iter()
                .zip(&e.pivot_cols)
                .map(|(&r, &c)| (w.rid[r as usize], w.cid[c as usize])),
        );
    }
    rep.rank = pivots.len() as u64;
    if opts.track_indices {
        rep.pivots = Some(pivots);
    }
    Ok(rep)
}
