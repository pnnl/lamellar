//! Householder reflectors and the QR kernels of TSQR: the QR of a row-major block (a leaf), the merge of two
//! stacked upper triangles, and the application of both to blocks.
//!
//! Conventions (LAPACK `xLARFG` / `xGEQR2`): `H = I - tau v v^H` with `v_0 = 1`, and `H^H [alpha; x] = [beta; 0]`
//! with `beta = -sgn(Re alpha) ||[alpha; x]||` real, where `sgn(+0) = sgn(-0) = +1` (so the sign of a zero never
//! decides a branch). `tau = 0` (the identity) for a zero `x` and a real `alpha`. `Q = H_0 H_1 ... H_{r-1}`.

use super::{DenseError, Mat, MatRef, SUM_BLOCK, nrm2, recip};
use crate::scalar::Scalar;

/// `+1` for `x >= 0` **and for `-0.0`**, `-1` otherwise (N2: the reflector never branches on the sign of a zero).
#[inline]
pub(crate) fn sgn(x: f64) -> f64 {
    if x < 0.0 { -1.0 } else { 1.0 }
}

/// Generate a reflector for `[alpha; x]`: returns `(beta, tau)` and overwrites `x` with `v[1..]`.
pub(crate) fn larfg<S: Scalar>(alpha: S, x: &mut [S]) -> (f64, S) {
    let mut xnorm = nrm2(x);
    let (mut ar, mut ai) = (alpha.re(), alpha.im());
    if xnorm == 0.0 && ai == 0.0 {
        return (ar, S::zero());
    }
    let mut beta = -sgn(ar) * ar.hypot(ai).hypot(xnorm);
    let safmin = f64::MIN_POSITIVE / f64::EPSILON;
    let rsafmn = 1.0 / safmin;
    let mut knt = 0;
    if beta.abs() < safmin {
        // beta (and hence x) is tiny: rescale (exact powers of two) until it is not, as LAPACK does
        loop {
            knt += 1;
            for v in x.iter_mut() {
                *v = v.mul_real(rsafmn);
            }
            beta *= rsafmn;
            ar *= rsafmn;
            ai *= rsafmn;
            if beta.abs() >= safmin || knt >= 20 {
                break;
            }
        }
        xnorm = nrm2(x);
        beta = -sgn(ar) * ar.hypot(ai).hypot(xnorm);
    }
    let tau = S::from_parts((beta - ar) / beta, -ai / beta);
    let scal = recip(S::from_parts(ar - beta, ai));
    for v in x.iter_mut() {
        *v *= scal;
    }
    for _ in 0..knt {
        beta *= safmin;
    }
    (beta, tau)
}

// ------------------------------------------------------------------------------------------------ leaves

/// `w += part; part = 0` (the end of one partial sum of [`SUM_BLOCK`] rows).
#[inline]
fn flush<S: Scalar>(w: &mut [S], part: &mut [S]) {
    for (wc, pc) in w.iter_mut().zip(part.iter_mut()) {
        *wc += *pc;
        *pc = S::zero();
    }
}

/// QR of a `k x n` row-major block in place (`a.len() == k * n`): `R` in the upper trapezoid (real diagonal), the
/// vectors `v_j[1..]` below the diagonal, column `j`. Returns the `min(k, n)` taus. Sequential, row order.
pub(crate) fn geqr2<S: Scalar>(a: &mut [S], k: usize, n: usize) -> Vec<S> {
    let r = k.min(n);
    let mut taus = Vec::with_capacity(r);
    let mut x: Vec<S> = Vec::with_capacity(k);
    let mut w: Vec<S> = vec![S::zero(); n];
    let mut part: Vec<S> = vec![S::zero(); n];
    for j in 0..r {
        x.clear();
        x.extend((j + 1..k).map(|i| a[i * n + j]));
        let (beta, tau) = larfg(a[j * n + j], &mut x);
        a[j * n + j] = S::from_real(beta);
        for (t, i) in (j + 1..k).enumerate() {
            a[i * n + j] = x[t];
        }
        taus.push(tau);
        if tau == S::zero() || j + 1 == n {
            continue;
        }
        let ct = tau.conj();
        // w = v^H A[j.., j+1..], streamed by rows, in partial sums of SUM_BLOCK rows
        w[j + 1..].copy_from_slice(&a[j * n + j + 1..(j + 1) * n]);
        part[j + 1..].iter_mut().for_each(|p| *p = S::zero());
        for (b, i) in (j + 1..k).enumerate() {
            let vi = a[i * n + j].conj();
            let row = &a[i * n + j + 1..(i + 1) * n];
            for (pc, &ac) in part[j + 1..].iter_mut().zip(row) {
                *pc += vi * ac;
            }
            if (b + 1) % SUM_BLOCK == 0 || i + 1 == k {
                flush(&mut w[j + 1..], &mut part[j + 1..]);
            }
        }
        for wc in w[j + 1..].iter_mut() {
            *wc *= ct;
        }
        for (ac, &wc) in a[j * n + j + 1..(j + 1) * n].iter_mut().zip(&w[j + 1..]) {
            *ac -= wc;
        }
        for i in j + 1..k {
            let vi = a[i * n + j];
            for (ac, &wc) in a[i * n + j + 1..(i + 1) * n].iter_mut().zip(&w[j + 1..]) {
                *ac -= vi * wc;
            }
        }
    }
    taus
}

