//! Crate-private local kernels on row-major `n x b` blocks (`x[i * b + j]`), for the eigensolvers.
//!
//! Reductions (Gram matrices, column norms) sum fixed chunks of [`RCHUNK`] rows each and add the chunk partial sums
//! in chunk order, so the local result does not depend on `par` or the thread count (tier 1). Element-wise and
//! row-wise operations give the same bits either way: each output element is one fixed expression.
//!
//! The dense products (Gram matrices per chunk, block products, rotations) run on the shared GEMM engine
//! [`crate::dense::gemm`] (matrixmultiply, [`crate::dense::gemm::KERNEL_ID`]) when the column sets are contiguous,
//! which is every call of the solvers' hot paths; its per-element bits do not depend on the tiling, the row count
//! or the threads. Other column sets use the scalar loops.

#![forbid(unsafe_code)]

use crate::dense::gemm::{Conj, Lay, gemm, gemm_par};
use crate::scalar::Scalar;
#[cfg(feature = "rayon")]
use rayon::prelude::*;

/// Rows per reduction chunk (fixed: the chunk boundaries, hence the bits, do not depend on the threads).
pub(crate) const RCHUNK: usize = 2048;

#[inline]
fn use_par(par: bool) -> bool {
    cfg!(feature = "rayon") && par
}

/// `Some(start)` if `cols` is `start, start + 1, ..` (an empty set is contiguous at 0).
fn contig(cols: &[usize]) -> Option<usize> {
    let s = cols.first().copied().unwrap_or(0);
    cols.iter()
        .enumerate()
        .all(|(i, &c)| c == s + i)
        .then_some(s)
}

/// `f(chunk index)` for the chunks of `0..n` rows, partial results added element-wise in chunk order.
fn reduce_rows<S: Scalar>(
    n: usize,
    len: usize,
    par: bool,
    f: impl Fn(usize, usize, &mut [S]) + Sync + Send,
) -> Vec<S> {
    let nb = n.div_ceil(RCHUNK);
    let one = |c: usize| {
        let mut v = vec![S::zero(); len];
        f(c * RCHUNK, ((c + 1) * RCHUNK).min(n), &mut v);
        v
    };
    if nb <= 1 {
        return if nb == 0 {
            vec![S::zero(); len]
        } else {
            one(0)
        };
    }
    let parts: Vec<Vec<S>> = if use_par(par) {
        #[cfg(feature = "rayon")]
        {
            (0..nb).into_par_iter().map(one).collect()
        }
        #[cfg(not(feature = "rayon"))]
        {
            (0..nb).map(one).collect()
        }
    } else {
        (0..nb).map(one).collect()
    };
    let mut it = parts.into_iter();
    let mut acc = it.next().unwrap_or_else(|| vec![S::zero(); len]);
    for p in it {
        for (a, b) in acc.iter_mut().zip(p) {
            *a += b;
        }
    }
    acc
}

/// Row-wise work over the rows of `y` (`b` scalars each), in parallel with `par`.
pub(crate) fn for_rows<S: Scalar>(
    y: &mut [S],
    b: usize,
    par: bool,
    f: impl Fn(usize, &mut [S]) + Sync + Send,
) {
    if b == 0 {
        return;
    }
    if use_par(par) {
        #[cfg(feature = "rayon")]
        {
            y.par_chunks_mut(256 * b).enumerate().for_each(|(t, c)| {
                for (r, row) in c.chunks_mut(b).enumerate() {
                    f(t * 256 + r, row);
                }
            });
            return;
        }
    }
    for (i, row) in y.chunks_mut(b).enumerate() {
        f(i, row);
    }
}

/// Local part of `G = X[:, xc]^H Y[:, yc]` (`xc.len() x yc.len()`, row-major), `X` of `bx` and `Y` of `by` columns.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gram<S: Scalar>(
    n: usize,
    x: &[S],
    bx: usize,
    xc: &[usize],
    y: &[S],
    by: usize,
    yc: &[usize],
    par: bool,
) -> Vec<S> {
    let (p, q) = (xc.len(), yc.len());
    if let (Some(a0), Some(b0)) = (contig(xc), contig(yc)) {
        if p == 0 || q == 0 {
            return vec![S::zero(); p * q];
        }
        // per chunk: g += X[lo..hi, a0..a0+p]^H Y[lo..hi, b0..b0+q]
        return reduce_rows(n, p * q, par, |lo, hi, g| {
            gemm(
                p,
                hi - lo,
                q,
                1.0,
                x,
                Lay::tr(lo * bx + a0, bx),
                Conj::Yes,
                y,
                Lay::rm(lo * by + b0, by),
                1.0,
                g,
                Lay::rm(0, q),
            );
        });
    }
    reduce_rows(n, p * q, par, |lo, hi, g| {
        for r in lo..hi {
            let xr = &x[r * bx..(r + 1) * bx];
            let yr = &y[r * by..(r + 1) * by];
            for (a, &i) in xc.iter().enumerate() {
                let xi = xr[i].conj();
                let gr = &mut g[a * q..(a + 1) * q];
                for (o, &j) in gr.iter_mut().zip(yc) {
                    *o += xi * yr[j];
                }
            }
        }
    })
}

