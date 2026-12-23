//! Cyclic two-sided Jacobi for small dense Hermitian matrices (crate-internal): the fallback of [`super::eigh`] and
//! [`super::eigvalsh`] when the tridiagonal QL / QR does not converge, and a reference in the tests.
//!
//! Row-cyclic sweeps over the pairs `p < q`. A pair is rotated unless `|a_pq| <= u sqrt(|a_pp|) sqrt(|a_qq|)` (the
//! relative threshold of Demmel and Veselic, which gives the eigenvalues of a scaled diagonally dominant matrix to
//! high relative accuracy) or `|a_pq|` is below the smallest normal number. For `c64` the phase of `a_pq` is moved
//! onto column `q` first, then the real rotation of Rutishauser's formulation is applied. The iteration stops after a
//! sweep without a rotation, or fails after [`MAX_SWEEPS`] sweeps (quadratic convergence makes 6 to 10 typical).
//!
//! Cost: about `4 d^3` flops per sweep with vectors (`2 d^3` without); a fallback, not the fast path.

#![forbid(unsafe_code)]

use crate::scalar::Scalar;

/// The largest order the fallback is used for.
pub(crate) const JACOBI_MAX_D: usize = 300;
/// Sweeps before giving up.
pub(crate) const MAX_SWEEPS: usize = 64;

const U: f64 = f64::EPSILON / 2.0;

