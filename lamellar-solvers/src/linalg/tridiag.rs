//! Eigen-decomposition of a real symmetric tridiagonal matrix.
//!
//! [`ImplicitQl`] is the implicit QL algorithm with Wilkinson shifts and deflation (the QL variant of the EISPACK
//! `tql2` scheme; Golub and Van Loan, *Matrix Computations*, 4th ed., Sec. 8.3, describe the equivalent implicit
//! symmetric QR step with the Wilkinson shift). The eigenvectors are accumulated from the Givens rotations; the
//! eigenvalues are then sorted in ascending order by a stable sort, so that the output is deterministic.
//!
//! Accuracy target (backward stable; checked by the tests), with `u` the unit roundoff and `n` the order:
//! `|lambda_i - lambda_i^exact| <= 10 n u |T|_2`, `max |U^T U - I| <= 10 n u` and `|T U - U Lambda|_F <= 10 n u |T|_2`.
//! Matrices with entries near overflow or underflow are scaled by a power of two first (exact).
//!
//! Deflation: an off-diagonal `e_m` is set to zero when it is negligible against its neighbours,
//! `|e_m| <= eps (|d_m| + |d_{m+1}|)` (the relative test; LAPACK `xSTEQR` uses `eps sqrt(|d_m| |d_{m+1}|)`), or
//! against the norm seen so far, `|e_m| <= eps tst1`, with the running `tst1 = max_{j <= l} (|d_j| + |e_j|)` updated as
//! each eigenvalue `l` starts (the norm-wise floor of EISPACK `tql1` / `tql2`, which deflate when `tst1 + |e_m|`
//! rounds to `tst1`). Without the floor, a cluster near zero whose diagonal entries are far below `|T|` may never
//! deflate: rounding in the rotations keeps its couplings near `eps |T|`, which is not small against the cluster's own
//! diagonal, and the iteration limit is hit (the recorded case: 40 eigenvalues of size 1e-16 against `|T|` = 4e-3).
//! Either test perturbs `T` by at most `eps |T|` per deflation, within the accuracy target.
//!
//! Cost: O(n^2) for the eigenvalues plus O(n^3) for the vectors; microseconds at the Krylov dimensions (n <= 128).

#![forbid(unsafe_code)]

/// Errors of a [`SymTridiagEigen`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TridiagError {
    /// Eigenvalue `index` did not converge within the iteration limit.
    NoConvergence {
        /// position on the diagonal where the iteration stalled
        index: usize,
    },
    /// A NaN or infinite entry in the input.
    NonFinite,
    /// Slice lengths are inconsistent (`off.len() + 1 != diag.len()`, wrong output lengths, or `n = 0`).
    BadShape,
}

impl std::fmt::Display for TridiagError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TridiagError::NoConvergence { index } => {
                write!(
                    f,
                    "tridiagonal eigensolver: no convergence at index {index}"
                )
            }
            TridiagError::NonFinite => write!(f, "tridiagonal eigensolver: non-finite input"),
            TridiagError::BadShape => write!(f, "tridiagonal eigensolver: inconsistent lengths"),
        }
    }
}

impl std::error::Error for TridiagError {}

/// Eigen-decomposition of a real symmetric tridiagonal matrix.
pub trait SymTridiagEigen {
    /// `diag.len() == n >= 1`, `off.len() == n - 1`. On success `vals` (length `n`) holds the eigenvalues in ascending
    /// order and `vecs` (length `n * n`, column-major) the orthonormal eigenvectors: `vecs[i + n * k]` is component
    /// `i` of vector `k`. Must be deterministic (the same input gives the same bits).
    fn eigen(
        &mut self,
        diag: &[f64],
        off: &[f64],
        vals: &mut [f64],
        vecs: &mut [f64],
    ) -> Result<(), TridiagError>;
}

/// Implicit QL with Wilkinson shifts (see the [module documentation](self)).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImplicitQl {
    /// QL sweeps allowed per eigenvalue before [`TridiagError::NoConvergence`] (default 30; two or three is typical).
    pub max_iter_per_eigenvalue: u32,
}

