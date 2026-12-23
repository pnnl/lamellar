//! Eigen-decomposition of a real symmetric tridiagonal matrix.
//!
//! [`ImplicitQl`] is the implicit QL / QR algorithm with Wilkinson shifts of LAPACK `xSTEQR` (Golub and Van Loan,
//! *Matrix Computations*, 4th ed., Sec. 8.3, describe the implicit symmetric QR step with the Wilkinson shift). The
//! eigenvectors are accumulated from the Givens rotations; the eigenvalues are then sorted in ascending order by a
//! stable sort, so that the output is deterministic.
//!
//! Accuracy target (backward stable; checked by the tests), with `u` the unit roundoff and `n` the order:
//! `|lambda_i - lambda_i^exact| <= 10 n u |T|_2`, `max |U^T U - I| <= 10 n u` and `|T U - U Lambda|_F <= 10 n u |T|_2`.
//!
//! As in `xSTEQR`:
//! - The matrix is split into unreduced blocks where `|e_m| <= sqrt(|d_m|) sqrt(|d_{m+1}|) u`.
//! - A block whose largest entry is outside `[SSFMIN, SSFMAX]` (about `[1e-122, 2e153]`) is scaled into it by a power
//!   of two first.
//! - Each block is solved by QL when its top diagonal entry is the smaller in absolute value, and by QR (chasing
//!   upwards) otherwise, so that a graded block converges from its small end.
//! - Deflation is relative: `e_m` is set to zero when `e_m^2 <= u^2 |d_m| |d_{m+1}| + safmin`. Each deflation perturbs
//!   `T` by at most `u |T|`, within the accuracy target.
//! - The sweep budget is `30 n` in all, not 30 per eigenvalue: the first eigenvalue of a cluster at rounding level
//!   (Rayleigh-Ritz matrices with tens of eigenvalues near `u |T|`) can take 50 sweeps alone, after which the others
//!   take about two each.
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

/// Implicit QL / QR with Wilkinson shifts (see the [module documentation](self)).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImplicitQl {
    /// The sweep budget, as an average per eigenvalue: [`TridiagError::NoConvergence`] is returned once
    /// `max_iter_per_eigenvalue * n` sweeps have been spent in all (LAPACK `xSTEQR`'s `MAXIT`; default 30). Two or
    /// three per eigenvalue is typical; the first eigenvalue of a cluster at rounding level can take 50 alone.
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
    /// The default solver (a budget of 30 sweeps per eigenvalue, `30 n` in all).
    pub fn new() -> Self {
        Self::default()
    }
}

/// `xLAMCH('E')`: the relative machine precision of LAPACK (the unit roundoff, `2^-53`).
const EPS: f64 = f64::EPSILON / 2.0;
const EPS2: f64 = EPS * EPS;
/// `xLAMCH('S')`.
const SAFMIN: f64 = f64::MIN_POSITIVE;
/// `xSTEQR`'s `SSFMAX = sqrt(SAFMAX) / 3` and `SSFMIN = sqrt(SAFMIN) / EPS2`: an unreduced block whose largest entry
/// lies outside `[SSFMIN, SSFMAX]` is scaled into it first.
fn ssfmax() -> f64 {
    (1.0 / SAFMIN).sqrt() / 3.0
}
fn ssfmin() -> f64 {
    SAFMIN.sqrt() / EPS2
}

/// The splitting test (before a block is scaled): `|e| <= sqrt(|d_a|) sqrt(|d_b|) eps`, as `xSTEQR` splits the
/// matrix into unreduced blocks (the square roots keep the test free of under- and overflow).
#[inline]
fn split_negligible(e: f64, d_a: f64, d_b: f64) -> bool {
    let a = e.abs();
    a == 0.0 || a <= d_a.abs().sqrt() * d_b.abs().sqrt() * EPS
}

/// The deflation test inside a (scaled) block, shared by every QL / QR path of the crate (the eigenvector path and
/// the values-only path of `dense::eigvalsh` run the same code): `e^2 <= eps^2 |d_a| |d_b| + safmin`, the relative
/// test of LAPACK `xSTEQR`. See the [module documentation](self).
#[inline]
pub(crate) fn negligible(e: f64, d_a: f64, d_b: f64) -> bool {
    e.abs() * e.abs() <= (EPS2 * d_a.abs()) * d_b.abs() + SAFMIN
}

