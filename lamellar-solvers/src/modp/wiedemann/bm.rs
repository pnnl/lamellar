//! The iterative matrix Berlekamp-Massey step as an order-basis (M-basis) computation (Beckermann-Labahn 1994;
//! Giorgi-Jeannerod-Villard 2003; the formulation of Thomé 2002 / Coppersmith 1994).
//!
//! With `S(x) = sum_i S_i x^i` (`b_u x b_v`), a column `[p~; q]` of an approximant basis of `[S(x) | -I]` at order
//! `L` with shift `(0^{b_v}, 1^{b_u})` and shifted degree `delta` satisfies `S p~ = q mod x^L` with `deg p~ <= delta`
//! and `deg q < delta`. Its reversal `p(x) = x^delta p~(1/x)` is a right generator column of nominal degree `delta`:
//! `sum_k S_{i+k} p_k = 0` for every `i` with `i + delta < L`. The `b_v` columns of smallest shifted degree of the
//! minimal basis form the matrix generator.
//!
//! One order step per sequence term, so the computation runs online on the root as the terms arrive. Cost per step
//! about `(b_u + b_v) b_u b_v deg` field operations, about `4 b N^2` in all for `b_u = b_v = b` (review M11).

use super::poly::{Poly, PolyMat, trim};
use crate::modp::field::PrimeField;

/// The online order basis.
pub(crate) struct MBasis<F: PrimeField> {
    f: F,
    bu: usize,
    bv: usize,
    /// sequence terms received, each b_u x b_v row-major
    terms: Vec<Vec<F::Elem>>,
    /// basis columns: col[j][row] polynomial, rows 0..b_v (p~) then b_v..b_v+b_u (q)
    cols: Vec<Vec<Poly<F::Elem>>>,
    /// shifted degrees
    s: Vec<usize>,
    /// consecutive steps in which the candidate generator did not change
    stable: usize,
}

impl<F: PrimeField> MBasis<F> {
    pub(crate) fn new(f: F, bu: usize, bv: usize) -> Self {
        let n = bu + bv;
        let cols = (0..n)
            .map(|j| {
                (0..n)
                    .map(|i| if i == j { vec![f.one()] } else { Vec::new() })
                    .collect()
            })
            .collect();
        let s = (0..n).map(|j| if j < bv { 0 } else { 1 }).collect();
        Self {
            f,
            bu,
            bv,
            terms: Vec::new(),
            cols,
            s,
            stable: 0,
        }
    }

    pub(crate) fn stable_steps(&self) -> usize {
        self.stable
    }

    /// Columns ordered by (shifted degree, index).
    fn order(&self) -> Vec<usize> {
        let mut o: Vec<usize> = (0..self.cols.len()).collect();
        o.sort_by_key(|&j| (self.s[j], j));
        o
    }

    /// The coefficient of x^k of `[S | -I] * col j` (b_u entries).
    fn residual(&self, j: usize, k: usize) -> Vec<F::Elem> {
        let f = &self.f;
        let (bu, bv) = (self.bu, self.bv);
        let col = &self.cols[j];
        let mut r = vec![f.zero(); bu];
        let mut acc = vec![f.acc_zero(); bu];
        let lazy = f.lazy_terms().max(1);
        let mut cnt = 0u64;
        for (t, s) in self.terms.iter().enumerate().take(k + 1) {
            let d = k - t; // S_t * p~_{k-t}
            for (l, pl) in col.iter().enumerate().take(bv) {
                let Some(&c) = pl.get(d) else { continue };
                if f.is_zero(c) {
                    continue;
                }
                for (i, a) in acc.iter_mut().enumerate() {
                    *a = f.acc_mul_add(*a, s[i * bv + l], c);
                }
                cnt += 1;
                if cnt == lazy {
                    for (ri, a) in r.iter_mut().zip(acc.iter_mut()) {
                        *ri = f.add(*ri, f.acc_reduce(*a));
                        *a = f.acc_zero();
                    }
                    cnt = 0;
                }
            }
        }
        for (ri, a) in r.iter_mut().zip(acc.iter()) {
            *ri = f.add(*ri, f.acc_reduce(*a));
        }
        for (i, ri) in r.iter_mut().enumerate() {
            if let Some(&c) = col[bv + i].get(k) {
                *ri = f.sub(*ri, c);
            }
        }
        r
    }