impl Default for ImplicitQl {
    fn default() -> Self {
        Self {
            max_iter_per_eigenvalue: 30,
        }
    }
}

impl ImplicitQl {
    /// The default solver (30 iterations per eigenvalue).
    pub fn new() -> Self {
        Self::default()
    }
}

/// A power of two that brings `amax` near 1, if it is far from it (exact scaling).
fn scale_for(amax: f64) -> f64 {
    const BIG: f64 = 1.0e150;
    const SMALL: f64 = 1.0e-150;
    if amax == 0.0 || (SMALL..=BIG).contains(&amax) {
        return 1.0;
    }
    let k = amax.log2().floor().clamp(-1000.0, 1000.0) as i32;
    2.0f64.powi(-k)
}

/// The QL deflation test, shared by every implicit-QL path of the crate (the eigenvector path here and the values-only
/// path of `dense::eigvalsh`, so that both give the same bits): `e_m` is negligible against its neighbours `d_m`,
/// `d_{m+1}` (relative), against the running norm `tst1` (the EISPACK `tql2` floor), or is below the
/// smallest normal number. See the [module documentation](self).
#[inline]
pub(crate) fn negligible(e_m: f64, d_m: f64, d_m1: f64, tst1: f64) -> bool {
    let a = e_m.abs();
    a <= f64::EPSILON * (d_m.abs() + d_m1.abs())
        || a <= f64::EPSILON * tst1
        || a <= f64::MIN_POSITIVE
}

impl SymTridiagEigen for ImplicitQl {
    fn eigen(
        &mut self,
        diag: &[f64],
        off: &[f64],
        vals: &mut [f64],
        vecs: &mut [f64],
    ) -> Result<(), TridiagError> {
        let n = diag.len();
        if n == 0 || off.len() + 1 != n || vals.len() != n || vecs.len() != n * n {
            return Err(TridiagError::BadShape);
        }
        if diag.iter().chain(off).any(|x| !x.is_finite()) {
            return Err(TridiagError::NonFinite);
        }
        if n == 1 {
            vals[0] = diag[0];
            vecs[0] = 1.0;
            return Ok(());
        }
        let amax = diag.iter().chain(off).fold(0.0f64, |m, x| m.max(x.abs()));
        let sc = scale_for(amax);
        let mut d: Vec<f64> = diag.iter().map(|x| x * sc).collect();
        let mut e: Vec<f64> = off.iter().map(|x| x * sc).collect();
        e.push(0.0);
        let z = vecs;
        z.iter_mut().for_each(|x| *x = 0.0);
        for i in 0..n {
            z[i + n * i] = 1.0;
        }
        // running norm floor of the deflation test (EISPACK tql2's tst1)
        let mut tst1 = 0.0f64;
        for l in 0..n {
            tst1 = tst1.max(d[l].abs() + e[l].abs());
            let mut iter = 0u32;
            loop {
                // the first negligible off-diagonal entry at or after l
                let mut m = l;
                while m + 1 < n {
                    if negligible(e[m], d[m], d[m + 1], tst1) {
                        break;
                    }
                    m += 1;
                }
                if m == l {
                    break;
                }
                if iter >= self.max_iter_per_eigenvalue {
                    return Err(TridiagError::NoConvergence { index: l });
                }
                iter += 1;
                // Wilkinson shift: the eigenvalue of the leading 2x2 block closer to d[l]
                let mut g = (d[l + 1] - d[l]) / (2.0 * e[l]);
                let mut r = g.hypot(1.0);
                g = d[m] - d[l] + e[l] / (g + if g >= 0.0 { r } else { -r });
                let (mut s, mut c, mut p) = (1.0f64, 1.0f64, 0.0f64);
                let mut underflow = false;
                let mut i = m;
                while i > l {
                    i -= 1;
                    let f = s * e[i];
                    let b = c * e[i];
                    r = f.hypot(g);
                    e[i + 1] = r;
                    if r == 0.0 {
                        // recover from underflow: deflate here
                        d[i + 1] -= p;
                        e[m] = 0.0;
                        underflow = true;
                        break;
                    }
                    s = f / r;
                    c = g / r;
                    g = d[i + 1] - p;
                    r = (d[i] - g) * s + 2.0 * c * b;
                    p = s * r;
                    d[i + 1] = g + p;
                    g = c * r - b;
                    // rotate columns i and i + 1 of the eigenvector matrix (contiguous: column-major)
                    let (lo, hi) = z.split_at_mut(n * (i + 1));
                    let zi = &mut lo[n * i..];
                    let zi1 = &mut hi[..n];
                    for (a, bb) in zi.iter_mut().zip(zi1.iter_mut()) {
                        let f = *bb;
                        *bb = s * *a + c * f;
                        *a = c * *a - s * f;
                    }
                }
                if underflow {
                    continue;
                }
                d[l] -= p;
                e[l] = g;
                e[m] = 0.0;
            }
        }
        // ascending order, stable: equal eigenvalues keep their QL order
        let mut idx: Vec<usize> = (0..n).collect();
        idx.sort_by(|&a, &b| d[a].total_cmp(&d[b]));
        let zc = z.to_vec();
        for (k, &src) in idx.iter().enumerate() {
            vals[k] = d[src] / sc;
            z[n * k..n * (k + 1)].copy_from_slice(&zc[n * src..n * (src + 1)]);
        }
        Ok(())
    }
}

