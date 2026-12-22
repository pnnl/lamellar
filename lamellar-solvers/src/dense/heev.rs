//! Hermitian eigenvalues and eigenvectors: Householder reduction of the lower triangle to a real symmetric
//! tridiagonal (`xHETD2`-style; for `c64` the off-diagonals are real because every `beta` is), then the crate's
//! implicit QL. [`eigvalsh`] runs the QL without accumulating vectors (`O(d^2)` after the `(4/3) d^3` reduction) and
//! gives the same bits as the eigenvalues of [`eigh`].
//!
//! The input is scaled by a power of two first (exact; none for an all-zero input, which returns exactly zero
//! eigenvalues and the identity), and the eigenvalues are scaled back.

use super::{DenseError, Mat, MatRef, householder::larfg, mul_pow2, pow2_exp, scal_pow2};
use crate::linalg::tridiag::{ImplicitQl, SymTridiagEigen, TridiagError, negligible};
use crate::scalar::Scalar;

/// The reduction: the scaled full Hermitian copy reduced in place, the tridiagonal and the reflectors.
struct Reduced<S> {
    d: usize,
    /// row-major `d x d`; the vector of reflector `i` is `[1; a[(i+2).., i]]` on rows `i+1..d`
    a: Vec<S>,
    diag: Vec<f64>,
    off: Vec<f64>,
    taus: Vec<S>,
    /// the scaling exponent (eigenvalues are multiplied by `2^k`)
    k: Option<i32>,
}

fn reduce<S: Scalar>(h: MatRef<'_, S>) -> Result<Reduced<S>, DenseError> {
    let d = h.rows();
    if h.cols() != d {
        return Err(DenseError::Shape {
            what: "hermitian matrix columns",
            expected: d as u64,
            got: h.cols() as u64,
        });
    }
    let mut amax = 0.0f64;
    for i in 0..d {
        for j in 0..=i {
            let x = h.get(i, j);
            let (re, im) = (x.re(), if i == j { 0.0 } else { x.im() });
            if !re.is_finite() || !im.is_finite() {
                return Err(DenseError::NonFinite {
                    what: "hermitian matrix",
                });
            }
            amax = amax.max(re.abs()).max(im.abs());
        }
    }
    let k = pow2_exp(amax);
    let sc = |x: S| match k {
        Some(k) => scal_pow2(x, -k),
        None => x,
    };
    // the full Hermitian matrix from the lower triangle and the real diagonal
    let mut a = vec![S::zero(); d * d];
    for i in 0..d {
        for j in 0..i {
            let x = sc(h.get(i, j));
            a[i * d + j] = x;
            a[j * d + i] = x.conj();
        }
        a[i * d + i] = S::from_real(sc(h.get(i, i)).re());
    }
    let mut off = Vec::with_capacity(d.saturating_sub(1));
    let mut taus = Vec::with_capacity(d.saturating_sub(1));
    let mut x: Vec<S> = Vec::with_capacity(d);
    let mut y: Vec<S> = vec![S::zero(); d];
    let mut wv: Vec<S> = vec![S::zero(); d];
    if k.is_some() {
        for i in 0..d.saturating_sub(1) {
            x.clear();
            x.extend((i + 2..d).map(|r| a[r * d + i]));
            let (beta, tau) = larfg(a[(i + 1) * d + i], &mut x);
            off.push(beta);
            taus.push(tau);
            a[(i + 1) * d + i] = S::from_real(beta);
            for (t, r) in (i + 2..d).enumerate() {
                a[r * d + i] = x[t];
            }
            if tau == S::zero() {
                continue;
            }
            // trailing block B = a[i+1.., i+1..] (order mm), v = [1; x]
            let o = i + 1;
            let mm = d - o;
            let v = |t: usize| if t == 0 { S::one() } else { x[t - 1] };
            // y = B v
            for (r, yr) in y.iter_mut().enumerate().take(mm) {
                let row = &a[(o + r) * d + o..(o + r + 1) * d];
                let mut s = S::zero();
                for (c, &b) in row.iter().enumerate() {
                    s += b * v(c);
                }
                *yr = s;
            }
            // vy = v^H y (real for a Hermitian B)
            let mut vy = S::zero();
            for (r, &yr) in y.iter().enumerate().take(mm) {
                vy += v(r).conj() * yr;
            }
            let half = 0.5 * tau.abs2() * vy.re();
            for r in 0..mm {
                wv[r] = tau * y[r] - v(r).mul_real(half);
            }
            // B <- B - v w^H - w v^H (stays exactly Hermitian: the (c, r) entry is the conjugate of the (r, c) one)
            for r in 0..mm {
                let (vr, wr) = (v(r), wv[r]);
                let row = &mut a[(o + r) * d + o..(o + r + 1) * d];
                for (c, b) in row.iter_mut().enumerate() {
                    *b -= vr * wv[c].conj() + wr * v(c).conj();
                }
            }
        }
    } else {
        off.resize(d.saturating_sub(1), 0.0);
        taus.resize(d.saturating_sub(1), S::zero());
    }
    let diag: Vec<f64> = (0..d).map(|i| a[i * d + i].re()).collect();
    Ok(Reduced {
        d,
        a,
        diag,
        off,
        taus,
        k,
    })
}

