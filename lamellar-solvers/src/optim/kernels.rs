//! Local, fixed-order kernels of `optim` (crate-private): Grams, row-panel products, element-wise updates, slot dot
//! products, and the small Cholesky / triangular inverse.
//!
//! # Fixed orders (the determinism contract of §8 of the design)
//!
//! - **Grams** `X^H V` of a piece: the rows are cut into [`SLOT_ROWS`] chunks; each chunk's Gram starts from zero and
//!   the chunk Grams are added in chunk order. Inside a chunk the product is one GEMM call per output row band
//!   ([`TILE`] rows of the output); by the `gemm` contract each element depends on its operands and `k` only, so the
//!   band split (and the thread that runs a band) does not change any bit.
//! - **Products** `A W` of an `n x p` piece by a `p x q` matrix: one GEMM per [`PANEL`] rows (`k = p` is never split
//!   across calls); rows are independent.
//! - **Dots**: one partial per [`SLOT_ROWS`] chunk, accumulated element by element in storage order; the partials are
//!   the slots of the exact-slot reduction (the caller folds them).
//! - With `par` (and the `rayon` feature) bands, panels and chunks run on the caller's rayon pool; the task split is
//!   fixed by the shapes, so the bits do not depend on the thread count or on `par`.

#![forbid(unsafe_code)]

use super::SLOT_ROWS;
use crate::dense::gemm::{Conj, Lay, gemm};
use crate::dense::{DenseError, Mat};
use crate::scalar::Scalar;
#[cfg(feature = "rayon")]
use rayon::prelude::*;

/// Rows per GEMM call of the row-panel products.
pub(crate) const PANEL: usize = 64;
/// Output rows per GEMM call of a Gram.
pub(crate) const TILE: usize = 128;
/// Elements per task of the element-wise kernels (a multiple of every row length is not needed: no reduction).
const EW: usize = 1 << 15;

#[inline]
fn use_par(par: bool) -> bool {
    cfg!(feature = "rayon") && par
}

/// Run `f(i)` for `i in 0..n`, on the rayon pool if `par`, and collect in index order.
fn map_tasks<T: Send>(n: usize, par: bool, f: impl Fn(usize) -> T + Sync + Send) -> Vec<T> {
    if use_par(par) && n > 1 {
        #[cfg(feature = "rayon")]
        {
            return (0..n).into_par_iter().map(f).collect();
        }
    }
    (0..n).map(f).collect()
}

/// `Re(conj(a) b)`.
#[inline(always)]
pub(crate) fn rdot<S: Scalar>(a: S, b: S) -> f64 {
    if S::IS_REAL {
        a.re() * b.re()
    } else {
        a.re() * b.re() + a.im() * b.im()
    }
}

/// Read access to stored vector elements: full precision (`[S]`) or the f32 history words.
pub(crate) trait Elems<S>: Sync {
    fn at(&self, i: usize) -> S;
}

impl<S: Scalar> Elems<S> for [S] {
    #[inline(always)]
    fn at(&self, i: usize) -> S {
        self[i]
    }
}

/// f32 words of an `S` vector (`S::WORDS` per element), widened exactly on read.
pub(crate) struct F32<'a>(pub &'a [f32]);

impl<S: Scalar> Elems<S> for F32<'_> {
    #[inline(always)]
    fn at(&self, i: usize) -> S {
        if S::IS_REAL {
            S::from_real(self.0[i] as f64)
        } else {
            S::from_parts(self.0[2 * i] as f64, self.0[2 * i + 1] as f64)
        }
    }
}

/// Round `x` into f32 words (`S::WORDS` per element).
pub(crate) fn to_f32<S: Scalar>(x: &[S], out: &mut [f32]) {
    if S::IS_REAL {
        for (o, v) in out.iter_mut().zip(x) {
            *o = v.re() as f32;
        }
    } else {
        for (o, v) in out.as_chunks_mut::<2>().0.iter_mut().zip(x) {
            o[0] = v.re() as f32;
            o[1] = v.im() as f32;
        }
    }
}

/// Number of [`SLOT_ROWS`] chunks of `rows` rows.
#[inline]
pub(crate) fn chunks(rows: usize) -> usize {
    rows.div_ceil(SLOT_ROWS as usize).max(1)
}