/// The `n x n` R of a factored `k x n` leaf: its upper trapezoid, zero rows below `min(k, n)` (a leaf or PE with
/// zero rows gives the zero matrix, N4).
pub(crate) fn leaf_r<S: Scalar>(a: &[S], k: usize, n: usize) -> Vec<S> {
    let mut r = vec![S::zero(); n * n];
    for i in 0..k.min(n) {
        r[i * n + i..(i + 1) * n].copy_from_slice(&a[i * n + i..(i + 1) * n]);
    }
    r
}

/// `out (k x kk) = Q_leaf [Y; 0]`, with `Y` the first `min(k, n)` rows of `y` (`n x kk` row-major), from the
/// reflectors of a leaf factored by [`geqr2`] (`v` is the factored block).
pub(crate) fn leaf_apply_q<S: Scalar>(
    v: &[S],
    taus: &[S],
    k: usize,
    n: usize,
    y: &[S],
    kk: usize,
    out: &mut [S],
) {
    let r = taus.len();
    out.iter_mut().for_each(|o| *o = S::zero());
    out[..r * kk].copy_from_slice(&y[..r * kk]);
    let mut w = vec![S::zero(); kk];
    let mut part = vec![S::zero(); kk];
    for j in (0..r).rev() {
        let t = taus[j];
        if t == S::zero() {
            continue;
        }
        w.copy_from_slice(&out[j * kk..(j + 1) * kk]);
        for (b, i) in (j + 1..k).enumerate() {
            let vi = v[i * n + j].conj();
            for (pc, &oc) in part.iter_mut().zip(&out[i * kk..(i + 1) * kk]) {
                *pc += vi * oc;
            }
            if (b + 1) % SUM_BLOCK == 0 || i + 1 == k {
                flush(&mut w, &mut part);
            }
        }
        for wc in w.iter_mut() {
            *wc *= t;
        }
        for (oc, &wc) in out[j * kk..(j + 1) * kk].iter_mut().zip(&w) {
            *oc -= wc;
        }
        for i in j + 1..k {
            let vi = v[i * n + j];
            for (oc, &wc) in out[i * kk..(i + 1) * kk].iter_mut().zip(&w) {
                *oc -= vi * wc;
            }
        }
    }
}

/// `y (n x kk) = first n rows of Q_leaf^H B` (rows beyond `min(k, n)` zero), `b` is `k x kk`.
pub(crate) fn leaf_apply_qh<S: Scalar>(
    v: &[S],
    taus: &[S],
    k: usize,
    n: usize,
    b: MatRef<'_, S>,
    kk: usize,
) -> Vec<S> {
    let r = taus.len();
    let mut t: Vec<S> = Vec::with_capacity(k * kk);
    for i in 0..k {
        t.extend_from_slice(b.row(i));
    }
    let mut w = vec![S::zero(); kk];
    let mut part = vec![S::zero(); kk];
    for j in 0..r {
        let ct = taus[j].conj();
        if ct == S::zero() {
            continue;
        }
        w.copy_from_slice(&t[j * kk..(j + 1) * kk]);
        for (b, i) in (j + 1..k).enumerate() {
            let vi = v[i * n + j].conj();
            for (pc, &tc) in part.iter_mut().zip(&t[i * kk..(i + 1) * kk]) {
                *pc += vi * tc;
            }
            if (b + 1) % SUM_BLOCK == 0 || i + 1 == k {
                flush(&mut w, &mut part);
            }
        }
        for wc in w.iter_mut() {
            *wc *= ct;
        }
        for (tc, &wc) in t[j * kk..(j + 1) * kk].iter_mut().zip(&w) {
            *tc -= wc;
        }
        for i in j + 1..k {
            let vi = v[i * n + j];
            for (tc, &wc) in t[i * kk..(i + 1) * kk].iter_mut().zip(&w) {
                *tc -= vi * wc;
            }
        }
    }
    let mut y = vec![S::zero(); n * kk];
    y[..r * kk].copy_from_slice(&t[..r * kk]);
    y
}

// ------------------------------------------------------------------------------------------------ merges

