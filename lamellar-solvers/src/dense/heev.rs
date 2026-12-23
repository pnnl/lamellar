//! Hermitian eigenvalues and eigenvectors: Householder reduction of the lower triangle to a real symmetric
//! tridiagonal (`xHETD2`-style; for `c64` the off-diagonals are real because every `beta` is), then the crate's
//! implicit QL / QR (`linalg::tridiag`, LAPACK `xSTEQR`). [`eigvalsh`] runs the same iteration without accumulating
//! vectors (`O(d^2)` after the `(4/3) d^3` reduction) and gives the same bits as the eigenvalues of [`eigh`].
//!
//! If the iteration does not converge within its budget (`30 d` sweeps) and `d <= 300`, both fall back to cyclic
//! Jacobi on the (scaled) Hermitian matrix ([`super::jacobi`]); again both take the same path and give the same
//! eigenvalue bits. Otherwise the `Tridiag` error is returned.
//!
//! The input is scaled by a power of two first (exact; none for an all-zero input, which returns exactly zero
//! eigenvalues and the identity), and the eigenvalues are scaled back.

use super::jacobi::{JACOBI_MAX_D, jacobi_eigh};
use super::{DenseError, Mat, MatRef, householder::larfg, mul_pow2, pow2_exp, scal_pow2};
use crate::linalg::tridiag::{self, ImplicitQl, SymTridiagEigen, TridiagError};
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

/// The full Hermitian matrix (row-major) from the lower triangle and the real diagonal, scaled by `2^-k`; checks the
/// shape and finiteness.
fn scaled_full<S: Scalar>(h: MatRef<'_, S>) -> Result<(Vec<S>, Option<i32>), DenseError> {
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
    let mut a = vec![S::zero(); d * d];
    for i in 0..d {
        for j in 0..i {
            let x = sc(h.get(i, j));
            a[i * d + j] = x;
            a[j * d + i] = x.conj();
        }
        a[i * d + i] = S::from_real(sc(h.get(i, i)).re());
    }
    Ok((a, k))
}

