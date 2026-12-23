//! Small dense matrices and their local kernels, generic over the [`Scalar`] `f64` / [`c64`](crate::c64).
//!
//! - [`Mat`] (owned), [`MatRef`] (borrowed, with a row stride) and [`MatMut`] (borrowed mutably, contiguous):
//!   **row-major**, the crate's block convention (element `(i, j)` at `data[i * stride + j]`, as `apply_block` blocks
//!   are laid out; `stride = cols` for `Mat` and `MatMut`).
//! - [`qr`] / [`qr_r`]: Householder QR (LAPACK `xGEQR2` conventions: `R` has a real diagonal, which may be
//!   negative).
//! - [`svd`]: one-sided (Hestenes) Jacobi SVD.
//! - [`eigvalsh`] / [`eigh`]: Hermitian eigenvalues (and vectors) by Householder tridiagonalisation and the crate's
//!   implicit QL / QR ([`crate::linalg::tridiag`]); [`eigvalsh`] takes a values-only path. Cyclic Jacobi is the
//!   fallback for `d <= 300` if the iteration does not converge.
//! - [`gram_smaller`] and [`hermitian_defect`]: helpers.
//!
//! Every kernel is local (no communication) and deterministic: the same input gives the same bits, whatever the
//! thread count (the kernels are sequential). Inputs are scaled by a power of two first (exact), so entries near the
//! underflow or overflow thresholds (including a subnormal maximum) do not lose the result; an all-zero input gives
//! exactly zero eigenvalues and singular values.
//!
//! Hermitian inputs are read from the **lower triangle** and the real part of the diagonal (LAPACK `uplo = 'L'`,
//! numpy's default); the strict upper triangle is not read.

// `deny`, not `forbid`: the GEMM wrapper (`gemm`) is the one module allowed `unsafe`.
#![deny(unsafe_code)]

pub(crate) mod gemm;
pub(crate) mod heev;
pub(crate) mod householder;
pub(crate) mod jacobi;
pub(crate) mod svd;

pub use heev::{eigh, eigvalsh};
pub use householder::{qr, qr_r};
pub use svd::{Svd, SvdOpts, svd};

use crate::linalg::tridiag::TridiagError;
use crate::scalar::Scalar;
use std::fmt;

/// Unit roundoff of binary64, `2^-53`.
pub const UNIT_ROUNDOFF: f64 = f64::EPSILON / 2.0;

/// Errors of the local dense kernels (and of the local methods of the TSQR factors).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum DenseError {
    /// A size mismatch; `what` names the argument.
    Shape {
        /// the argument
        what: &'static str,
        /// the expected size
        expected: u64,
        /// the given size
        got: u64,
    },
    /// An argument is invalid (for example a negative trace, or lengths of two lists that differ).
    InvalidInput(&'static str),
    /// The options are invalid (`validate`).
    InvalidOpts(&'static str),
    /// A NaN or infinite entry in the input (or an intermediate).
    NonFinite {
        /// where
        what: &'static str,
    },
    /// An iteration did not converge within its limit.
    NotConverged {
        /// which iteration
        what: &'static str,
        /// sweeps (or iterations) made
        sweeps: u32,
    },
    /// The tridiagonal eigensolver failed.
    Tridiag(TridiagError),
}

impl fmt::Display for DenseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DenseError::Shape {
                what,
                expected,
                got,
            } => write!(f, "{what}: size {got}, expected {expected}"),
            DenseError::InvalidInput(s) => write!(f, "invalid input: {s}"),
            DenseError::InvalidOpts(s) => write!(f, "invalid options: {s}"),
            DenseError::NonFinite { what } => write!(f, "{what}: non-finite value"),
            DenseError::NotConverged { what, sweeps } => {
                write!(f, "{what}: no convergence after {sweeps} sweeps")
            }
            DenseError::Tridiag(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DenseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DenseError::Tridiag(e) => Some(e),
            _ => None,
        }
    }
}

impl From<TridiagError> for DenseError {
    fn from(e: TridiagError) -> Self {
        DenseError::Tridiag(e)
    }
}

/// An owned dense matrix, row-major.
#[derive(Clone, Debug, PartialEq)]
pub struct Mat<S> {
    rows: usize,
    cols: usize,
    data: Vec<S>,
}

impl<S: Scalar> Mat<S> {
    /// The `rows x cols` zero matrix.
    #[must_use]
    pub fn zeros(rows: usize, cols: usize) -> Self {
        Self {
            rows,
            cols,
            data: vec![S::zero(); rows * cols],
        }
    }