/// The Gram `X^H V` (`p x q`, row-major) of a piece: `x` is `rows x p`, `v` `rows x q`, both row-major.
pub(crate) fn gram<S: Scalar>(
    x: &[S],
    v: &[S],
    rows: usize,
    p: usize,
    q: usize,
    par: bool,
) -> Vec<S> {
    let sr = SLOT_ROWS as usize;
    let nb = p.div_ceil(TILE).max(1);
    let mut acc: Option<Vec<S>> = None;
    for c in 0..chunks(rows) {
        let (r0, r1) = (c * sr, ((c + 1) * sr).min(rows));
        let bands = map_tasks(nb, par, |b| {
            let (i0, i1) = (b * TILE, ((b + 1) * TILE).min(p));
            let mut out = vec![S::zero(); (i1 - i0) * q];
            if i1 > i0 {
                // op(A) (i, k) = conj(x[(r0 + k) p + i0 + i]): the transpose view of the chunk's columns i0..i1
                gemm(
                    i1 - i0,
                    r1 - r0,
                    q,
                    1.0,
                    x,
                    Lay {
                        off: r0 * p + i0,
                        rs: 1,
                        cs: p,
                    },
                    Conj::Yes,
                    v,
                    Lay::rm(r0 * q, q),
                    0.0,
                    &mut out,
                    Lay::rm(0, q),
                );
            }
            out
        });
        let part: Vec<S> = bands.into_iter().flatten().collect();
        match acc.as_mut() {
            None => acc = Some(part),
            Some(a) => a.iter_mut().zip(&part).for_each(|(a, b)| *a += *b),
        }
    }
    acc.unwrap_or_else(|| vec![S::zero(); p * q])
}

/// `out <- sign * A W` (`beta0`) or `out <- out + sign * A W`: `a` is `rows x p`, `w` `p x q` (row-major), `out`
/// `rows x q`; `sign` is `1` or `-1`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn mul_into<S: Scalar>(
    out: &mut [S],
    a: &[S],
    rows: usize,
    p: usize,
    w: &[S],
    q: usize,
    sign: f64,
    beta0: bool,
    par: bool,
) {
    let beta = if beta0 { 0.0 } else { 1.0 };
    let body = |(i, o): (usize, &mut [S])| {
        let nr = o.len() / q.max(1);
        gemm(
            nr,
            p,
            q,
            sign,
            a,
            Lay::rm(i * PANEL * p, p),
            Conj::No,
            w,
            Lay::rm(0, q),
            beta,
            o,
            Lay::rm(0, q),
        );
    };
    if q == 0 || rows == 0 {
        return;
    }
    if use_par(par) {
        #[cfg(feature = "rayon")]
        {
            out[..rows * q]
                .par_chunks_mut(PANEL * q)
                .enumerate()
                .for_each(body);
            return;
        }
    }
    out[..rows * q]
        .chunks_mut(PANEL * q)
        .enumerate()
        .for_each(body);
}

/// `x <- x W` in place by row panels (`x` `rows x p`, `w` `p x p`): each panel is copied to a `PANEL x p` scratch and
/// multiplied back.
pub(crate) fn mul_inplace<S: Scalar>(x: &mut [S], rows: usize, p: usize, w: &[S], par: bool) {
    if rows == 0 || p == 0 {
        return;
    }
    let body = |o: &mut [S]| {
        let nr = o.len() / p;
        let tmp = o.to_vec();
        gemm(
            nr,
            p,
            p,
            1.0,
            &tmp,
            Lay::rm(0, p),
            Conj::No,
            w,
            Lay::rm(0, p),
            0.0,
            o,
            Lay::rm(0, p),
        );
    };
    if use_par(par) {
        #[cfg(feature = "rayon")]
        {
            x[..rows * p].par_chunks_mut(PANEL * p).for_each(body);
            return;
        }
    }
    x[..rows * p].chunks_mut(PANEL * p).for_each(body);
}