/// `x * 2^k` in two exact steps (no overflow of the factor for `|k|` up to about 2000).
#[inline]
fn mul_pow2(x: f64, k: i32) -> f64 {
    let k1 = k / 2;
    x * 2f64.powi(k1) * 2f64.powi(k - k1)
}

/// The rotation of `xLARTG` as `xSTEQR` uses it (`r >= 0`): `[c s; -s c] [g; f] = [r; 0]`.
#[inline]
fn rot(g: f64, f: f64) -> (f64, f64, f64) {
    let r = f.hypot(g);
    if r == 0.0 {
        (1.0, 0.0, 0.0)
    } else {
        (g / r, f / r, r)
    }
}

/// `xLAEV2`: the eigen-decomposition of `[a b; b c]`. `rt1` has the larger absolute value, `(cs, sn)` is its unit
/// eigenvector, and `[cs sn; -sn cs] [a b; b c] [cs -sn; sn cs] = diag(rt1, rt2)`.
fn laev2(a: f64, b: f64, c: f64) -> (f64, f64, f64, f64) {
    let sm = a + c;
    let df = a - c;
    let adf = df.abs();
    let tb = b + b;
    let ab = tb.abs();
    let (acmx, acmn) = if a.abs() > c.abs() { (a, c) } else { (c, a) };
    let rt = if adf > ab {
        adf * (1.0 + (ab / adf) * (ab / adf)).sqrt()
    } else if adf < ab {
        ab * (1.0 + (adf / ab) * (adf / ab)).sqrt()
    } else {
        ab * std::f64::consts::SQRT_2
    };
    let (rt1, rt2, sgn1) = if sm < 0.0 {
        let rt1 = 0.5 * (sm - rt);
        (rt1, (acmx / rt1) * acmn - (b / rt1) * b, -1)
    } else if sm > 0.0 {
        let rt1 = 0.5 * (sm + rt);
        (rt1, (acmx / rt1) * acmn - (b / rt1) * b, 1)
    } else {
        (0.5 * rt, -0.5 * rt, 1)
    };
    let (cs, sgn2) = if df >= 0.0 {
        (df + rt, 1)
    } else {
        (df - rt, -1)
    };
    let (mut cs1, mut sn1);
    if cs.abs() > ab {
        let ct = -tb / cs;
        sn1 = 1.0 / (1.0 + ct * ct).sqrt();
        cs1 = ct * sn1;
    } else if ab == 0.0 {
        cs1 = 1.0;
        sn1 = 0.0;
    } else {
        let tn = -cs / tb;
        cs1 = 1.0 / (1.0 + tn * tn).sqrt();
        sn1 = tn * cs1;
    }
    if sgn1 == sgn2 {
        let tn = cs1;
        cs1 = -sn1;
        sn1 = tn;
    }
    (rt1, rt2, cs1, sn1)
}

/// Rotates columns `i` and `j` of the column-major `n x n` matrix `z`: `z_j <- c z_j - s z_i`, `z_i <- s z_j + c z_i`
/// (one rotation of `xLASR('R', 'V', ...)`).
#[inline]
fn rotate_cols(z: &mut [f64], n: usize, i: usize, j: usize, c: f64, s: f64) {
    debug_assert!(i + 1 == j);
    let (lo, hi) = z.split_at_mut(n * j);
    let zi = &mut lo[n * i..];
    let zj = &mut hi[..n];
    for (a, b) in zi.iter_mut().zip(zj.iter_mut()) {
        let t = *b;
        *b = c * t - s * *a;
        *a = s * t + c * *a;
    }
}

/// Counters of one [`steqr`] run (for the tests and diagnostics).
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SteqrStats {
    /// implicit sweeps in all
    pub sweeps: u64,
    /// the most sweeps spent on one eigenvalue (or 2x2 block)
    pub max_per_eigenvalue: u64,
    /// unreduced blocks of order >= 2 solved by QL / by QR
    pub ql_blocks: u32,
    pub qr_blocks: u32,
    /// blocks scaled into `[SSFMIN, SSFMAX]`
    pub scaled_blocks: u32,
}

