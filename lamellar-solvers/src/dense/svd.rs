//! One-sided (Hestenes) Jacobi SVD of a small dense matrix.
//!
//! The columns of `A` (after a Householder QR if `A` is tall, or of `A^H` if it is wide) are rotated in cyclic order
//! until every pair is orthogonal to `|a_i^H a_j| <= sqrt(n) u ||a_i|| ||a_j||`; then `sigma_i = ||a_i||`,
//! `U = a_i / sigma_i` and `V` is the product of the rotations. Complex pairs remove the phase of `a_i^H a_j` first
//! (a real rotation follows). The stopping test is on the normalised cosines, so `U` is orthonormal to about
//! `sqrt(n) u` whatever the conditioning.
//!
//! **Negligible columns.** With `u = 2^-53` and the column norms at the start of each sweep, a column with
//! `||a_j||^2 < (u max_k ||a_k||)^2` is negligible: no rotation of that sweep involves it, and if it is still
//! negligible at the end (against the final largest norm, `sigma_1`) it gives `sigma_j = 0` exactly, with a column of
//! an orthonormal completion in `U` (as an exactly zero column does). This is the usual treatment of negligible
//! columns in one-sided Jacobi (cf. de Rijk 1989; Demmel and Veselić 1992): setting such a column to zero perturbs
//! `A` by less than `u ||A||_2` per column, within the method's backward error. Without it, the
//! rounding-noise columns of an exactly rank-deficient input (exact zero rows, say) are rotated against each other
//! until their norms underflow, and the rotation `1/|a_i^H a_j|` overflows. The price: a singular value below
//! `u sigma_1` is returned as 0 (no relative accuracy below that level).
//!
//! The input is scaled by a power of two first (exact). Deterministic (fixed pair order, stable sort).

use super::{
    DenseError, Mat, MatRef, UNIT_ROUNDOFF, householder, mul_pow2, nrm2, pow2_exp, scal_pow2,
};
use crate::scalar::Scalar;

/// Options of [`svd`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct SvdOpts {
    /// Compute the left singular vectors (default true).
    pub compute_u: bool,
    /// Compute the right singular vectors (default true).
    pub compute_v: bool,
    /// Sweeps allowed before [`DenseError::NotConverged`] (default 40; 6-10 is typical).
    pub max_sweeps: u32,
}

impl Default for SvdOpts {
    fn default() -> Self {
        Self {
            compute_u: true,
            compute_v: true,
            max_sweeps: 40,
        }
    }
}

impl SvdOpts {
    /// The defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Set `compute_u`.
    #[must_use]
    pub fn with_compute_u(mut self, v: bool) -> Self {
        self.compute_u = v;
        self
    }
    /// Set `compute_v`.
    #[must_use]
    pub fn with_compute_v(mut self, v: bool) -> Self {
        self.compute_v = v;
        self
    }
    /// Set `max_sweeps`.
    #[must_use]
    pub fn with_max_sweeps(mut self, v: u32) -> Self {
        self.max_sweeps = v;
        self
    }
    /// `max_sweeps >= 1`.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_sweeps == 0 {
            return Err("SvdOpts: max_sweeps must be at least 1");
        }
        Ok(())
    }
}

/// A singular value decomposition `A = U diag(sigma) V^H` (thin: `p = min(m, n)` values).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Svd<S> {
    /// The singular values, descending.
    pub sigma: Vec<f64>,
    /// `m x p`, columns in the order of `sigma` (with `compute_u`).
    pub u: Option<Mat<S>>,
    /// `n x p`, columns in the order of `sigma` (with `compute_v`).
    pub v: Option<Mat<S>>,
    /// Jacobi sweeps made.
    pub sweeps: u32,
}