/// `out <- (a + t b) W` by row panels (`a`, `b` `rows x p`, `w` `p x q`, `out` `rows x q`): the curve point.
#[allow(clippy::too_many_arguments)]
pub(crate) fn combine_mul<S: Scalar>(
    out: &mut [S],
    a: &[S],
    b: &[S],
    t: f64,
    rows: usize,
    p: usize,
    w: &[S],
    q: usize,
    par: bool,
) {
    if rows == 0 || q == 0 {
        return;
    }
    let body = |(i, o): (usize, &mut [S])| {
        let nr = o.len() / q;
        let (s, e) = (i * PANEL * p, (i * PANEL + nr) * p);
        let tmp: Vec<S> = a[s..e]
            .iter()
            .zip(&b[s..e])
            .map(|(&x, &y)| x + y.mul_real(t))
            .collect();
        gemm(
            nr,
            p,
            q,
            1.0,
            &tmp,
            Lay::rm(0, p),
            Conj::No,
            w,
            Lay::rm(0, q),
            0.0,
            o,
            Lay::rm(0, q),
        );
    };
    if use_par(par) {
        #[cfg(feature = "rayon")]
        {
            out[..rows * q]
                .par_chunks_mut(PANEL * q)
                .enumerate()
                .for_each(body);
            return;
        }
    }
    out[..rows * q]
        .chunks_mut(PANEL * q)
        .enumerate()
        .for_each(body);
}

/// Element-wise `y[i] <- f(i, y[i])` in fixed tasks.
fn ew<S: Scalar>(y: &mut [S], par: bool, f: impl Fn(usize, S) -> S + Sync + Send) {
    let body = |(c, o): (usize, &mut [S])| {
        for (k, v) in o.iter_mut().enumerate() {
            *v = f(c * EW + k, *v);
        }
    };
    if use_par(par) && y.len() > EW {
        #[cfg(feature = "rayon")]
        {
            y.par_chunks_mut(EW).enumerate().for_each(body);
            return;
        }
    }
    y.chunks_mut(EW).enumerate().for_each(body);
}

/// `y <- r y`.
pub(crate) fn scale<S: Scalar>(y: &mut [S], r: f64, par: bool) {
    ew(y, par, |_, v| v.mul_real(r));
}

/// `y <- a - y` element-wise (`a` the minuend).
pub(crate) fn rsub<S: Scalar, E: Elems<S> + ?Sized>(y: &mut [S], a: &E, par: bool) {
    ew(y, par, |i, v| a.at(i) - v);
}

/// `y <- a - b`.
pub(crate) fn sub_into<S: Scalar>(y: &mut [S], a: &[S], b: &[S], par: bool) {
    ew(y, par, |i, _| a[i] - b[i]);
}

/// `y <- x` (any element source).
pub(crate) fn copy_from<S: Scalar, E: Elems<S> + ?Sized>(y: &mut [S], x: &E, par: bool) {
    ew(y, par, |i, _| x.at(i));
}

/// Per [`SLOT_ROWS`] chunk of a `rows x p` piece: `sum Re(conj(a) b)` in storage order.
pub(crate) fn dot_slots<S: Scalar, A: Elems<S> + ?Sized, B: Elems<S> + ?Sized>(
    a: &A,
    b: &B,
    rows: usize,
    p: usize,
    par: bool,
) -> Vec<f64> {
    let sr = SLOT_ROWS as usize;
    map_tasks(chunks(rows), par, |c| {
        let (e0, e1) = (c * sr * p, ((c + 1) * sr).min(rows) * p);
        let mut s = 0.0;
        for i in e0..e1 {
            s += rdot(a.at(i), b.at(i));
        }
        s
    })
}

/// The fused two-loop pass over a piece: `q <- q + alpha u` (if `upd`), then per chunk `sum Re(conj(w) q)` of the
/// updated `q` (if `dot`; else zeros). Bitwise the same as the update followed by [`dot_slots`].
pub(crate) fn fused<S: Scalar, U: Elems<S> + ?Sized, W: Elems<S> + ?Sized>(
    q: &mut [S],
    rows: usize,
    p: usize,
    upd: Option<(f64, &U)>,
    dot: Option<&W>,
    par: bool,
) -> Vec<f64> {
    let sr = SLOT_ROWS as usize;
    let body = |(c, o): (usize, &mut [S])| {
        let e0 = c * sr * p;
        let mut s = 0.0;
        for (k, v) in o.iter_mut().enumerate() {
            if let Some((alpha, u)) = upd {
                *v += u.at(e0 + k).mul_real(alpha);
            }
            if let Some(w) = dot {
                s += rdot(w.at(e0 + k), *v);
            }
        }
        s
    };
    let len = rows * p;
    if len == 0 {
        return vec![0.0];
    }
    if use_par(par) {
        #[cfg(feature = "rayon")]
        {
            return q[..len]
                .par_chunks_mut(sr * p)
                .enumerate()
                .map(body)
                .collect();
        }
    }
    q[..len].chunks_mut(sr * p).enumerate().map(body).collect()
}