/// The implicit QL / QR iteration of LAPACK `xSTEQR` on `d` (length `n`) and `e` (length `n`, `e[n-1]` unused), in
/// place: on success `d` holds the eigenvalues (unsorted) and, if `z` is given (column-major `n x n`, normally the
/// identity on entry), the rotations are applied to its columns. At most `max_sweeps` sweeps in all. Both the
/// eigenvector path and the values-only path run this function, so their eigenvalues have the same bits.
pub(crate) fn steqr(
    d: &mut [f64],
    e: &mut [f64],
    z: Option<&mut [f64]>,
    max_sweeps: u64,
) -> Result<SteqrStats, TridiagError> {
    // two specialised copies, so that the values-only sweeps carry no test for the vectors
    match z {
        Some(z) => steqr_impl(d, e, Some(z), max_sweeps),
        None => steqr_impl(d, e, None, max_sweeps),
    }
}

#[inline(always)]
fn steqr_impl(
    d: &mut [f64],
    e: &mut [f64],
    mut z: Option<&mut [f64]>,
    max_sweeps: u64,
) -> Result<SteqrStats, TridiagError> {
    let n = d.len();
    debug_assert_eq!(e.len(), n);
    let mut st = SteqrStats::default();
    let (ssfmin, ssfmax) = (ssfmin(), ssfmax());
    let mut l1 = 0usize;
    while l1 < n {
        if l1 > 0 {
            e[l1 - 1] = 0.0;
        }
        // the end of the unreduced block that starts at l1
        let mut m = n - 1;
        for i in l1..n - 1 {
            if split_negligible(e[i], d[i], d[i + 1]) {
                e[i] = 0.0;
                m = i;
                break;
            }
        }
        let (lsv, lendsv) = (l1, m);
        l1 = m + 1;
        if m == lsv {
            continue;
        }
        // scale the block into [SSFMIN, SSFMAX] by a power of two (exact unless the entries become subnormal)
        let anorm = d[lsv..=lendsv]
            .iter()
            .chain(&e[lsv..lendsv])
            .fold(0.0f64, |a, x| a.max(x.abs()));
        let k = if anorm > ssfmax || anorm < ssfmin {
            st.scaled_blocks += 1;
            anorm.log2().floor() as i32
        } else {
            0
        };
        if k != 0 {
            d[lsv..=lendsv]
                .iter_mut()
                .for_each(|x| *x = mul_pow2(*x, -k));
            e[lsv..lendsv]
                .iter_mut()
                .for_each(|x| *x = mul_pow2(*x, -k));
        }
        let mut it = 0u64;
        fn done(it: &mut u64, st: &mut SteqrStats) {
            st.max_per_eigenvalue = st.max_per_eigenvalue.max(*it);
            *it = 0;
        }
        // QL when the top end has the smaller |d| (it converges first), QR otherwise
        if d[lendsv].abs() >= d[lsv].abs() {
            st.ql_blocks += 1;
            let (mut l, lend) = (lsv, lendsv);
            while l <= lend {
                let mut m = lend;
                for i in l..lend {
                    if negligible(e[i], d[i], d[i + 1]) {
                        m = i;
                        break;
                    }
                }
                if m < lend {
                    e[m] = 0.0;
                }
                if m == l {
                    done(&mut it, &mut st);
                    l += 1;
                    continue;
                }
                if m == l + 1 {
                    let (rt1, rt2, c, s) = laev2(d[l], e[l], d[l + 1]);
                    if let Some(z) = z.as_deref_mut() {
                        rotate_cols(z, n, l, l + 1, c, s);
                    }
                    d[l] = rt1;
                    d[l + 1] = rt2;
                    e[l] = 0.0;
                    done(&mut it, &mut st);
                    l += 2;
                    continue;
                }
                if st.sweeps >= max_sweeps {
                    return Err(TridiagError::NoConvergence { index: l });
                }
                st.sweeps += 1;
                it += 1;
                let mut p = d[l];
                let mut g = (d[l + 1] - p) / (2.0 * e[l]);
                let mut r = g.hypot(1.0);
                g = d[m] - p + e[l] / (g + if g >= 0.0 { r } else { -r });
                let (mut s, mut c) = (1.0f64, 1.0f64);
                p = 0.0;
                for i in (l..m).rev() {
                    let f = s * e[i];
                    let b = c * e[i];
                    (c, s, r) = rot(g, f);
                    if i != m - 1 {
                        e[i + 1] = r;
                    }
                    g = d[i + 1] - p;
                    r = (d[i] - g) * s + 2.0 * c * b;
                    p = s * r;
                    d[i + 1] = g + p;
                    g = c * r - b;
                    if let Some(z) = z.as_deref_mut() {
                        rotate_cols(z, n, i, i + 1, c, -s);
                    }
                }
                d[l] -= p;
                e[l] = g;
            }
        } else {
            st.qr_blocks += 1;
            let (mut l, lend) = (lendsv, lsv);
            loop {
                let mut m = lend;
                for i in (lend + 1..=l).rev() {
                    if negligible(e[i - 1], d[i], d[i - 1]) {
                        m = i;
                        break;
                    }
                }
                if m > lend {
                    e[m - 1] = 0.0;
                }
                if m == l {
                    done(&mut it, &mut st);
                    if l == lend {
                        break;
                    }
                    l -= 1;
                    continue;
                }
                if m + 1 == l {
                    let (rt1, rt2, c, s) = laev2(d[l - 1], e[l - 1], d[l]);
                    if let Some(z) = z.as_deref_mut() {
                        rotate_cols(z, n, l - 1, l, c, s);
                    }
                    d[l - 1] = rt1;
                    d[l] = rt2;
                    e[l - 1] = 0.0;
                    done(&mut it, &mut st);
                    if l < lend + 2 {
                        break;
                    }
                    l -= 2;
                    continue;
                }
                if st.sweeps >= max_sweeps {
                    return Err(TridiagError::NoConvergence { index: l });
                }
                st.sweeps += 1;
                it += 1;
                let mut p = d[l];
                let mut g = (d[l - 1] - p) / (2.0 * e[l - 1]);
                let mut r = g.hypot(1.0);
                g = d[m] - p + e[l - 1] / (g + if g >= 0.0 { r } else { -r });
                let (mut s, mut c) = (1.0f64, 1.0f64);
                p = 0.0;
                for i in m..l {
                    let f = s * e[i];
                    let b = c * e[i];
                    (c, s, r) = rot(g, f);
                    if i != m {
                        e[i - 1] = r;
                    }
                    g = d[i] - p;
                    r = (d[i + 1] - g) * s + 2.0 * c * b;
                    p = s * r;
                    d[i] = g + p;
                    g = c * r - b;
                    if let Some(z) = z.as_deref_mut() {
                        rotate_cols(z, n, i, i + 1, c, s);
                    }
                }
                d[l] -= p;
                e[l - 1] = g;
            }
        }
        if k != 0 {
            d[lsv..=lendsv]
                .iter_mut()
                .for_each(|x| *x = mul_pow2(*x, k));
            e[lsv..lendsv].iter_mut().for_each(|x| *x = mul_pow2(*x, k));
        }
    }
    Ok(st)
}