/// The SVD of a small dense matrix (any shape) by one-sided (Hestenes) Jacobi: the columns (after a Householder QR if
/// `a` is tall, or of `a^H` if it is wide) are rotated in cyclic order until every pair is orthogonal to
/// `sqrt(n) u`. `sigma` is descending. A column with `||a_j||^2 < (u max_k ||a_k||)^2` (`u = 2^-53`) is negligible: it
/// is not rotated, and gives `sigma_j = 0` exactly (so a singular value below `u sigma_1` is returned as 0; see the
/// module notes). Zero singular values get the columns of an orthonormal completion in `U`, so `U` is always
/// orthonormal (as `tall_svd`'s `U = Q U_R` needs). Deterministic: fixed pair order and a stable sort.
///
/// [`DenseError::NonFinite`] if the input has a NaN or infinite entry (`"svd input"`), or if any output (`sigma`,
/// `U` or `V`) is not finite (`"svd output"`; for example `sigma_1` overflows when `||A||_2` exceeds `f64::MAX`), so
/// no infinity or NaN is returned with `Ok`.
pub fn svd<S: Scalar>(a: MatRef<'_, S>, opts: &SvdOpts) -> Result<Svd<S>, DenseError> {
    opts.validate().map_err(DenseError::InvalidOpts)?;
    if !a.is_finite() {
        return Err(DenseError::NonFinite { what: "svd input" });
    }
    let out = svd_any(a, opts)?;
    let finite = |m: &Option<Mat<S>>| m.as_ref().is_none_or(|m| m.as_ref().is_finite());
    if !(out.sigma.iter().all(|x| x.is_finite()) && finite(&out.u) && finite(&out.v)) {
        return Err(DenseError::NonFinite { what: "svd output" });
    }
    Ok(out)
}

/// [`svd`] of a finite input, by shape (no output check).
fn svd_any<S: Scalar>(a: MatRef<'_, S>, opts: &SvdOpts) -> Result<Svd<S>, DenseError> {
    let (m, n) = (a.rows(), a.cols());
    if m < n {
        // A^H = U2 S V2^H, so A = V2 S U2^H (A^H built once, then factored in place)
        let t = svd_tall_owned(
            a.adjoint_to_mat().into_vec(),
            n,
            m,
            &SvdOpts {
                compute_u: opts.compute_v,
                compute_v: opts.compute_u,
                max_sweeps: opts.max_sweeps,
            },
        )?;
        return Ok(Svd {
            sigma: t.sigma,
            u: t.v,
            v: t.u,
            sweeps: t.sweeps,
        });
    }
    if m > n {
        return svd_tall_owned(a.to_mat().into_vec(), m, n, opts);
    }
    jacobi(a, opts)
}

/// The SVD of a tall `m x n` matrix given as an owned row-major buffer: Householder QR in place, Jacobi on R, and
/// `U = Q U_R` by applying the reflectors to `[U_R; 0]` (Q is never formed).
fn svd_tall_owned<S: Scalar>(
    mut w: Vec<S>,
    m: usize,
    n: usize,
    opts: &SvdOpts,
) -> Result<Svd<S>, DenseError> {
    let taus = householder::geqr2(&mut w, m, n);
    let r = householder::leaf_r(&w, m, n);
    let t = jacobi(MatRef::raw(n, n, &r), opts)?;
    let u = match t.u {
        Some(ur) => {
            let mut u = vec![S::zero(); m * n];
            householder::leaf_apply_q(&w, &taus, m, n, ur.as_slice(), n, &mut u);
            Some(Mat::from_row_major(m, n, u)?)
        }
        None => None,
    };
    Ok(Svd { u, ..t })
}