// ------------------------------------------------------------------------------------------------ small dense

/// The upper Cholesky factor `T` (positive real diagonal, `T^H T = A`) of a Hermitian positive definite `p x p`
/// matrix (row-major; read from the upper triangle). Unblocked, sequential, fixed order.
pub(crate) fn cholesky<S: Scalar>(a: &Mat<S>) -> Result<Mat<S>, DenseError> {
    let p = a.rows();
    let mut t = Mat::<S>::zeros(p, p);
    let ts = t.as_mut_slice();
    let av = a.as_slice();
    for j in 0..p {
        let mut d = av[j * p + j].re();
        for k in 0..j {
            d -= ts[k * p + j].abs2();
        }
        if !(d.is_finite() && d > 0.0) {
            return Err(DenseError::InvalidInput(
                "Cholesky: matrix not positive definite",
            ));
        }
        let tjj = d.sqrt();
        ts[j * p + j] = S::from_real(tjj);
        let inv = 1.0 / tjj;
        for i in j + 1..p {
            let mut s = av[j * p + i];
            for k in 0..j {
                s -= ts[k * p + j].conj() * ts[k * p + i];
            }
            ts[j * p + i] = s.mul_real(inv);
        }
    }
    Ok(t)
}

/// The inverse of an upper-triangular `p x p` matrix with nonzero diagonal (upper triangular, row-major).
pub(crate) fn upper_inverse<S: Scalar>(t: &Mat<S>) -> Mat<S> {
    let p = t.rows();
    let tv = t.as_slice();
    let mut x = Mat::<S>::zeros(p, p);
    let xs = x.as_mut_slice();
    for j in (0..p).rev() {
        xs[j * p + j] = S::one() / tv[j * p + j];
        for i in (0..j).rev() {
            let mut s = S::zero();
            for k in i + 1..=j {
                s += tv[i * p + k] * xs[k * p + j];
            }
            xs[i * p + j] = -(s / tv[i * p + i]);
        }
    }
    x
}

/// `(H + H^H) / 2` of a `p x p` row-major matrix.
pub(crate) fn sym<S: Scalar>(h: &[S], p: usize) -> Vec<S> {
    let mut o = vec![S::zero(); p * p];
    for i in 0..p {
        for j in 0..p {
            o[i * p + j] = (h[i * p + j] + h[j * p + i].conj()).mul_real(0.5);
        }
    }
    o
}