/// Local part of the packed lower triangle of `X^H Y` over all `b` columns of both (`t = b (b + 1) / 2` entries,
/// row `i`, columns `0..=i`, row by row).
pub(crate) fn gram_lower<S: Scalar>(n: usize, x: &[S], y: &[S], b: usize, par: bool) -> Vec<S> {
    let t = b * (b + 1) / 2;
    if b == 0 {
        return Vec::new();
    }
    // per chunk: the full b x b product by GEMM, then its lower triangle
    reduce_rows(n, t, par, |lo, hi, g| {
        let mut f = vec![S::zero(); b * b];
        gemm(
            b,
            hi - lo,
            b,
            1.0,
            x,
            Lay::tr(lo * b, b),
            Conj::Yes,
            y,
            Lay::rm(lo * b, b),
            0.0,
            &mut f,
            Lay::rm(0, b),
        );
        let mut o = 0;
        for i in 0..b {
            for j in 0..=i {
                g[o] += f[i * b + j];
                o += 1;
            }
        }
    })
}

/// The full Hermitian `b x b` matrix from a packed lower triangle `H[i][j], j <= i` (the strict upper part is the
/// conjugate of the lower one; the diagonal keeps its real part only).
pub(crate) fn unpack_lower<S: Scalar>(p: &[S], b: usize) -> Vec<S> {
    let mut h = vec![S::zero(); b * b];
    let mut o = 0;
    for i in 0..b {
        for j in 0..=i {
            let v = if i == j {
                S::from_real(p[o].re())
            } else {
                p[o]
            };
            h[i * b + j] = v;
            h[j * b + i] = v.conj();
            o += 1;
        }
    }
    h
}

/// `X <- X Z` in place for a `b x c` matrix `Z` (`c <= b`): the `c` columns of the product are written into the
/// first `c` columns of each row (the others are left as they were). Row by row with a `c`-element scratch; each
/// element is `sum_k x[r, k] z[k, j]` in `k` order.
pub(crate) fn rotate<S: Scalar>(x: &mut [S], b: usize, z: &[S], c: usize, par: bool) {
    if b == 0 {
        return;
    }
    // per band of rows: T = X_band Z by GEMM into scratch, then the first c columns of each row
    let task = |rows: &mut [S]| {
        let nr = rows.len() / b;
        if nr == 0 || c == 0 {
            return;
        }
        let mut t = vec![S::zero(); nr * c];
        gemm(
            nr,
            b,
            c,
            1.0,
            rows,
            Lay::rm(0, b),
            Conj::No,
            z,
            Lay::rm(0, c),
            0.0,
            &mut t,
            Lay::rm(0, c),
        );
        for (row, tr) in rows.chunks_mut(b).zip(t.chunks(c)) {
            row[..c].copy_from_slice(tr);
        }
    };
    if use_par(par) {
        #[cfg(feature = "rayon")]
        {
            x.par_chunks_mut(256 * b).for_each(task);
            return;
        }
    }
    task(x);
}

/// `out[:, oc] = X[:, xc] C` (`C` is `xc.len() x oc.len()`), overwriting those columns of `out` (`bo` columns).
#[allow(clippy::too_many_arguments)]
pub(crate) fn mul_into<S: Scalar>(
    out: &mut [S],
    bo: usize,
    oc: &[usize],
    x: &[S],
    bx: usize,
    xc: &[usize],
    c: &[S],
    par: bool,
) {
    let q = oc.len();
    if let (Some(o0), Some(x0)) = (contig(oc), contig(xc)) {
        let m = out.len().checked_div(bo).unwrap_or(0);
        if m == 0 || q == 0 {
            return;
        }
        if xc.is_empty() {
            for_rows(out, bo, par, |_, orow| {
                orow[o0..o0 + q].iter_mut().for_each(|v| *v = S::zero());
            });
            return;
        }
        gemm_par(
            m,
            xc.len(),
            q,
            1.0,
            x,
            Lay::rm(x0, bx),
            Conj::No,
            c,
            Lay::rm(0, q),
            0.0,
            out,
            Lay::rm(o0, bo),
            par,
        );
        return;
    }
    for_rows(out, bo, par, |r, orow| {
        let xr = &x[r * bx..(r + 1) * bx];
        for (j, &o) in oc.iter().enumerate() {
            let mut acc = S::zero();
            for (k, &i) in xc.iter().enumerate() {
                acc += xr[i] * c[k * q + j];
            }
            orow[o] = acc;
        }
    });
}