    /// The `n x n` identity.
    #[must_use]
    pub fn identity(n: usize) -> Self {
        let mut m = Self::zeros(n, n);
        for i in 0..n {
            m.data[i * n + i] = S::one();
        }
        m
    }

    /// From row-major data (`data.len() == rows * cols`, else `Shape`).
    pub fn from_row_major(rows: usize, cols: usize, data: Vec<S>) -> Result<Self, DenseError> {
        if data.len() != rows * cols {
            return Err(DenseError::Shape {
                what: "matrix data",
                expected: (rows * cols) as u64,
                got: data.len() as u64,
            });
        }
        Ok(Self { rows, cols, data })
    }

    /// From row-major data without the check (crate-internal: the caller guarantees `data.len() == rows * cols`).
    pub(crate) fn raw(rows: usize, cols: usize, data: Vec<S>) -> Self {
        debug_assert_eq!(data.len(), rows * cols);
        Self { rows, cols, data }
    }

    /// Rows.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Columns.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// The row-major data.
    pub fn as_slice(&self) -> &[S] {
        &self.data
    }

    /// The row-major data, mutable.
    pub fn as_mut_slice(&mut self) -> &mut [S] {
        &mut self.data
    }

    /// The row-major data, by value.
    pub fn into_vec(self) -> Vec<S> {
        self.data
    }

    /// A borrowed view.
    pub fn as_ref(&self) -> MatRef<'_, S> {
        MatRef {
            rows: self.rows,
            cols: self.cols,
            stride: self.cols,
            data: &self.data,
        }
    }

    /// A mutable view.
    pub fn as_mut(&mut self) -> MatMut<'_, S> {
        MatMut {
            rows: self.rows,
            cols: self.cols,
            data: &mut self.data,
        }
    }

    /// Element `(i, j)`. Panics on an index out of range, like slice indexing.
    pub fn get(&self, i: usize, j: usize) -> S {
        debug_assert!(i < self.rows && j < self.cols, "Mat index out of range");
        self.data[i * self.cols + j]
    }

    /// Row `i`.
    pub fn row(&self, i: usize) -> &[S] {
        &self.data[i * self.cols..(i + 1) * self.cols]
    }

    /// The conjugate transpose.
    #[must_use]
    pub fn adjoint(&self) -> Self {
        let mut t = Self::zeros(self.cols, self.rows);
        for i in 0..self.rows {
            for j in 0..self.cols {
                t.data[j * self.rows + i] = self.data[i * self.cols + j].conj();
            }
        }
        t
    }
}

/// A borrowed dense matrix: `rows x cols`, row `i` at `data[i * stride..i * stride + cols]`.
#[derive(Clone, Copy, Debug)]
pub struct MatRef<'a, S> {
    rows: usize,
    cols: usize,
    stride: usize,
    data: &'a [S],
}

impl<'a, S: Scalar> MatRef<'a, S> {
    /// A view of `rows x cols` with a row stride (`stride >= cols`; `data` long enough).
    pub fn new(rows: usize, cols: usize, stride: usize, data: &'a [S]) -> Result<Self, DenseError> {
        if stride < cols {
            return Err(DenseError::Shape {
                what: "row stride",
                expected: cols as u64,
                got: stride as u64,
            });
        }
        let need = if rows == 0 {
            0
        } else {
            (rows - 1) * stride + cols
        };
        if data.len() < need {
            return Err(DenseError::Shape {
                what: "matrix data",
                expected: need as u64,
                got: data.len() as u64,
            });
        }
        Ok(Self {
            rows,
            cols,
            stride,
            data,
        })
    }

    /// A view without checks (crate-internal: the caller guarantees the lengths).
    pub(crate) fn raw(rows: usize, cols: usize, data: &'a [S]) -> Self {
        Self {
            rows,
            cols,
            stride: cols,
            data,
        }
    }

    /// A contiguous row-major view (`stride = cols`).
    pub fn from_slice(rows: usize, cols: usize, data: &'a [S]) -> Result<Self, DenseError> {
        Self::new(rows, cols, cols, data)
    }

    /// Rows.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Columns.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Element `(i, j)`.
    #[inline]
    pub fn get(&self, i: usize, j: usize) -> S {
        self.data[i * self.stride + j]
    }