/// Merge `[ra; rb]` (two `n x n` upper triangles, zero below the diagonal) in place: `ra` becomes the merged R,
/// `rb`'s upper triangle the reflector vectors (`v_j` = rows `0..=j` of column `j`; its top part is the unit at row
/// `j` of `ra`). Returns the `n` taus. Structured: reflector `j` touches row `j` of `ra` and rows `0..=j` of `rb`.
pub(crate) fn merge<S: Scalar>(ra: &mut [S], rb: &mut [S], n: usize) -> Vec<S> {
    let mut taus = Vec::with_capacity(n);
    let mut x: Vec<S> = Vec::with_capacity(n);
    for j in 0..n {
        x.clear();
        x.extend((0..=j).map(|i| rb[i * n + j]));
        let (beta, tau) = larfg(ra[j * n + j], &mut x);
        ra[j * n + j] = S::from_real(beta);
        for i in 0..=j {
            rb[i * n + j] = x[i];
        }
        taus.push(tau);
        if tau == S::zero() {
            continue;
        }
        let ct = tau.conj();
        for c in j + 1..n {
            let mut w = ra[j * n + c];
            for i in 0..=j {
                w += x[i].conj() * rb[i * n + c];
            }
            w *= ct;
            ra[j * n + c] -= w;
            for i in 0..=j {
                rb[i * n + c] -= x[i] * w;
            }
        }
    }
    taus
}

/// Apply a merge's `Q` (forward, `adjoint = false`: `[top; bot] <- Q_m [top; bot]`) or `Q^H` (`adjoint = true`) to
/// a stacked pair of `n x kk` blocks. `vb` and `taus` as returned by [`merge`].
pub(crate) fn merge_apply<S: Scalar>(
    vb: &[S],
    taus: &[S],
    n: usize,
    top: &mut [S],
    bot: &mut [S],
    kk: usize,
    adjoint: bool,
) {
    let mut w = vec![S::zero(); kk];
    let mut step = |j: usize| {
        let t = if adjoint { taus[j].conj() } else { taus[j] };
        if t == S::zero() {
            return;
        }
        w.copy_from_slice(&top[j * kk..(j + 1) * kk]);
        for i in 0..=j {
            let vi = vb[i * n + j].conj();
            for (wc, &bc) in w.iter_mut().zip(&bot[i * kk..(i + 1) * kk]) {
                *wc += vi * bc;
            }
        }
        for wc in w.iter_mut() {
            *wc *= t;
        }
        for (tc, &wc) in top[j * kk..(j + 1) * kk].iter_mut().zip(&w) {
            *tc -= wc;
        }
        for i in 0..=j {
            let vi = vb[i * n + j];
            for (bc, &wc) in bot[i * kk..(i + 1) * kk].iter_mut().zip(&w) {
                *bc -= vi * wc;
            }
        }
    };
    if adjoint {
        (0..n).for_each(&mut step);
    } else {
        (0..n).rev().for_each(&mut step);
    }
}

// ------------------------------------------------------------------------------------------------ public

/// Householder QR of a local `m x n` matrix (any shape): returns the thin `Q` (`m x min(m, n)`) and `R`
/// (`min(m, n) x n`, upper trapezoidal, real diagonal). Deterministic; no scaling is needed (the reflector norms are
/// computed with scaled accumulation).
pub fn qr<S: Scalar>(a: MatRef<'_, S>) -> Result<(Mat<S>, Mat<S>), DenseError> {
    let (m, n) = (a.rows(), a.cols());
    if !a.is_finite() {
        return Err(DenseError::NonFinite { what: "qr input" });
    }
    let mut w = a.to_mat().into_vec();
    let taus = geqr2(&mut w, m, n);
    let p = m.min(n);
    let mut r = Mat::zeros(p, n);
    for i in 0..p {
        r.as_mut_slice()[i * n + i..(i + 1) * n].copy_from_slice(&w[i * n + i..(i + 1) * n]);
    }
    // Q [I_p; 0]: y = the first p rows of an n x p identity
    let mut y = vec![S::zero(); n * p];
    for i in 0..p {
        y[i * p + i] = S::one();
    }
    let mut q = vec![S::zero(); m * p];
    leaf_apply_q(&w, &taus, m, n, &y, p, &mut q);
    Ok((Mat::from_row_major(m, p, q)?, r))
}

/// The `R` factor of [`qr`] only (`min(m, n) x n`).
pub fn qr_r<S: Scalar>(a: MatRef<'_, S>) -> Result<Mat<S>, DenseError> {
    let (m, n) = (a.rows(), a.cols());
    if !a.is_finite() {
        return Err(DenseError::NonFinite { what: "qr input" });
    }
    let mut w = a.to_mat().into_vec();
    geqr2(&mut w, m, n);
    let p = m.min(n);
    let mut r = Mat::zeros(p, n);
    for i in 0..p {
        r.as_mut_slice()[i * n + i..(i + 1) * n].copy_from_slice(&w[i * n + i..(i + 1) * n]);
    }
    Ok(r)
}
