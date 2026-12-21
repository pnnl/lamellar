//! The reference sparse incremental echelon (port of the application's `rank_csr` / `rank_csr_pivots`), and its
//! back substitution for kernels.
//!
//! Same algorithm and choices as the reference kernel, so the pivots (not only the rank) agree with it for the same
//! `p`:
//! - rows are taken sparsest first (stable sort by stored entries per row);
//! - a new row is reduced in one pass over the stored pivots in insertion order (a min-heap of pivot indices);
//!   pivot rows are stored reduced against all earlier pivots and normalised to 1 at their pivot column;
//! - the pivot column of a new row is its nonzero column of smallest input count (ties: smallest index).

use super::ElimError;
use crate::modp::field::PrimeField;
use crate::modp::spmm::ModpValue;
use crate::sparse::CsrMatrix;

use std::cmp::Reverse;
use std::collections::BinaryHeap;

const NONE: u32 = u32::MAX;

/// The result of [`incremental_echelon`].
#[derive(Clone, Debug, Default)]
pub struct EchelonOut {
    /// the rank
    pub rank: usize,
    /// the input row of each pivot, in insertion order
    pub pivot_rows: Vec<u32>,
    /// the pivot column of each pivot, in insertion order
    pub pivot_cols: Vec<u32>,
    /// stored entries of the echelon form (pivot rows)
    pub echelon_nnz: u64,
    /// multiply-adds performed
    pub ops: u64,
}

/// The stored echelon rows (for back substitution).
pub(crate) struct EchelonRows<E> {
    pub pptr: Vec<usize>,
    pub pc: Vec<u32>,
    pub pv: Vec<E>,
}

/// Rank of `a` over `f` by the reference incremental echelon. `pivot_rows x pivot_cols` is a nonsingular
/// submatrix of `a` (the stored rows are triangular on the pivot columns).
pub fn incremental_echelon<F: PrimeField, V: ModpValue<F>>(
    a: &CsrMatrix<V>,
    f: &F,
) -> Result<EchelonOut, ElimError> {
    incremental_echelon_rows(a, f, |v| V::elem(f, v), false).map(|x| x.0)
}