fn reduce<S: Scalar>(h: MatRef<'_, S>) -> Result<Reduced<S>, DenseError> {
    let d = h.rows();
    let (mut a, k) = scaled_full(h)?;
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
    let mut vals = match tridiag::eigvals(
        &red.diag,
        &red.off,
        ImplicitQl::default().max_iter_per_eigenvalue,
    ) {
        Ok(v) => v,
        Err(err) => fallback(h, err, false)?.0,
    };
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
    if let Err(err) = ImplicitQl::default().eigen(&red.diag, &red.off, &mut vals, &mut zc) {
        let (mut vals, z) = fallback(h, err, true)?;
        for v in vals.iter_mut() {
            *v = unscale(*v, red.k);
        }
        return Ok((vals, Mat::from_row_major(d, d, z.unwrap_or_default())?));
    }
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

/// The Jacobi fallback after a tridiagonal `err`: the scaled eigenvalues (ascending) and, if `want_vectors`, the
/// row-major eigenvectors; `err` itself when `d > JACOBI_MAX_D`, the error is not `NoConvergence`, or Jacobi does not
/// converge either.
#[allow(clippy::type_complexity)]
fn fallback<S: Scalar>(
    h: MatRef<'_, S>,
    err: TridiagError,
    want_vectors: bool,
) -> Result<(Vec<f64>, Option<Vec<S>>), DenseError> {
    let d = h.rows();
    if !matches!(err, TridiagError::NoConvergence { .. }) || d > JACOBI_MAX_D {
        return Err(err.into());
    }
    let (mut a, _) = scaled_full(h)?;
    jacobi_eigh(&mut a, d, want_vectors).ok_or_else(|| err.into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::c64;

    /// The recorded Rayleigh-Ritz and search-direction Gram matrices (`tests/data`).
    pub(crate) const DUMPS: [(&str, &str); 5] = [
        (
            "cluster60",
            include_str!("../../tests/data/eigh-cluster60.hex"),
        ),
        ("ritz120", include_str!("../../tests/data/eigh-ritz120.hex")),
        ("ritz103", include_str!("../../tests/data/eigh-ritz103.hex")),
        ("pgram60", include_str!("../../tests/data/eigh-pgram60.hex")),
        ("pgram49", include_str!("../../tests/data/eigh-pgram49.hex")),
    ];

    fn load_hex(text: &str) -> Mat<f64> {
        let rows: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
        let n = rows.len();
        let mut a = vec![0.0f64; n * n];
        for (i, row) in rows.iter().enumerate() {
            for (j, h) in row.split_whitespace().enumerate() {
                let x = f64::from_bits(u64::from_str_radix(h, 16).unwrap());
                a[i * n + j] = x;
                a[j * n + i] = x;
            }
        }
        Mat::from_row_major(n, n, a).unwrap()
    }

    /// The recorded Ritz and Gram matrices converge in the QL / QR itself, well inside the `30 n` budget,
    /// although their first eigenvalue needs more than the old 30 sweeps; `SOLVERS_EIGH_STATS=1` prints the counters.
    #[test]
    fn ritz_dumps_converge_without_fallback() {
        for (name, text) in DUMPS {
            let h = load_hex(text);
            let red = reduce(h.as_ref()).unwrap();
            let n = red.d;
            let mut d = red.diag.clone();
            let mut e = red.off.clone();
            e.push(0.0);
            let st = tridiag::steqr(&mut d, &mut e, None, 30 * n as u64)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            if std::env::var_os("SOLVERS_EIGH_STATS").is_some() {
                println!("steqr {name}: n {n} {st:?}");
            }
            assert!(st.sweeps <= 3 * n as u64, "{name}: {st:?}");
            // the same bits with vectors
            let mut d2 = red.diag.clone();
            let mut e2 = red.off.clone();
            e2.push(0.0);
            let mut z = vec![0.0; n * n];
            for i in 0..n {
                z[i + n * i] = 1.0;
            }
            let st2 = tridiag::steqr(&mut d2, &mut e2, Some(&mut z), 30 * n as u64).unwrap();
            assert_eq!(st, st2);
            assert!(d.iter().zip(&d2).all(|(a, b)| a.to_bits() == b.to_bits()));
        }
    }

    #[test]
    fn jacobi_fallback() {
        let h = load_hex(DUMPS[4].1);
        let d = h.rows();
        let err = TridiagError::NoConvergence { index: 0 };
        let (v1, z) = fallback(h.as_ref(), err.clone(), true).unwrap();
        let (v2, none) = fallback(h.as_ref(), err.clone(), false).unwrap();
        assert!(none.is_none() && z.as_ref().map(|z| z.len()) == Some(d * d));
        assert!(v1.iter().zip(&v2).all(|(a, b)| a.to_bits() == b.to_bits()));
        let (vq, _) = eigh(h.as_ref()).unwrap();
        let k = red_k(&h);
        let norm = vq.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        for (a, b) in vq.iter().zip(&v1) {
            assert!((a - unscale(*b, k)).abs() <= 10.0 * d as f64 * f64::EPSILON * norm);
        }
        // only NoConvergence falls back, and only up to JACOBI_MAX_D
        assert!(fallback(h.as_ref(), TridiagError::NonFinite, false).is_err());
        let big: Mat<c64> = Mat::zeros(JACOBI_MAX_D + 1, JACOBI_MAX_D + 1);
        assert!(matches!(
            fallback(big.as_ref(), err, false),
            Err(DenseError::Tridiag(TridiagError::NoConvergence {
                index: 0
            }))
        ));
    }

    fn red_k(h: &Mat<f64>) -> Option<i32> {
        reduce(h.as_ref()).unwrap().k
    }
}