    /// Row `i`.
    #[inline]
    pub fn row(&self, i: usize) -> &'a [S] {
        &self.data[i * self.stride..i * self.stride + self.cols]
    }

    /// The data as one contiguous row-major slice of `rows * cols` scalars (element `(i, j)` at `i * cols + j`), or
    /// `None` for a strided view (`stride > cols` and more than one row), whose rows are not adjacent. Views of a
    /// [`Mat`] and of a distributed block (`DistTallMat::local`) are contiguous. No copy.
    pub fn as_slice(&self) -> Option<&'a [S]> {
        (self.stride == self.cols || self.rows <= 1).then(|| &self.data[..self.rows * self.cols])
    }

    /// Rows `lo..lo + k` as a view (no copy). The caller guarantees `lo + k <= rows`.
    pub(crate) fn row_block(&self, lo: usize, k: usize) -> MatRef<'a, S> {
        let start = (lo * self.stride).min(self.data.len());
        MatRef {
            rows: k,
            cols: self.cols,
            stride: self.stride,
            data: &self.data[start..],
        }
    }

    /// The adjoint as an owned matrix (one copy, no intermediate).
    #[must_use]
    pub fn adjoint_to_mat(&self) -> Mat<S> {
        let mut data = Vec::with_capacity(self.rows * self.cols);
        for j in 0..self.cols {
            data.extend((0..self.rows).map(|i| self.get(i, j).conj()));
        }
        Mat {
            rows: self.cols,
            cols: self.rows,
            data,
        }
    }

    /// An owned contiguous copy.
    #[must_use]
    pub fn to_mat(&self) -> Mat<S> {
        let mut data = Vec::with_capacity(self.rows * self.cols);
        for i in 0..self.rows {
            data.extend_from_slice(self.row(i));
        }
        Mat {
            rows: self.rows,
            cols: self.cols,
            data,
        }
    }

    /// All entries finite.
    pub fn is_finite(&self) -> bool {
        (0..self.rows).all(|i| self.row(i).iter().all(|x| x.is_finite()))
    }

    /// `max |re|, |im|` over all entries (0 for an empty matrix).
    pub(crate) fn max_word(&self) -> f64 {
        let mut m = 0.0f64;
        for i in 0..self.rows {
            for x in self.row(i) {
                m = m.max(x.re().abs()).max(x.im().abs());
            }
        }
        m
    }
}

/// A mutable borrowed dense matrix: `rows x cols`, **contiguous row-major** (element `(i, j)` at `data[i * cols +
/// j]`, no row stride), for example this PE's block of a distributed tall matrix (`DistTallMat::local_mut`).
#[derive(Debug)]
pub struct MatMut<'a, S> {
    rows: usize,
    cols: usize,
    data: &'a mut [S],
}

impl<'a, S: Scalar> MatMut<'a, S> {
    /// A view of `rows x cols` over `data` (`data.len() == rows * cols`, else `Shape`).
    pub fn from_slice(rows: usize, cols: usize, data: &'a mut [S]) -> Result<Self, DenseError> {
        if data.len() != rows * cols {
            return Err(DenseError::Shape {
                what: "matrix data",
                expected: (rows * cols) as u64,
                got: data.len() as u64,
            });
        }
        Ok(Self { rows, cols, data })
    }

    /// A view without checks (crate-internal: the caller guarantees `data.len() == rows * cols`).
    pub(crate) fn raw(rows: usize, cols: usize, data: &'a mut [S]) -> Self {
        Self { rows, cols, data }
    }

    /// Rows.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Columns.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Element `(i, j)`. Panics on an index out of range, like slice indexing.
    #[inline]
    pub fn get(&self, i: usize, j: usize) -> S {
        debug_assert!(i < self.rows && j < self.cols, "MatMut index out of range");
        self.data[i * self.cols + j]
    }

    /// Set element `(i, j)`. Panics on an index out of range, like slice indexing.
    #[inline]
    pub fn set(&mut self, i: usize, j: usize, v: S) {
        debug_assert!(i < self.rows && j < self.cols, "MatMut index out of range");
        self.data[i * self.cols + j] = v;
    }

    /// Row `i`.
    pub fn row(&self, i: usize) -> &[S] {
        &self.data[i * self.cols..(i + 1) * self.cols]
    }

    /// Row `i`, mutable.
    pub fn row_mut(&mut self, i: usize) -> &mut [S] {
        &mut self.data[i * self.cols..(i + 1) * self.cols]
    }

