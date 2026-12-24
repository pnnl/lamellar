//! The fuzzy set union `A + A^T - A o A^T` (with `set_op_mix_ratio = mix`:
//! `mix (A + A^T - A o A^T) + (1 - mix) A o A^T`), merged in place into the storage of `A`.
//!
//! `A` holds this PE's rows; `A^T` its rows of the transpose (from [`crate::graph::transpose`]). The arrays of `A`
//! grow once to `nnz(A) + nnz(A^T)`; rows are merged from the last to the first, each from its end, into the
//! position `indptr_A[r] + indptr_AT[r]`, which never overwrites an entry not yet read; a forward pass then closes
//! the gaps left by the entries present in both and drops zeros. The peak is the grown `A` plus `A^T`: no third
//! graph is built.
//!
//! The arithmetic is umap-learn's compatibility path (scipy sparse arithmetic in f32): an entry present in both
//! becomes `(w + w') - w w'` (for `mix = 1`), an entry present once keeps its value, and zeros are eliminated.

use crate::error::LsedaError;
use crate::graph::LocalCsr;

/// Merge `at` (this PE's rows of `A^T`, same rows as `a`) into `a`: `a` becomes this PE's rows of the fuzzy union.
pub fn fuzzy_union_in_place(a: &mut LocalCsr, at: LocalCsr, mix: f32) -> Result<(), LsedaError> {
    let nl = a.n_rows();
    if at.n_rows() != nl || at.rows != a.rows {
        return Err(LsedaError::InvalidArgument(
            "fuzzy union: A and A^T rows differ".into(),
        ));
    }
    let both = |w: f32, wt: f32| -> f32 {
        let u = (w + wt) - w * wt;
        if mix == 1.0 {
            u
        } else {
            mix * u + (1.0 - mix) * (w * wt)
        }
    };
    let once = |w: f32| -> f32 { if mix == 1.0 { w } else { mix * w } };
    let total = a.nnz() + at.nnz();
    a.indices.resize(total, 0);
    a.data.resize(total, 0.0);
    let mut starts = vec![0usize; nl];
    let mut ends = vec![0usize; nl];
    for r in (0..nl).rev() {
        let (pa, pb) = (a.indptr[r] as usize, a.indptr[r + 1] as usize);
        let (ta, tb) = (at.indptr[r] as usize, at.indptr[r + 1] as usize);
        let end = pb + tb;
        let mut w = end;
        let (mut i, mut j) = (pb, tb);
        while i > pa || j > ta {
            let (c, v) = if i > pa && j > ta && a.indices[i - 1] == at.indices[j - 1] {
                i -= 1;
                j -= 1;
                (a.indices[i], both(a.data[i], at.data[j]))
            } else if j == ta || (i > pa && a.indices[i - 1] > at.indices[j - 1]) {
                i -= 1;
                (a.indices[i], once(a.data[i]))
            } else {
                j -= 1;
                (at.indices[j], once(at.data[j]))
            };
            w -= 1;
            // w >= pa + (i - pa) + (j - ta) >= i: the unread entries of row r of A lie below i
            a.indices[w] = c;
            a.data[w] = v;
        }
        starts[r] = w;
        ends[r] = end;
    }
    drop(at);
    let mut cur = 0usize;
    a.indptr[0] = 0;
    for r in 0..nl {
        for e in starts[r]..ends[r] {
            if a.data[e] != 0.0 {
                a.indices[cur] = a.indices[e];
                a.data[cur] = a.data[e];
                cur += 1;
            }
        }
        a.indptr[r + 1] = cur as u64;
    }
    a.indices.truncate(cur);
    a.data.truncate(cur);
    a.indices.shrink_to_fit();
    a.data.shrink_to_fit();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::transpose_local;

    fn dense(g: &LocalCsr, n: usize) -> Vec<f32> {
        let mut m = vec![0f32; n * n];
        for r in 0..g.n_rows() {
            for e in g.row_range(r) {
                m[(g.rows.start as usize + r) * n + g.indices[e] as usize] = g.data[e];
            }
        }
        m
    }

    #[test]
    fn union_matches_dense() {
        let n = 23usize;
        let mut g = LocalCsr::empty(0..n as u64);
        for r in 0..n {
            for c in 0..n {
                let h = lamellar_solvers::seed::bits(7, 0, (r * n + c) as u64);
                if h.is_multiple_of(4) && r != c {
                    g.indices.push(c as u32);
                    g.data.push(((h >> 8) % 1000) as f32 / 1000.0 + 0.001);
                }
            }
            g.indptr[r + 1] = g.indices.len() as u64;
        }
        let gt = transpose_local(&g, n as u64);
        let (d, dt) = (dense(&g, n), dense(&gt, n));
        for mix in [1.0f32, 0.5, 0.0] {
            let mut u = g.clone();
            fuzzy_union_in_place(&mut u, gt.clone(), mix).unwrap();
            u.validate(n as u64).unwrap();
            let du = dense(&u, n);
            for k in 0..n * n {
                let (w, wt) = (d[k], dt[k]);
                let e = if w != 0.0 && wt != 0.0 {
                    let x = (w + wt) - w * wt;
                    if mix == 1.0 {
                        x
                    } else {
                        mix * x + (1.0 - mix) * (w * wt)
                    }
                } else if mix == 1.0 {
                    w + wt
                } else {
                    mix * (w + wt)
                };
                assert_eq!(du[k].to_bits(), e.to_bits(), "mix {mix} entry {k}");
            }
        }
    }
}