/// Jacobi on a square `n x n` matrix.
fn jacobi<S: Scalar>(a: MatRef<'_, S>, opts: &SvdOpts) -> Result<Svd<S>, DenseError> {
    let n = a.cols();
    debug_assert_eq!(a.rows(), n);
    if n == 0 {
        return Ok(Svd {
            sigma: Vec::new(),
            u: opts.compute_u.then(|| Mat::zeros(0, 0)),
            v: opts.compute_v.then(|| Mat::zeros(0, 0)),
            sweeps: 0,
        });
    }
    // column-major working copy, scaled by a power of two (N3; none for an all-zero input, N1)
    let k = pow2_exp(a.max_word());
    let mut w: Vec<S> = vec![S::zero(); n * n];
    for i in 0..n {
        for j in 0..n {
            let x = a.get(i, j);
            w[j * n + i] = match k {
                Some(k) => scal_pow2(x, -k),
                None => x,
            };
        }
    }
    let mut v: Vec<S> = vec![S::zero(); n * n];
    for j in 0..n {
        v[j * n + j] = S::one();
    }
    let tol = (n as f64).sqrt() * UNIT_ROUNDOFF;
    let mut sweeps = 0u32;
    // `||a_j||^2 < (u max_k ||a_k||)^2`: negligible (no rotation; sigma_j = 0 at the end)
    let neg_thr = |w: &[S]| {
        let max2 = (0..n)
            .map(|j| sumsq(&w[j * n..(j + 1) * n]))
            .fold(0.0f64, f64::max);
        UNIT_ROUNDOFF * UNIT_ROUNDOFF * max2
    };
    if k.is_some() {
        loop {
            if sweeps >= opts.max_sweeps {
                return Err(DenseError::NotConverged {
                    what: "jacobi svd",
                    sweeps,
                });
            }
            sweeps += 1;
            let thr = neg_thr(&w);
            let mut rotated = false;
            for i in 0..n - 1 {
                for j in i + 1..n {
                    let (ci, cj) = cols2(&mut w, n, i, j);
                    let mut aa = 0.0f64;
                    let mut bb = 0.0f64;
                    let mut g = S::zero();
                    for (x, y) in ci.iter().zip(cj.iter()) {
                        aa += x.abs2();
                        bb += y.abs2();
                        g += x.conj() * *y;
                    }
                    if aa < thr || bb < thr {
                        continue;
                    }
                    let ga = g.abs();
                    let big = ga > tol * aa.sqrt() * bb.sqrt();
                    if !big {
                        continue;
                    }
                    rotated = true;
                    // e = conj(g / |g|): c_j' = c_j e makes c_i^H c_j' = |g| real
                    let e = g.mul_real(1.0 / ga).conj();
                    let zeta = (bb - aa) / (2.0 * ga);
                    let t = householder::sgn(zeta) / (zeta.abs() + zeta.hypot(1.0));
                    let c = 1.0 / t.hypot(1.0);
                    let s = c * t;
                    rotate(ci, cj, c, s, e);
                    let (vi, vj) = cols2(&mut v, n, i, j);
                    rotate(vi, vj, c, s, e);
                }
            }
            if !rotated {
                break;
            }
        }
    }
    // singular values (unscaled; negligible columns give exactly 0), sorted descending (stable)
    let thr = neg_thr(&w);
    let raw: Vec<f64> = (0..n)
        .map(|j| {
            let c = &w[j * n..(j + 1) * n];
            if sumsq(c) < thr { 0.0 } else { nrm2(c) }
        })
        .collect();
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by(|&x, &y| raw[y].total_cmp(&raw[x]));
    let sigma: Vec<f64> = idx
        .iter()
        .map(|&j| match k {
            Some(k) => mul_pow2(raw[j], k),
            None => raw[j],
        })
        .collect();
    let u = opts.compute_u.then(|| {
        let mut cols: Vec<Vec<S>> = Vec::with_capacity(n);
        let mut zero: Vec<usize> = Vec::new();
        for (pos, &j) in idx.iter().enumerate() {
            if raw[j] > 0.0 {
                let inv = 1.0 / raw[j];
                cols.push(
                    w[j * n..(j + 1) * n]
                        .iter()
                        .map(|x| x.mul_real(inv))
                        .collect(),
                );
            } else {
                cols.push(vec![S::zero(); n]);
                zero.push(pos);
            }
        }
        complete(&mut cols, &zero, n);
        let mut u = Mat::zeros(n, n);
        for (pos, col) in cols.iter().enumerate() {
            for (i, &x) in col.iter().enumerate() {
                u.as_mut_slice()[i * n + pos] = x;
            }
        }
        u
    });
    let v = opts.compute_v.then(|| {
        let mut vm = Mat::zeros(n, n);
        for (pos, &j) in idx.iter().enumerate() {
            for i in 0..n {
                vm.as_mut_slice()[i * n + pos] = v[j * n + i];
            }
        }
        vm
    });
    Ok(Svd {
        sigma,
        u,
        v,
        sweeps,
    })
}