    /// The data, row-major: `rows * cols` scalars, element `(i, j)` at `i * cols + j`.
    pub fn as_slice(&self) -> &[S] {
        self.data
    }

    /// The data, mutable, row-major: `rows * cols` scalars, element `(i, j)` at `i * cols + j` (the raw access for
    /// code that works on the block as a flat array).
    pub fn as_mut_slice(&mut self) -> &mut [S] {
        self.data
    }

    /// The data for the whole lifetime of the borrow (consumes the view).
    pub fn into_mut_slice(self) -> &'a mut [S] {
        self.data
    }

    /// A shared view of the same data.
    pub fn as_ref(&self) -> MatRef<'_, S> {
        MatRef::raw(self.rows, self.cols, self.data)
    }

    /// An owned copy.
    #[must_use]
    pub fn to_mat(&self) -> Mat<S> {
        Mat {
            rows: self.rows,
            cols: self.cols,
            data: self.data.to_vec(),
        }
    }
}

/// `max |H - H^H| / max |H|` over all entries (0 for a zero or empty matrix): a check for callers; the kernels do
/// not call it (they read the lower triangle).
pub fn hermitian_defect<S: Scalar>(h: MatRef<'_, S>) -> f64 {
    if h.rows() != h.cols() {
        return f64::INFINITY;
    }
    let (mut num, mut den) = (0.0f64, 0.0f64);
    for i in 0..h.rows() {
        for j in 0..h.cols() {
            num = num.max((h.get(i, j) - h.get(j, i).conj()).abs());
            den = den.max(h.get(i, j).abs());
        }
    }
    if den == 0.0 { 0.0 } else { num / den }
}

/// The Gram matrix of the smaller side: `M M^H` if `rows <= cols`, else `M^H M`. Inner products in index order (no
/// scaling: entries whose squares underflow give zero; [`crate::entropy::state_spectrum`] scales first). Only the
/// upper triangle is computed; the lower one is its exact conjugate (the products are the same operations).
#[must_use]
pub fn gram_smaller<S: Scalar>(m: MatRef<'_, S>) -> Mat<S> {
    gram_smaller_scaled(m, None)
}

/// [`gram_smaller`] of `2^-k M`, scaling each entry as it is read (exact; no scaled copy of `M`). `None`: no scaling.
pub(crate) fn gram_smaller_scaled<S: Scalar>(m: MatRef<'_, S>, k: Option<i32>) -> Mat<S> {
    let (r, c) = (m.rows(), m.cols());
    let sc = |x: S| match k {
        Some(k) => scal_pow2(x, -k),
        None => x,
    };
    let p = r.min(c);
    let mut g = Mat::zeros(p, p);
    // one scaled row (or column-panel row) at a time: a workspace of max(r, c) scalars
    let mut ri: Vec<S> = Vec::with_capacity(c);
    if r <= c {
        for i in 0..r {
            ri.clear();
            ri.extend(m.row(i).iter().map(|&x| sc(x)));
            for j in i..r {
                let rj = m.row(j);
                let mut s = S::zero();
                for (&a, &b) in ri.iter().zip(rj) {
                    s += a * sc(b).conj();
                }
                g.data[i * r + j] = s;
            }
        }
    } else {
        for kk in 0..r {
            ri.clear();
            ri.extend(m.row(kk).iter().map(|&x| sc(x)));
            for i in 0..c {
                let a = ri[i].conj();
                let gi = &mut g.data[i * c + i..(i + 1) * c];
                for (gij, &b) in gi.iter_mut().zip(&ri[i..]) {
                    *gij += a * b;
                }
            }
        }
    }
    for i in 0..p {
        for j in 0..i {
            g.data[i * p + j] = g.data[j * p + i].conj();
        }
    }
    g
}

// ------------------------------------------------------------------------------------------- exact scaling

/// The exponent `k` with `amax * 2^-k` in about `[0.5, 1)`, or `None` for `amax == 0` (no scaling: an all-zero input
/// stays exactly zero) or a non-finite `amax`.
pub(crate) fn pow2_exp(amax: f64) -> Option<i32> {
    if amax == 0.0 || !amax.is_finite() {
        return None;
    }
    // log2 of a subnormal is fine (about -1074); the result only has to be near the true exponent
    Some(amax.log2().floor() as i32 + 1)
}