/// Jacobi on the full Hermitian row-major `d x d` matrix `a` (both triangles; destroyed). Returns the eigenvalues in
/// ascending order (stable) and, if `want_vectors`, the eigenvectors as the columns of a row-major `d x d` matrix in
/// the same order; `None` if [`MAX_SWEEPS`] sweeps did not converge.
pub(crate) fn jacobi_eigh<S: Scalar>(
    a: &mut [S],
    d: usize,
    want_vectors: bool,
) -> Option<(Vec<f64>, Option<Vec<S>>)> {
    debug_assert_eq!(a.len(), d * d);
    let mut dg: Vec<f64> = (0..d).map(|i| a[i * d + i].re()).collect();
    let mut v: Option<Vec<S>> = want_vectors.then(|| {
        let mut v = vec![S::zero(); d * d];
        for i in 0..d {
            v[i * d + i] = S::one();
        }
        v
    });
    let mut converged = d < 2;
    for _ in 0..MAX_SWEEPS {
        if converged {
            break;
        }
        let mut rotations = 0usize;
        for p in 0..d {
            for q in p + 1..d {
                let apq = a[p * d + q];
                let r = apq.abs();
                if r <= f64::MIN_POSITIVE || r <= U * dg[p].abs().sqrt() * dg[q].abs().sqrt() {
                    continue;
                }
                rotations += 1;
                // phase: w = a_pq / |a_pq|; column q times conj(w) makes a_pq real (= r)
                let w = S::from_parts(apq.re() / r, apq.im() / r);
                let wc = w.conj();
                // Rutishauser: theta = (a_qq - a_pp) / (2 r), t = sgn(theta) / (|theta| + sqrt(theta^2 + 1))
                let theta = (dg[q] - dg[p]) / (2.0 * r);
                let t = if theta.abs() > 1e150 {
                    0.5 / theta
                } else {
                    let t = 1.0 / (theta.abs() + theta.hypot(1.0));
                    if theta < 0.0 { -t } else { t }
                };
                let c = 1.0 / t.hypot(1.0);
                let s = t * c;
                dg[p] -= t * r;
                dg[q] += t * r;
                a[p * d + q] = S::zero();
                a[q * d + p] = S::zero();
                for k in 0..d {
                    if k == p || k == q {
                        continue;
                    }
                    let x = a[k * d + p];
                    let y = a[k * d + q] * wc;
                    let xp = x.mul_real(c) - y.mul_real(s);
                    let yq = x.mul_real(s) + y.mul_real(c);
                    a[k * d + p] = xp;
                    a[k * d + q] = yq;
                    a[p * d + k] = xp.conj();
                    a[q * d + k] = yq.conj();
                }
                if let Some(v) = v.as_mut() {
                    for i in 0..d {
                        let x = v[i * d + p];
                        let y = v[i * d + q] * wc;
                        v[i * d + p] = x.mul_real(c) - y.mul_real(s);
                        v[i * d + q] = x.mul_real(s) + y.mul_real(c);
                    }
                }
            }
        }
        if rotations == 0 {
            converged = true;
        }
    }
    if !converged {
        return None;
    }
    let mut idx: Vec<usize> = (0..d).collect();
    idx.sort_by(|&x, &y| dg[x].total_cmp(&dg[y]));
    let vals = idx.iter().map(|&i| dg[i]).collect();
    let vecs = v.map(|v| {
        let mut out = vec![S::zero(); d * d];
        for r in 0..d {
            for (k, &src) in idx.iter().enumerate() {
                out[r * d + k] = v[r * d + src];
            }
        }
        out
    });
    Some((vals, vecs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c64;
    use crate::dense::{Mat, MatRef, eigh, eigvalsh};

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 11) as f64) / ((1u64 << 53) as f64) - 0.5
        }
    }

    fn load_hex(text: &str) -> Mat<f64> {
        let rows: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
        let n = rows.len();
        let mut a = vec![0.0f64; n * n];
        for (i, row) in rows.iter().enumerate() {
            let xs: Vec<f64> = row
                .split_whitespace()
                .map(|h| f64::from_bits(u64::from_str_radix(h, 16).unwrap()))
                .collect();
            assert_eq!(xs.len(), i + 1);
            for (j, &x) in xs.iter().enumerate() {
                a[i * n + j] = x;
                a[j * n + i] = x;
            }
        }
        Mat::from_row_major(n, n, a).unwrap()
    }

    use crate::dense::heev::tests::DUMPS;

    fn full<S: Scalar>(h: MatRef<'_, S>) -> Vec<S> {
        let d = h.rows();
        let mut a = vec![S::zero(); d * d];
        for i in 0..d {
            for j in 0..i {
                a[i * d + j] = h.get(i, j);
                a[j * d + i] = h.get(i, j).conj();
            }
            a[i * d + i] = S::from_real(h.get(i, i).re());
        }
        a
    }

    /// `|Z^H Z - I|_max` and `max_k |H z_k - lambda_k z_k|_2 / |H|_max` of a row-major eigenvector matrix.
    fn quality<S: Scalar>(h: &[S], d: usize, vals: &[f64], z: &[S]) -> (f64, f64) {
        let hmax = h.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        let mut orth = 0.0f64;
        let mut res = 0.0f64;
        for a in 0..d {
            for b in 0..d {
                let mut s = S::zero();
                for i in 0..d {
                    s += z[i * d + a].conj() * z[i * d + b];
                }
                orth = orth.max((s - if a == b { S::one() } else { S::zero() }).abs());
            }
            let mut r2 = 0.0;
            for i in 0..d {
                let mut s = S::zero();
                for j in 0..d {
                    s += h[i * d + j].mul_real(1.0 / hmax) * z[j * d + a];
                }
                r2 += (s - z[i * d + a].mul_real(vals[a] / hmax)).abs2();
            }
            res = res.max(r2.sqrt());
        }
        (orth, res)
    }

    /// Clusters of `vals` (ascending): maximal runs whose neighbours are within `tol` of each other.
    fn clusters(vals: &[f64], tol: f64) -> Vec<std::ops::Range<usize>> {
        let mut out = Vec::new();
        let mut s = 0;
        for i in 1..=vals.len() {
            if i == vals.len() || vals[i] - vals[i - 1] > tol {
                out.push(s..i);
                s = i;
            }
        }
        out
    }

    /// QL / QR against Jacobi on the recorded Ritz matrices: eigenvalues to O(u |H|), and per cluster the subspace
    /// angle `|sin Theta| = |Z_ql(C)^H Z_jac(not C)|_2 <= |Z_ql(C)^H Z_jac(not C)|_F` within the Davis-Kahan bound
    /// `(|R_ql| + |R_jac|) / gap`, not vector by vector.
    #[test]
    fn ritz_dumps_ql_vs_jacobi() {
        for (name, text) in DUMPS {
            let h = load_hex(text);
            let d = h.rows();
            let (vq, zq) = eigh(h.as_ref()).unwrap_or_else(|e| panic!("{name}: {e}"));
            let vv = eigvalsh(h.as_ref()).unwrap();
            assert!(
                vq.iter().zip(&vv).all(|(a, b)| a.to_bits() == b.to_bits()),
                "{name}"
            );
            let hf = full(h.as_ref());
            let (vj, zj) = jacobi_eigh(&mut hf.clone(), d, true).expect(name);
            let zj = zj.unwrap();
            let hmax = hf.iter().fold(0.0f64, |m, x| m.max(x.abs()));
            let norm = vj.iter().fold(0.0f64, |m, x| m.max(x.abs()));
            let tol = 10.0 * d as f64 * U;
            for (a, b) in vq.iter().zip(&vj) {
                assert!((a - b).abs() <= tol * norm, "{name}: {a} vs {b}");
            }
            let (oq, rq) = quality(&hf, d, &vq, zq.as_slice());
            let (oj, rj) = quality(&hf, d, &vj, &zj);
            assert!(oq <= tol && oj <= tol, "{name}: orth {oq} {oj}");
            assert!(rq <= tol && rj <= tol, "{name}: residual {rq} {rj}");
            // clusters: eigenvalues closer than 1e-10 |H| (the tiny ones form one cluster)
            let cl = clusters(&vj, 1e-10 * norm);
            for c in &cl {
                if c.len() == d {
                    continue;
                }
                let lo = c.start.checked_sub(1).map(|i| vj[c.start] - vj[i]);
                let hi = (c.end < d).then(|| vj[c.end] - vj[c.end - 1]);
                let gap = lo.into_iter().chain(hi).fold(f64::INFINITY, f64::min);
                let mut s2 = 0.0;
                for a in c.clone() {
                    for b in (0..d).filter(|b| !c.contains(b)) {
                        let mut s = 0.0;
                        for i in 0..d {
                            s += zq.get(i, a) * zj[i * d + b];
                        }
                        s2 += s * s;
                    }
                }
                // residual norms of the cluster, |H| units -> absolute; sqrt(|C|) for the Frobenius norm
                let bound = (c.len() as f64).sqrt() * (rq + rj) * hmax * d as f64 / gap;
                assert!(
                    s2.sqrt() <= bound.max(1e3 * U),
                    "{name}: cluster {c:?} angle {} > {bound} (gap {gap})",
                    s2.sqrt()
                );
            }
        }
    }

    /// Relative accuracy on a graded positive definite matrix `D A D` (Demmel-Veselic): the product of the eigenvalues
    /// is `det(D)^2 det(A)`, which a norm-wise accurate method would miss by orders of magnitude here.
    #[test]
    fn graded_relative_accuracy() {
        let mut rng = Rng(7);
        let d = 24;
        let dd: Vec<f64> = (0..d).map(|i| 10f64.powf(-(i as f64) * 0.6)).collect();
        // A = I + E with a small symmetric E: well conditioned, det by LU without pivoting
        let mut a = vec![0.0f64; d * d];
        for i in 0..d {
            for j in 0..i {
                let x = 0.2 * rng.next() / d as f64;
                a[i * d + j] = x;
                a[j * d + i] = x;
            }
            a[i * d + i] = 1.0;
        }
        let mut lu = a.clone();
        let mut logdet = 0.0;
        for k in 0..d {
            logdet += lu[k * d + k].ln();
            for i in k + 1..d {
                let f = lu[i * d + k] / lu[k * d + k];
                for j in k..d {
                    lu[i * d + j] -= f * lu[k * d + j];
                }
            }
        }
        let expect: f64 = logdet + 2.0 * dd.iter().map(|x| x.ln()).sum::<f64>();
        let h: Vec<f64> = (0..d * d)
            .map(|ij| dd[ij / d] * a[ij] * dd[ij % d])
            .collect();
        let (vals, _) = jacobi_eigh(&mut h.clone(), d, false).unwrap();
        assert!(vals.iter().all(|&x| x > 0.0));
        let got: f64 = vals.iter().map(|x| x.ln()).sum();
        assert!(
            (got - expect).abs() <= 1e-12 * d as f64,
            "{got} vs {expect}"
        );
        assert!(vals[0] < 1e-12);
    }

    #[test]
    fn complex_random_and_edge_cases() {
        let mut rng = Rng(11);
        for &d in &[1usize, 2, 5, 17, 40] {
            let mut a = vec![c64::new(0.0, 0.0); d * d];
            for i in 0..d {
                for j in 0..i {
                    let x = c64::new(rng.next(), rng.next());
                    a[i * d + j] = x;
                    a[j * d + i] = x.conj();
                }
                a[i * d + i] = c64::new(rng.next(), 0.0);
            }
            let h = Mat::from_row_major(d, d, a.clone()).unwrap();
            let vq = eigvalsh(h.as_ref()).unwrap();
            let (vj, zj) = jacobi_eigh(&mut a.clone(), d, true).unwrap();
            let zj = zj.unwrap();
            let norm = vj.iter().fold(0.0f64, |m, x| m.max(x.abs()));
            for (x, y) in vq.iter().zip(&vj) {
                assert!((x - y).abs() <= 10.0 * d as f64 * U * norm);
            }
            let (o, r) = quality(&a, d, &vj, &zj);
            assert!(
                o <= 10.0 * d as f64 * U && r <= 10.0 * d as f64 * U,
                "{d}: {o} {r}"
            );
        }
        // zero matrix and a diagonal one: no rotation, identity vectors
        let (v, z) = jacobi_eigh(&mut [0.0f64; 9], 3, true).unwrap();
        assert_eq!(v, vec![0.0; 3]);
        assert_eq!(
            z.unwrap(),
            vec![1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
        );
        let (v, _) = jacobi_eigh(&mut [2.0, 0.0, 0.0, -1.0], 2, false).unwrap();
        assert_eq!(v, vec![-1.0, 2.0]);
    }
}