/// `sum |x_i|^2`, accumulated as in the sweep (the inputs are scaled, so no overflow or harmful underflow).
fn sumsq<S: Scalar>(c: &[S]) -> f64 {
    c.iter().map(|x| x.abs2()).sum()
}

/// Two distinct columns (`i < j`) of a column-major `n x n` array.
fn cols2<S>(w: &mut [S], n: usize, i: usize, j: usize) -> (&mut [S], &mut [S]) {
    let (lo, hi) = w.split_at_mut(j * n);
    (&mut lo[i * n..(i + 1) * n], &mut hi[..n])
}

/// `[c_i, c_j] <- [c c_i - s e c_j, s c_i + c e c_j]` (unitary).
fn rotate<S: Scalar>(ci: &mut [S], cj: &mut [S], c: f64, s: f64, e: S) {
    for (x, y) in ci.iter_mut().zip(cj.iter_mut()) {
        let ye = *y * e;
        let xi = *x;
        *x = xi.mul_real(c) - ye.mul_real(s);
        *y = xi.mul_real(s) + ye.mul_real(c);
    }
}

/// The orthogonal complement of the orthonormal columns of `v` (`n x p`, `p <= n`): an `n x (n - p)` matrix with
/// orthonormal columns, orthogonal to those of `v` (unit vectors orthogonalised twice, as [`complete`]).
/// Deterministic.
pub(crate) fn orth_complement<S: Scalar>(v: &Mat<S>) -> Mat<S> {
    let (n, p) = (v.rows(), v.cols());
    let mut cols: Vec<Vec<S>> = (0..p)
        .map(|j| (0..n).map(|i| v.get(i, j)).collect())
        .collect();
    cols.extend((p..n).map(|_| vec![S::zero(); n]));
    let zero: Vec<usize> = (p..n).collect();
    complete(&mut cols, &zero, n);
    let mut out = Mat::zeros(n, n - p);
    for (jj, col) in cols[p..].iter().enumerate() {
        for (i, &x) in col.iter().enumerate() {
            out.as_mut_slice()[i * (n - p) + jj] = x;
        }
    }
    out
}

/// Replace the columns listed in `zero` by unit vectors orthogonalised (two passes) against every other column, so
/// that the set is orthonormal.
fn complete<S: Scalar>(cols: &mut [Vec<S>], zero: &[usize], n: usize) {
    if zero.is_empty() {
        return;
    }
    let mut good: Vec<bool> = (0..cols.len()).map(|p| !zero.contains(&p)).collect();
    let mut cand = 0usize;
    for &p in zero {
        while cand < n {
            let mut x = vec![S::zero(); n];
            x[cand] = S::one();
            cand += 1;
            for _ in 0..2 {
                for (q, col) in cols.iter().enumerate() {
                    if !good[q] {
                        continue;
                    }
                    let mut d = S::zero();
                    for (a, b) in col.iter().zip(&x) {
                        d += a.conj() * *b;
                    }
                    for (xi, a) in x.iter_mut().zip(col) {
                        *xi -= *a * d;
                    }
                }
            }
            let nx = nrm2(&x);
            if nx > 0.5 {
                let inv = 1.0 / nx;
                cols[p] = x.iter().map(|v| v.mul_real(inv)).collect();
                good[p] = true;
                break;
            }
        }
    }
}
