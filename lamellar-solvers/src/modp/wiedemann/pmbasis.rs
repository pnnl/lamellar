//! Divide-and-conquer order basis (PM-Basis: Giorgi-Jeannerod-Villard 2003, Algorithm PM-Basis and Lemma 2.3;
//! Beckermann-Labahn 1994, Thm 6.1; Thomé 2002, Program 4.1 MSLGDC), in the column convention of [`super::bm`].
//!
//! `pmbasis(G, d, s)`: below the leaf size, the iterative step of [`super::bm::MBasis`] on a context (the residual
//! series `E = G P mod x^d` is updated alongside `P`, Thomé Thm 3.3). Above it: `P1 = pmbasis(G mod x^{d1}, d1, s)`,
//! `G2 = [x^{d1} .. x^{d-1}] (G P1)`, `P2 = pmbasis(G2, d - d1, s1)`, `P = P1 P2`. The leaf makes exactly the
//! choices of `MBasis::push` (columns by `(shifted degree, index)`, eliminations in that order, the first nonzero
//! residual entry as pivot, pivot columns times `x`), so by the transitivity lemma the result equals the iterative
//! basis exactly, not only up to a unimodular factor (design note §1.3).

use super::pmat::{MulCfg, PMat, mul_range};
use crate::modp::field::PrimeField;

/// Order steps at or below which the leaf runs, for a basis of size `n = b_u + b_v` (measured on one node,
/// 20 Dec 2026, design §8.1: 32 is best at `n = 16`, 8-16 at `n = 64`).
pub(crate) fn leaf_size(n: usize) -> usize {
    (512 / n.max(1)).clamp(8, 64)
}

/// The leaf: `d` iterative order steps on `G` (`b_u x n`, coefficients `0 .. d` used), shifts `s` updated.
/// Returns `P` (`n x n`).
pub(crate) fn leaf<F: PrimeField>(
    f: &F,
    g: &PMat<F::Elem>,
    d: usize,
    s: &mut [usize],
) -> PMat<F::Elem> {
    let (bu, n) = (g.rows, g.cols);
    if d == 0 {
        let mut p = PMat::zeros(n, n, 1, f.zero());
        for j in 0..n {
            p.entry_mut(j, j)[0] = f.one();
        }
        return p;
    }
    let pl = d + 1;
    // P by columns: pc[j][row * pl + k]; E by columns: ec[j][row * d + k]
    let mut pc: Vec<Vec<F::Elem>> = (0..n)
        .map(|j| {
            let mut v = vec![f.zero(); n * pl];
            v[j * pl] = f.one();
            v
        })
        .collect();
    let mut ec: Vec<Vec<F::Elem>> = (0..n)
        .map(|j| {
            let mut v = vec![f.zero(); bu * d];
            for i in 0..bu {
                let e = g.entry(i, j);
                let m = e.len().min(d);
                v[i * d..i * d + m].copy_from_slice(&e[..m]);
            }
            v
        })
        .collect();
    for k in 0..d {
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&j| (s[j], j));
        let mut res: Vec<Vec<F::Elem>> = (0..n)
            .map(|j| (0..bu).map(|i| ec[j][i * d + k]).collect())
            .collect();
        let mut pivots: Vec<(usize, usize)> = Vec::new();
        for &j in &order {
            for &(pj, pr) in &pivots {
                let c = res[j][pr];
                if f.is_zero(c) {
                    continue;
                }
                let Some(inv) = f.inv(res[pj][pr]) else {
                    continue;
                };
                let fct = f.mul(c, inv);
                let rp = res[pj].clone();
                for (x, y) in res[j].iter_mut().zip(&rp) {
                    *x = f.sub(*x, f.mul(fct, *y));
                }
                // col j -= fct col pj, in P (all coefficients) and E (coefficients >= k; below k both are zero)
                {
                    let (dst, src) = two_mut(&mut pc, j, pj);
                    for (x, y) in dst.iter_mut().zip(src.iter()) {
                        if !f.is_zero(*y) {
                            *x = f.sub(*x, f.mul(fct, *y));
                        }
                    }
                }
                let (dst, src) = two_mut(&mut ec, j, pj);
                for i in 0..bu {
                    let r = i * d + k..(i + 1) * d;
                    for (x, y) in dst[r.clone()].iter_mut().zip(&src[r]) {
                        if !f.is_zero(*y) {
                            *x = f.sub(*x, f.mul(fct, *y));
                        }
                    }
                }
            }
            if let Some(pr) = res[j].iter().position(|&x| !f.is_zero(x)) {
                pivots.push((j, pr));
            }
        }
        for &(j, _) in &pivots {
            for row in pc[j].chunks_mut(pl) {
                row.rotate_right(1);
                row[0] = f.zero();
            }
            for row in ec[j].chunks_mut(d) {
                row.rotate_right(1);
                row[0] = f.zero();
            }
            s[j] += 1;
        }
    }
    let mut p = PMat::zeros(n, n, pl, f.zero());
    for (j, col) in pc.iter().enumerate() {
        for i in 0..n {
            p.entry_mut(i, j)
                .copy_from_slice(&col[i * pl..(i + 1) * pl]);
        }
    }
    p.trim(f.zero());
    p
}