/// `max |H - I|` over the entries of a `p x p` row-major matrix.
pub(crate) fn defect_from_identity<S: Scalar>(h: &[S], p: usize) -> f64 {
    let mut m = 0.0f64;
    for i in 0..p {
        for j in 0..p {
            let v = if i == j {
                h[i * p + j] - S::one()
            } else {
                h[i * p + j]
            };
            let a = v.abs();
            if a.is_nan() {
                return f64::NAN;
            }
            m = m.max(a);
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c64;

    fn rnd<S: Scalar>(n: usize, seed: u64) -> Vec<S> {
        (0..n)
            .map(|i| {
                S::from_parts(
                    crate::seed::uniform(seed, 0, i as u64) - 0.5,
                    crate::seed::uniform(seed, 1, i as u64) - 0.5,
                )
            })
            .collect()
    }

    fn naive_gram<S: Scalar>(x: &[S], v: &[S], rows: usize, p: usize, q: usize) -> Vec<S> {
        let mut g = vec![S::zero(); p * q];
        for r in 0..rows {
            for i in 0..p {
                for j in 0..q {
                    g[i * q + j] += x[r * p + i].conj() * v[r * q + j];
                }
            }
        }
        g
    }

    fn gram_case<S: Scalar>() {
        let (rows, p, q) = (300, 7, 5);
        let (x, v) = (rnd::<S>(rows * p, 1), rnd::<S>(rows * q, 2));
        let g = gram(&x, &v, rows, p, q, false);
        let r = naive_gram(&x, &v, rows, p, q);
        for (a, b) in g.iter().zip(&r) {
            assert!((*a - *b).abs() < 1e-12);
        }
        // every output row is independent of the band it is in: a Gram of a column subset gives the same bits
        let xs: Vec<S> = (0..rows)
            .flat_map(|r| x[r * p + 2..r * p + 5].to_vec())
            .collect();
        let gs = gram(&xs, &v, rows, 3, q, false);
        for i in 0..3 {
            for j in 0..q {
                assert!(gs[i * q + j].bits_eq(g[(i + 2) * q + j]));
            }
        }
    }

    #[test]
    fn gram_f64_c64() {
        gram_case::<f64>();
        gram_case::<c64>();
    }

    /// Each output row of `A W` has the same bits whatever the row count, panel or GEMM tile it falls in (full or
    /// edge tiles of the microkernel), and the Gram of a multi-chunk piece is the chunk sums added in chunk order.
    fn tile_case<S: Scalar>() {
        let (p, q) = (11, 9);
        let rows = 3 * PANEL + 17;
        let a = rnd::<S>(rows * p, 4);
        let w = rnd::<S>(p * q, 5);
        let mut full = vec![S::zero(); rows * q];
        mul_into(&mut full, &a, rows, p, &w, q, 1.0, true, false);
        for (r0, nr) in [(0, 1), (5, 3), (PANEL - 2, 7), (2 * PANEL + 1, PANEL + 16)] {
            let mut o = vec![S::zero(); nr * q];
            mul_into(
                &mut o,
                &a[r0 * p..(r0 + nr) * p],
                nr,
                p,
                &w,
                q,
                1.0,
                true,
                false,
            );
            assert!(
                o.iter()
                    .zip(&full[r0 * q..(r0 + nr) * q])
                    .all(|(x, y)| x.bits_eq(*y)),
                "rows {r0}+{nr}"
            );
        }
        // a column subset of W (another tile split of n) gives the same bits
        let ws: Vec<S> = (0..p)
            .flat_map(|k| w[k * q + 3..k * q + 8].to_vec())
            .collect();
        let mut o = vec![S::zero(); rows * 5];
        mul_into(&mut o, &a, rows, p, &ws, 5, 1.0, true, false);
        for r in 0..rows {
            for j in 0..5 {
                assert!(o[r * 5 + j].bits_eq(full[r * q + 3 + j]));
            }
        }
        // two SLOT_ROWS chunks
        let sr = SLOT_ROWS as usize;
        let rows = sr + 300;
        let (x, v) = (rnd::<S>(rows * 2, 6), rnd::<S>(rows * 3, 7));
        let g = gram(&x, &v, rows, 2, 3, false);
        let g0 = gram(&x[..sr * 2], &v[..sr * 3], sr, 2, 3, false);
        let g1 = gram(&x[sr * 2..], &v[sr * 3..], 300, 2, 3, false);
        assert!(
            g.iter()
                .zip(g0.iter().zip(&g1))
                .all(|(a, (b, c))| a.bits_eq(*b + *c))
        );
    }

    #[test]
    fn bits_independent_of_tiles_and_chunks() {
        tile_case::<f64>();
        tile_case::<c64>();
    }

    #[test]
    fn cholesky_inverse() {
        let p = 6;
        let x = rnd::<c64>(20 * p, 3);
        let g = Mat::from_row_major(p, p, naive_gram(&x, &x, 20, p, p)).unwrap();
        let t = cholesky(&g).unwrap();
        let ti = upper_inverse(&t);
        for i in 0..p {
            for j in 0..p {
                let mut s = c64::new(0.0, 0.0);
                let mut e = c64::new(0.0, 0.0);
                for k in 0..p {
                    s += t.get(k, i).conj() * t.get(k, j);
                    e += t.get(i, k) * ti.get(k, j);
                }
                assert!((s - g.get(i, j)).norm() < 1e-12);
                let id = if i == j { 1.0 } else { 0.0 };
                assert!((e - c64::new(id, 0.0)).norm() < 1e-12);
            }
        }
        assert!(
            cholesky(&Mat::<f64>::from_row_major(2, 2, vec![1.0, 2.0, 2.0, 1.0]).unwrap()).is_err()
        );
    }
}