    /// Process one more term `S_k` (b_u x b_v, row-major, field representation). Returns whether the candidate
    /// generator (the b_v columns of smallest shifted degree) was unchanged in this step.
    pub(crate) fn push(&mut self, term: Vec<F::Elem>) -> bool {
        let f = self.f;
        let k = self.terms.len();
        self.terms.push(term);
        let order = self.order();
        let cand_before: Vec<(usize, usize)> = order
            .iter()
            .take(self.bv)
            .map(|&j| (j, self.s[j]))
            .collect();
        let mut res: Vec<Vec<F::Elem>> =
            (0..self.cols.len()).map(|j| self.residual(j, k)).collect();
        // pivots in processing order: (column, pivot row of its residual)
        let mut pivots: Vec<(usize, usize)> = Vec::new();
        let mut changed = vec![false; self.cols.len()];
        for &j in &order {
            for &(pj, pr) in &pivots {
                let c = res[j][pr];
                if f.is_zero(c) {
                    continue;
                }
                // col j -= (c / res[pj][pr]) * col pj
                let Some(inv) = f.inv(res[pj][pr]) else {
                    continue;
                };
                let fct = f.mul(c, inv);
                let rp = res[pj].clone();
                for (x, y) in res[j].iter_mut().zip(&rp) {
                    *x = f.sub(*x, f.mul(fct, *y));
                }
                let src = self.cols[pj].clone();
                for (e, s) in self.cols[j].iter_mut().zip(&src) {
                    let n = e.len().max(s.len());
                    e.resize(n, f.zero());
                    for (x, y) in e.iter_mut().zip(s) {
                        *x = f.sub(*x, f.mul(fct, *y));
                    }
                    trim(&f, e);
                }
                changed[j] = true;
            }
            if let Some(pr) = res[j].iter().position(|&x| !f.is_zero(x)) {
                pivots.push((j, pr));
            }
        }
        for &(j, _) in &pivots {
            for e in self.cols[j].iter_mut() {
                if !e.is_empty() {
                    e.insert(0, f.zero());
                }
            }
            self.s[j] += 1;
            changed[j] = true;
        }
        let order = self.order();
        let cand_after: Vec<(usize, usize)> = order
            .iter()
            .take(self.bv)
            .map(|&j| (j, self.s[j]))
            .collect();
        let unchanged = cand_before == cand_after && cand_after.iter().all(|&(j, _)| !changed[j]);
        self.stable = if unchanged { self.stable + 1 } else { 0 };
        unchanged
    }

    /// The matrix generator: the b_v columns of smallest shifted degree, reversed at their degree. Returns the
    /// column-major polynomial matrix and the nominal column degrees.
    pub(crate) fn generator(&self) -> (PolyMat<F::Elem>, Vec<usize>) {
        generator_from(&self.f, &self.cols, &self.s, self.bv)
    }
}

/// The generator of an order basis given by columns (`cols[j][row]`, rows `0..b_v` the `p~` part) and shifted
/// degrees `s`: the `b_v` columns of smallest `(s_j, j)`, each `p~` reversed at `s_j`.
pub(crate) fn generator_from<F: PrimeField>(
    f: &F,
    cols: &[Vec<Poly<F::Elem>>],
    s: &[usize],
    bv: usize,
) -> (PolyMat<F::Elem>, Vec<usize>) {
    let mut order: Vec<usize> = (0..cols.len()).collect();
    order.sort_by_key(|&j| (s[j], j));
    let mut out = Vec::with_capacity(bv);
    let mut degs = Vec::with_capacity(bv);
    for &j in order.iter().take(bv) {
        let d = s[j];
        let col: Vec<Poly<F::Elem>> = (0..bv)
            .map(|i| {
                let pt = &cols[j][i];
                let mut r = vec![f.zero(); d + 1];
                for (t, &c) in pt.iter().enumerate() {
                    if t <= d {
                        r[d - t] = c;
                    }
                }
                trim(f, &mut r);
                r
            })
            .collect();
        out.push(col);
        degs.push(d);
    }
    (out, degs)
}