/// `Y[:, yc] -= X[:, xc] C` (`C` is `xc.len() x yc.len()`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn sub_mul<S: Scalar>(
    y: &mut [S],
    by: usize,
    yc: &[usize],
    x: &[S],
    bx: usize,
    xc: &[usize],
    c: &[S],
    par: bool,
) {
    let q = yc.len();
    if let (Some(y0), Some(x0)) = (contig(yc), contig(xc)) {
        let m = y.len().checked_div(by).unwrap_or(0);
        if m == 0 || q == 0 || xc.is_empty() {
            return;
        }
        gemm_par(
            m,
            xc.len(),
            q,
            -1.0,
            x,
            Lay::rm(x0, bx),
            Conj::No,
            c,
            Lay::rm(0, q),
            1.0,
            y,
            Lay::rm(y0, by),
            par,
        );
        return;
    }
    for_rows(y, by, par, |r, yrow| {
        let xr = &x[r * bx..(r + 1) * bx];
        for (j, &o) in yc.iter().enumerate() {
            let mut acc = S::zero();
            for (k, &i) in xc.iter().enumerate() {
                acc += xr[i] * c[k * q + j];
            }
            yrow[o] -= acc;
        }
    });
}

/// Copy columns `xc` of `X` (`bx` columns) into columns `oc` of `out` (`bo` columns).
pub(crate) fn copy_cols<S: Scalar>(
    out: &mut [S],
    bo: usize,
    oc: &[usize],
    x: &[S],
    bx: usize,
    xc: &[usize],
    par: bool,
) {
    for_rows(out, bo, par, |r, orow| {
        let xr = &x[r * bx..(r + 1) * bx];
        for (&o, &i) in oc.iter().zip(xc) {
            orow[o] = xr[i];
        }
    });
}

/// Local parts of the squared column norms of `R = AX - BX diag(theta)` (`bx = None`: `R = AX - X theta`), and of
/// `||x_j||^2` (the drift monitor), as `[r_0..r_{b-1}, x_0..x_{b-1}]` real words; a non-finite entry makes the sums
/// non-finite.
pub(crate) fn resid_norms<S: Scalar>(
    n: usize,
    ax: &[S],
    x: &[S],
    bx: Option<&[S]>,
    theta: &[f64],
    b: usize,
    par: bool,
) -> Vec<f64> {
    let v: Vec<S> = reduce_rows(n, 2 * b, par, |lo, hi, g| {
        for r in lo..hi {
            let a = &ax[r * b..(r + 1) * b];
            let xr = &x[r * b..(r + 1) * b];
            let br = bx.map(|m| &m[r * b..(r + 1) * b]).unwrap_or(xr);
            for j in 0..b {
                let d = a[j] - br[j].mul_real(theta[j]);
                g[j] += S::from_real(d.abs2());
                g[b + j] += S::from_real(xr[j].abs2());
            }
        }
    });
    v.iter().map(|s| s.re()).collect()
}

/// Local parts of the squared column norms of `X` (`b` columns), as real words.
pub(crate) fn col_norms2<S: Scalar>(n: usize, x: &[S], b: usize, par: bool) -> Vec<f64> {
    let v: Vec<S> = reduce_rows(n, b, par, |lo, hi, g| {
        for r in lo..hi {
            for (gj, xj) in g.iter_mut().zip(&x[r * b..(r + 1) * b]) {
                *gj += S::from_real(xj.abs2());
            }
        }
    });
    v.iter().map(|s| s.re()).collect()
}

/// `y = alpha * (t - c y_cur) - g * y_prev` written into `t` (the filter step; `t` holds `A y_cur` on entry): per
/// element `(t - y_cur * c) * alpha - y_prev * g`, in that order.
pub(crate) fn cheb_step<S: Scalar>(
    t: &mut [S],
    ycur: &[S],
    yprev: Option<&[S]>,
    c: f64,
    alpha: f64,
    g: f64,
    par: bool,
) {
    const E: usize = 4096;
    let task = |(q, tc): (usize, &mut [S])| {
        let off = q * E;
        for (k, o) in tc.iter_mut().enumerate() {
            let mut v = (*o - ycur[off + k].mul_real(c)).mul_real(alpha);
            if let Some(p) = yprev {
                v -= p[off + k].mul_real(g);
            }
            *o = v;
        }
    };
    if use_par(par) {
        #[cfg(feature = "rayon")]
        {
            t.par_chunks_mut(E).enumerate().for_each(task);
            return;
        }
    }
    t.chunks_mut(E).enumerate().for_each(task);
}

/// Words of a scalar slice (for the all-reduce).
pub(crate) fn to_words<S: Scalar>(v: &[S]) -> Vec<f64> {
    let mut w = Vec::with_capacity(v.len() * S::WORDS);
    crate::scalar::push_words(v, &mut w);
    w
}