/// Checks the input of a tridiagonal eigensolver; returns `d` and `e` (padded to length `n`) as working copies.
fn prepare(diag: &[f64], off: &[f64]) -> Result<(Vec<f64>, Vec<f64>), TridiagError> {
    let n = diag.len();
    if n == 0 || off.len() + 1 != n {
        return Err(TridiagError::BadShape);
    }
    if diag.iter().chain(off).any(|x| !x.is_finite()) {
        return Err(TridiagError::NonFinite);
    }
    let mut e = off.to_vec();
    e.push(0.0);
    Ok((diag.to_vec(), e))
}

/// The ascending order of `d`, stable (equal eigenvalues keep their iteration order).
fn ascending(d: &[f64]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..d.len()).collect();
    idx.sort_by(|&a, &b| d[a].total_cmp(&d[b]));
    idx
}

/// The eigenvalues (ascending) by the same iteration as [`ImplicitQl`] (the same bits), without the eigenvectors.
pub(crate) fn eigvals(
    diag: &[f64],
    off: &[f64],
    max_iter_per_eigenvalue: u32,
) -> Result<Vec<f64>, TridiagError> {
    let (mut d, mut e) = prepare(diag, off)?;
    let n = d.len();
    steqr(
        &mut d,
        &mut e,
        None,
        u64::from(max_iter_per_eigenvalue) * n as u64,
    )?;
    Ok(ascending(&d).into_iter().map(|i| d[i]).collect())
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
        if vals.len() != n || vecs.len() != n * n {
            return Err(TridiagError::BadShape);
        }
        let (mut d, mut e) = prepare(diag, off)?;
        let z = vecs;
        z.iter_mut().for_each(|x| *x = 0.0);
        for i in 0..n {
            z[i + n * i] = 1.0;
        }
        steqr(
            &mut d,
            &mut e,
            Some(&mut *z),
            u64::from(self.max_iter_per_eigenvalue) * n as u64,
        )?;
        let idx = ascending(&d);
        let zc = z.to_vec();
        for (k, &src) in idx.iter().enumerate() {
            vals[k] = d[src];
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
    fn deflation_tests() {
        // relative to the neighbours (geometric mean), as xSTEQR
        assert!(negligible(1e-17, 0.5, 0.5));
        assert!(!negligible(1e-15, 0.5, 0.5));
        // graded: a coupling that is negligible against the sum but not against the geometric mean is kept
        assert!(!negligible(1e-17, 1.0, 1e-20));
        assert!(negligible(1e-27, 1.0, 1e-20));
        // a rounding-level coupling inside a rounding-level cluster is not negligible relative to the cluster
        assert!(!negligible(3e-17, 1e-17, 2e-17));
        // below sqrt(safmin)
        assert!(negligible(1e-160, 0.0, 0.0));
        assert!(negligible(-1e-17, 0.5, 0.5));
        assert!(split_negligible(0.0, 0.0, 0.0));
        assert!(split_negligible(1e-17, 0.5, 0.5));
        assert!(!split_negligible(1e-160, 0.0, 1.0));
    }

    #[test]
    fn laev2_2x2() {
        for &(a, b, c) in &[
            (1.0, 2.0, 3.0),
            (-1.0, 1e-20, 1.0),
            (0.0, 0.0, 0.0),
            (2.0, 0.0, -3.0),
            (1.0, 1.0, -1.0),
            (1e-300, 1e-300, 1e-300),
        ] {
            let (rt1, rt2, cs, sn) = laev2(a, b, c);
            assert!(rt1.abs() >= rt2.abs());
            assert!(((cs * cs + sn * sn) - 1.0).abs() <= 4.0 * EPS);
            // [a b; b c] (cs, sn) = rt1 (cs, sn)
            let scale = a.abs().max(b.abs()).max(c.abs()).max(f64::MIN_POSITIVE);
            assert!((a * cs + b * sn - rt1 * cs).abs() <= 8.0 * EPS * scale);
            assert!((b * cs + c * sn - rt1 * sn).abs() <= 8.0 * EPS * scale);
            assert!((rt1 + rt2 - (a + c)).abs() <= 8.0 * EPS * scale);
        }
    }

    #[test]
    fn both_directions() {
        // graded both ways: the top-small one runs QL, the bottom-small one QR; both match the reversed matrix
        let d: Vec<f64> = (0..12).map(|i| 10f64.powi(-2 * i)).collect();
        let e: Vec<f64> = (0..11).map(|i| 0.3 * 10f64.powi(-2 * i - 1)).collect();
        let (dr, er): (Vec<f64>, Vec<f64>) = (
            d.iter().rev().copied().collect(),
            e.iter().rev().copied().collect(),
        );
        let (mut d1, mut e1) = prepare(&d, &e).unwrap();
        let s1 = steqr(&mut d1, &mut e1, None, 360).unwrap();
        let (mut d2, mut e2) = prepare(&dr, &er).unwrap();
        let s2 = steqr(&mut d2, &mut e2, None, 360).unwrap();
        assert_eq!((s1.qr_blocks, s2.ql_blocks), (1, 1));
        let (a, b) = (eigvals(&d, &e, 30).unwrap(), eigvals(&dr, &er, 30).unwrap());
        for (x, y) in a.iter().zip(&b) {
            assert!((x - y).abs() <= 1e-12 * x.abs(), "{x} {y}");
        }
        // a block far below 1 is scaled into range (exact powers of two)
        let (mut d3, mut e3) = prepare(&[1e-200, 3e-200], &[1e-200]).unwrap();
        let s3 = steqr(&mut d3, &mut e3, None, 60).unwrap();
        assert_eq!(s3.scaled_blocks, 1);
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