/// Convenience: the eigenvalues (ascending) and eigenvectors (column-major) by [`ImplicitQl`].
pub fn eigh(diag: &[f64], off: &[f64]) -> Result<(Vec<f64>, Vec<f64>), TridiagError> {
    let n = diag.len();
    let mut vals = vec![0.0; n];
    let mut vecs = vec![0.0; n * n];
    ImplicitQl::default().eigen(diag, off, &mut vals, &mut vecs)?;
    Ok((vals, vecs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_cases() {
        let (v, z) = eigh(&[3.0], &[]).unwrap();
        assert_eq!((v, z), (vec![3.0], vec![1.0]));
        let (v, _) = eigh(&[1.0, 1.0], &[1.0]).unwrap();
        assert!((v[0] - 0.0).abs() < 1e-15 && (v[1] - 2.0).abs() < 1e-15);
        assert_eq!(eigh(&[], &[]), Err(TridiagError::BadShape));
        assert_eq!(eigh(&[1.0, 2.0], &[]), Err(TridiagError::BadShape));
        assert_eq!(eigh(&[1.0, f64::NAN], &[0.0]), Err(TridiagError::NonFinite));
        // diagonal input: no rotation at all, sorted
        let (v, z) = eigh(&[2.0, -1.0, 0.5], &[0.0, 0.0]).unwrap();
        assert_eq!(v, vec![-1.0, 0.5, 2.0]);
        assert_eq!(z[1], 1.0); // vector 0 is e_1
    }

    #[test]
    fn deflation_floor() {
        // relative to the neighbours
        assert!(negligible(1e-17, 0.5, 0.5, 0.0));
        assert!(!negligible(1e-15, 0.5, 0.5, 0.0));
        // a rounding-level coupling inside a rounding-level cluster: only the norm-wise floor catches it
        assert!(!negligible(3e-17, 1e-17, 2e-17, 0.0));
        assert!(negligible(3e-17, 1e-17, 2e-17, 1.0));
        assert!(!negligible(1e-15, 1e-17, 2e-17, 1.0));
        // below the smallest normal number
        assert!(negligible(1e-310, 0.0, 0.0, 0.0));
        assert!(negligible(-1e-17, 0.5, 0.5, 0.0));
    }

    #[test]
    fn iteration_limit() {
        let mut q = ImplicitQl {
            max_iter_per_eigenvalue: 0,
        };
        let mut v = [0.0; 3];
        let mut z = [0.0; 9];
        assert_eq!(
            q.eigen(&[1.0, 2.0, 3.0], &[1.0, 1.0], &mut v, &mut z),
            Err(TridiagError::NoConvergence { index: 0 })
        );
    }
}