pub(crate) fn incremental_echelon_rows<F: PrimeField, V: Copy>(
    a: &CsrMatrix<V>,
    f: &F,
    conv: impl Fn(V) -> F::Elem,
    leftmost: bool,
) -> Result<(EchelonOut, EchelonRows<F::Elem>), ElimError> {
    let (nrows, ncols) = (a.nrows, a.ncols);
    if ncols >= NONE as usize || nrows >= NONE as usize {
        return Err(ElimError::TooLarge);
    }
    let mut colcount = vec![0u32; ncols];
    for &c in &a.indices {
        colcount[c as usize] += 1;
    }
    let mut order: Vec<u32> = (0..nrows as u32).collect();
    order.sort_by_key(|&i| a.indptr[i as usize + 1] - a.indptr[i as usize]); // stable
    let kmax = nrows.min(ncols);
    let mut piv_of_col = vec![NONE; ncols];
    let mut acc = vec![f.zero(); ncols];
    let mut stamp = vec![NONE; ncols];
    let mut nzl: Vec<u32> = Vec::with_capacity(ncols);
    let mut pc: Vec<u32> = Vec::new();
    let mut pv: Vec<F::Elem> = Vec::new();
    let mut pptr: Vec<usize> = Vec::with_capacity(kmax + 1);
    pptr.push(0);
    let mut pcol: Vec<u32> = Vec::with_capacity(kmax);
    let mut prow: Vec<u32> = Vec::with_capacity(kmax);
    let mut done = vec![NONE; kmax];
    let mut heap: BinaryHeap<Reverse<u32>> = BinaryHeap::new();
    let mut ops = 0u64;
    for (ii, &i) in order.iter().enumerate() {
        let ii = ii as u32;
        nzl.clear();
        let (cols, vals) = a.row(i as usize);
        for (&c, &v) in cols.iter().zip(vals) {
            let v = conv(v);
            if f.is_zero(v) {
                continue;
            }
            let cu = c as usize;
            if stamp[cu] != ii {
                stamp[cu] = ii;
                acc[cu] = v;
                nzl.push(c);
            } else {
                acc[cu] = f.add(acc[cu], v);
            }
        }
        for &c in &nzl {
            let j = piv_of_col[c as usize];
            if j != NONE {
                heap.push(Reverse(j));
            }
        }
        while let Some(Reverse(j)) = heap.pop() {
            let ju = j as usize;
            if done[ju] == ii {
                continue;
            }
            done[ju] = ii;
            let fct = acc[pcol[ju] as usize];
            if f.is_zero(fct) {
                continue;
            }
            let (r0, r1) = (pptr[ju], pptr[ju + 1]);
            ops += (r1 - r0) as u64;
            for k in r0..r1 {
                let c = pc[k];
                let cu = c as usize;
                if stamp[cu] != ii {
                    stamp[cu] = ii;
                    acc[cu] = f.zero();
                    nzl.push(c);
                    let q = piv_of_col[cu];
                    if q != NONE && done[q as usize] != ii {
                        heap.push(Reverse(q));
                    }
                }
                acc[cu] = f.sub(acc[cu], f.mul(fct, pv[k]));
            }
        }
        let mut best = NONE;
        for &c in &nzl {
            if !f.is_zero(acc[c as usize])
                && (best == NONE
                    || (leftmost && c < best)
                    || (!leftmost && colcount[c as usize] < colcount[best as usize])
                    || (!leftmost && colcount[c as usize] == colcount[best as usize] && c < best))
            {
                best = c;
            }
        }
        if best != NONE {
            let inv = f
                .inv(acc[best as usize])
                .ok_or(ElimError::Internal("zero pivot"))?;
            nzl.sort_unstable();
            for &c in &nzl {
                let v = acc[c as usize];
                if !f.is_zero(v) {
                    pc.push(c);
                    pv.push(f.mul(v, inv));
                }
            }
            piv_of_col[best as usize] = pcol.len() as u32;
            pcol.push(best);
            prow.push(i);
            pptr.push(pc.len());
        }
    }
    let out = EchelonOut {
        rank: pcol.len(),
        pivot_rows: prow,
        pivot_cols: pcol,
        echelon_nnz: pc.len() as u64,
        ops,
    };
    Ok((out, EchelonRows { pptr, pc, pv }))
}

/// Back substitution: the reduced echelon rows (row `k` has 1 at `pivot_cols[k]` and 0 at every other pivot column),
/// as dense rows over the columns. Then the kernel basis is read as from an RREF.
pub(crate) fn back_substitute<F: PrimeField>(
    f: &F,
    ncols: usize,
    out: &EchelonOut,
    rows: &EchelonRows<F::Elem>,
) -> Vec<Vec<F::Elem>> {
    let r = out.rank;
    let mut dense: Vec<Vec<F::Elem>> = (0..r)
        .map(|k| {
            let mut v = vec![f.zero(); ncols];
            for t in rows.pptr[k]..rows.pptr[k + 1] {
                v[rows.pc[t] as usize] = rows.pv[t];
            }
            v
        })
        .collect();
    // row k is zero at the pivot columns of earlier pivots; eliminate those of later pivots, last first
    for k in (0..r).rev() {
        for j in k + 1..r {
            let c = dense[k][out.pivot_cols[j] as usize];
            if !f.is_zero(c) {
                let (lo, hi) = dense.split_at_mut(j);
                let rk = &mut lo[k];
                for (x, &y) in rk.iter_mut().zip(hi[0].iter()) {
                    if !f.is_zero(y) {
                        *x = f.sub(*x, f.mul(c, y));
                    }
                }
            }
        }
    }
    dense
}