/// `x * 2^k`, exact while the result is a normal number, in two steps so that `|k| > 1023` (a subnormal maximum)
/// does not overflow the factor.
#[inline]
pub(crate) fn mul_pow2(x: f64, k: i32) -> f64 {
    let k1 = k / 2;
    let k2 = k - k1;
    x * 2f64.powi(k1) * 2f64.powi(k2)
}

/// A scalar times `2^k` (both words).
#[inline]
pub(crate) fn scal_pow2<S: Scalar>(x: S, k: i32) -> S {
    S::from_parts(mul_pow2(x.re(), k), mul_pow2(x.im(), k))
}

/// The 2-norm of a vector with scaled accumulation (no overflow or harmful underflow of the squares).
pub(crate) fn nrm2<S: Scalar>(x: &[S]) -> f64 {
    let mut amax = 0.0f64;
    for v in x {
        amax = amax.max(v.re().abs()).max(v.im().abs());
    }
    if amax == 0.0 {
        return 0.0;
    }
    const SMALL: f64 = 1.0e-140;
    const BIG: f64 = 1.0e140;
    if (SMALL..=BIG).contains(&amax) {
        return sum_blocked(x.iter().map(|v| v.abs2())).sqrt();
    }
    let k = pow2_exp(amax).unwrap_or(0);
    mul_pow2(
        sum_blocked(x.iter().map(|v| scal_pow2(*v, -k).abs2())).sqrt(),
        k,
    )
}

/// Rows per partial sum in the long reductions (norms and `v^H A` over a leaf): a two-level sum whose rounding grows
/// like `SUM_BLOCK + len / SUM_BLOCK` instead of `len`. Fixed, so the result is deterministic.
pub(crate) const SUM_BLOCK: usize = 32;

/// Two-level sum (blocks of [`SUM_BLOCK`] terms, in order).
pub(crate) fn sum_blocked(it: impl Iterator<Item = f64>) -> f64 {
    let (mut tot, mut part) = (0.0f64, 0.0f64);
    for (i, x) in it.enumerate() {
        part += x;
        if (i + 1) % SUM_BLOCK == 0 {
            tot += part;
            part = 0.0;
        }
    }
    tot + part
}

/// The reciprocal of a scalar, by Smith's algorithm for `c64` (no overflow or underflow of `|z|^2`).
#[inline]
pub(crate) fn recip<S: Scalar>(z: S) -> S {
    if S::IS_REAL {
        return S::from_real(1.0 / z.re());
    }
    let (a, b) = (z.re(), z.im());
    if a.abs() >= b.abs() {
        let r = b / a;
        let den = a + b * r;
        S::from_parts(1.0 / den, -r / den)
    } else {
        let r = a / b;
        let den = a * r + b;
        S::from_parts(r / den, -1.0 / den)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c64;

    #[test]
    fn scaling_helpers() {
        assert_eq!(pow2_exp(0.0), None);
        let k = pow2_exp(1e-310).unwrap();
        let y = mul_pow2(1e-310, -k);
        assert!((0.25..2.0).contains(&y), "{y}");
        assert_eq!(mul_pow2(y, k), 1e-310);
        // 3e-300 and 4e-300 are not exactly in the ratio 3 : 4 in binary: one rounding of the sum of squares
        assert!((nrm2(&[3e-300f64, 4e-300]) / 5e-300 - 1.0).abs() <= 2.0 * f64::EPSILON);
        assert_eq!(
            nrm2(&[3.0 * 2f64.powi(-1000), 4.0 * 2f64.powi(-1000)]),
            5.0 * 2f64.powi(-1000)
        );
        assert_eq!(nrm2::<f64>(&[0.0, -0.0]), 0.0);
        let z = c64::new(3e-200, -4e-200);
        let r = recip(z);
        assert!(((r * z) - c64::new(1.0, 0.0)).norm() < 1e-15);
    }

    #[test]
    fn mat_views() {
        let m = Mat::from_row_major(2, 3, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]).unwrap();
        let v = MatRef::new(2, 2, 3, m.as_slice()).unwrap();
        assert_eq!(v.to_mat().as_slice(), &[1.0, 2.0, 4.0, 5.0]);
        assert_eq!(m.adjoint().row(2), &[3.0, 6.0]);
        assert!(MatRef::new(2, 4, 3, m.as_slice()).is_err());
        let g = gram_smaller(m.as_ref());
        assert_eq!(g.as_slice(), &[14.0, 32.0, 32.0, 77.0]);
        assert_eq!(hermitian_defect(g.as_ref()), 0.0);
    }
}