/// `(&mut v[a], &v[b])` for `a != b`.
fn two_mut<T>(v: &mut [T], a: usize, b: usize) -> (&mut T, &T) {
    debug_assert_ne!(a, b);
    if a < b {
        let (lo, hi) = v.split_at_mut(b);
        (&mut lo[a], &hi[0])
    } else {
        let (lo, hi) = v.split_at_mut(a);
        (&mut hi[0], &lo[b])
    }
}

/// The order-`d` basis of `G` (`b_u x n`) for the shifts `s` (updated to the output's shifted degrees).
pub(crate) fn pmbasis<F: PrimeField>(
    f: &F,
    g: &PMat<F::Elem>,
    d: usize,
    s: &mut [usize],
    cfg: &MulCfg,
    leaf_size: usize,
) -> PMat<F::Elem> {
    if d <= leaf_size.max(1) {
        return leaf(f, g, d, s);
    }
    let d1 = d / 2;
    let gb = g.data.len() * core::mem::size_of::<F::Elem>();
    trace_mark!(gb, "pmb d={d} enter");
    let p1 = pmbasis(f, &g.slice(0, d1, f.zero()), d1, s, cfg, leaf_size);
    trace_mark!(gb, "pmb d={d} P1 len={}", p1.len);
    let g2 = mul_range(f, &g.slice(0, d, f.zero()), &p1, d1, d, cfg);
    trace_mark!(gb, "pmb d={d} G2");
    let p2 = pmbasis(f, &g2, d - d1, s, cfg, leaf_size);
    trace_mark!(gb, "pmb d={d} P2 len={}", p2.len);
    let hi = p1.len + p2.len - 1;
    let mut p = mul_range(f, &p1, &p2, 0, hi, cfg);
    trace_mark!(gb, "pmb d={d} P");
    p.trim(f.zero());
    trace_mark!(gb, "pmb d={d} P trimmed len={}", p.len);
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modp::field::Barrett31;

    #[test]
    fn leaf_and_recursion_agree() {
        // random G (b_u x n), the recursion at every leaf size must equal the plain leaf
        let f = Barrett31::new(1_000_003).unwrap();
        let mut st = 99u64;
        for &(bu, bv, d) in &[(1, 1, 9), (2, 2, 17), (2, 3, 40), (3, 2, 33)] {
            let n = bu + bv;
            let mut g = PMat::zeros(bu, n, d, f.zero());
            for i in 0..bu {
                for j in 0..bv {
                    for k in 0..d {
                        st ^= st << 13;
                        st ^= st >> 7;
                        st ^= st << 17;
                        g.entry_mut(i, j)[k] = f.from_u64(st);
                    }
                }
                g.entry_mut(i, bv + i)[0] = f.neg(f.one());
            }
            let s0: Vec<usize> = (0..n).map(|j| usize::from(j >= bv)).collect();
            let mut s_leaf = s0.clone();
            let want = leaf(&f, &g, d, &mut s_leaf);
            for ls in [1, 2, 3, 5, 8, d] {
                for ntt in [usize::MAX, 1] {
                    let cfg = MulCfg {
                        kara_from: 2,
                        ntt_from: ntt,
                        par: false,
                    };
                    let mut s = s0.clone();
                    let got = pmbasis(&f, &g, d, &mut s, &cfg, ls);
                    assert_eq!(got, want, "bu {bu} bv {bv} d {d} leaf {ls}");
                    assert_eq!(s, s_leaf);
                }
            }
        }
    }
}