fn unscale(x: f64, k: Option<i32>) -> f64 {
    match k {
        Some(k) => mul_pow2(x, k),
        None => x,
    }
}

/// The eigenvalues (ascending) of a Hermitian `d x d` matrix, read from its lower triangle and the real part of its
/// diagonal. Values only: the QL does not accumulate vectors.
pub fn eigvalsh<S: Scalar>(h: MatRef<'_, S>) -> Result<Vec<f64>, DenseError> {
    let red = reduce(h)?;
    if red.d == 0 {
        return Ok(Vec::new());
    }
    let mut vals = ql_values(
        &red.diag,
        &red.off,
        ImplicitQl::default().max_iter_per_eigenvalue,
    )?;
    for v in vals.iter_mut() {
        *v = unscale(*v, red.k);
    }
    Ok(vals)
}

/// The eigenvalues (ascending) and orthonormal eigenvectors (the columns of the returned row-major matrix, in the
/// order of the values) of a Hermitian `d x d` matrix, read as [`eigvalsh`] reads it.
pub fn eigh<S: Scalar>(h: MatRef<'_, S>) -> Result<(Vec<f64>, Mat<S>), DenseError> {
    let red = reduce(h)?;
    let d = red.d;
    if d == 0 {
        return Ok((Vec::new(), Mat::zeros(0, 0)));
    }
    let mut vals = vec![0.0; d];
    let mut zc = vec![0.0; d * d];
    ImplicitQl::default().eigen(&red.diag, &red.off, &mut vals, &mut zc)?;
    for v in vals.iter_mut() {
        *v = unscale(*v, red.k);
    }
    // column-major real Z_T -> row-major Z (A4), then Z <- Q Z, Q = H_0 ... H_{d-2}
    let mut z = vec![S::zero(); d * d];
    for r in 0..d {
        for c in 0..d {
            z[r * d + c] = S::from_real(zc[r + d * c]);
        }
    }
    let a = &red.a;
    let mut w = vec![S::zero(); d];
    for i in (0..d.saturating_sub(1)).rev() {
        let tau = red.taus[i];
        if tau == S::zero() {
            continue;
        }
        let o = i + 1;
        let v = |r: usize| if r == o { S::one() } else { a[r * d + i] };
        w.iter_mut().for_each(|x| *x = S::zero());
        for r in o..d {
            let vr = v(r).conj();
            for (wc, &zc) in w.iter_mut().zip(&z[r * d..(r + 1) * d]) {
                *wc += vr * zc;
            }
        }
        for r in o..d {
            let tv = tau * v(r);
            for (zc, &wc) in z[r * d..(r + 1) * d].iter_mut().zip(&w) {
                *zc -= tv * wc;
            }
        }
    }
    Ok((vals, Mat::from_row_major(d, d, z)?))
}

/// The eigenvalues of a symmetric tridiagonal matrix by the same implicit QL as [`ImplicitQl`] (the same operations
/// on the diagonal and off-diagonal, so the same bits), without the eigenvector accumulation.
fn ql_values(diag: &[f64], off: &[f64], max_iter: u32) -> Result<Vec<f64>, TridiagError> {
    let n = diag.len();
    if n == 0 || off.len() + 1 != n {
        return Err(TridiagError::BadShape);
    }
    if diag.iter().chain(off).any(|x| !x.is_finite()) {
        return Err(TridiagError::NonFinite);
    }
    if n == 1 {
        return Ok(vec![diag[0]]);
    }
    let amax = diag.iter().chain(off).fold(0.0f64, |m, x| m.max(x.abs()));
    let sc = tridiag_scale_for(amax);
    let mut d: Vec<f64> = diag.iter().map(|x| x * sc).collect();
    let mut e: Vec<f64> = off.iter().map(|x| x * sc).collect();
    e.push(0.0);
    // the same deflation test and running norm floor as ImplicitQl (EISPACK tql2's tst1)
    let mut tst1 = 0.0f64;
    for l in 0..n {
        tst1 = tst1.max(d[l].abs() + e[l].abs());
        let mut iter = 0u32;
        loop {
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
            if iter >= max_iter {
                return Err(TridiagError::NoConvergence { index: l });
            }
            iter += 1;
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
            }
            if underflow {
                continue;
            }
            d[l] -= p;
            e[l] = g;
            e[m] = 0.0;
        }
    }
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by(|&a, &b| d[a].total_cmp(&d[b]));
    Ok(idx.iter().map(|&i| d[i] / sc).collect())
}

/// The scaling rule of `linalg::tridiag` (kept identical so that both paths give the same bits).
fn tridiag_scale_for(amax: f64) -> f64 {
    const BIG: f64 = 1.0e150;
    const SMALL: f64 = 1.0e-150;
    if amax == 0.0 || (SMALL..=BIG).contains(&amax) {
        return 1.0;
    }
    let k = amax.log2().floor().clamp(-1000.0, 1000.0) as i32;
    2.0f64.powi(-k)
}
