//! GEMM (crate-private): a safe, bounds-checked wrapper of the `matrixmultiply` microkernel, the one GEMM engine of
//! the crate and the only `unsafe` of `dense`.
//!
//! # Determinism (what the callers rely on)
//!
//! `matrixmultiply` 0.3.11 (pinned) without its `threading` feature runs single-threaded per call. Its blocking
//! constants (`kc = 256`, `mc = 64`, `nc = 1024` for f64) are compile-time constants, independent of the shapes. The
//! k dimension is cut into `kc` chunks; chunk 0 is written with the caller's `beta`, the later ones are added with
//! `beta = 1`. Edge tiles run the same microkernel into a buffer and are copied with `c = beta c + buf`. With
//! `alpha` in `{1, -1}` and `beta` in `{0, 1}` the full-tile path (`fma(alpha, ab, beta c)`) and the edge path
//! (`beta c + alpha ab`) give the same bits, so every element of `C` depends only on its row of `A`, its column of
//! `B`, `k`, the kernel selected for the machine (AVX2/FMA on x86-64 here, no AVX-512) and the sign of `alpha`: not
//! on the tile it falls in, the call's `m` and `n`, or the thread that runs it. The wrapper therefore accepts only
//! those `alpha` and `beta` values, and [`gemm_par`] (row bands on the rayon pool) gives the same bits as [`gemm`].
//!
//! Complex products are four real products of the split real and imaginary parts (strided views of the `c64` words),
//! in a fixed order, so `conj(A) B` needs no conjugated copy. (`matrixmultiply`'s own `zgemm` has no conjugation
//! option and is not used.)

#![allow(unsafe_code)]
// A shared engine: its callers (optim, the eigensolvers) land in separate commits.
#![allow(dead_code)]

use crate::scalar::Scalar;

/// The kernel identifier (for checkpoint identities and results metadata): results are bitwise only on the same kernel.
pub(crate) const KERNEL_ID: &str = "matrixmultiply-0.3.11-noavx512";

/// A strided matrix operand: element `(i, j)` at `off + i * rs + j * cs` (in elements of the slice).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Lay {
    pub off: usize,
    pub rs: usize,
    pub cs: usize,
}

impl Lay {
    /// Row-major `rows x cols` with row stride `ld`, from element `off`.
    pub(crate) const fn rm(off: usize, ld: usize) -> Self {
        Self { off, rs: ld, cs: 1 }
    }
    /// The transpose view of row-major storage with row stride `ld` (element `(i, j)` is stored `(j, i)`).
    pub(crate) const fn tr(off: usize, ld: usize) -> Self {
        Self { off, rs: 1, cs: ld }
    }
    /// Highest element index touched by a `rows x cols` operand, or `None` for an empty one.
    fn last(&self, rows: usize, cols: usize) -> Option<usize> {
        if rows == 0 || cols == 0 {
            return None;
        }
        Some(self.off + (rows - 1) * self.rs + (cols - 1) * self.cs)
    }
}

/// Whether the output layout maps distinct `(i, j)` of an `m x n` matrix to distinct elements.
fn no_alias(l: &Lay, m: usize, n: usize) -> bool {
    if m <= 1 && n <= 1 {
        return true;
    }
    if m <= 1 {
        return l.cs >= 1;
    }
    if n <= 1 {
        return l.rs >= 1;
    }
    // rows of n elements spaced cs that do not overlap the next row, or the transpose
    (l.cs >= 1 && l.rs >= l.cs * n) || (l.rs >= 1 && l.cs >= l.rs * m)
}

/// `C <- alpha A B + beta C` in f64, `A` `m x k`, `B` `k x n`, `C` `m x n`. `alpha` must be `1` or `-1` and `beta`
/// `0` or `1` (the determinism contract above); every operand must lie inside its slice. Panics otherwise: callers
/// pass shapes they computed (a logic error, not a user input).
#[allow(clippy::too_many_arguments)]
#[allow(clippy::panic)]
pub(crate) fn dgemm(
    m: usize,
    k: usize,
    n: usize,
    alpha: f64,
    a: &[f64],
    la: Lay,
    b: &[f64],
    lb: Lay,
    beta: f64,
    c: &mut [f64],
    lc: Lay,
) {
    if !(alpha == 1.0 || alpha == -1.0) || !(beta == 0.0 || beta == 1.0) {
        panic!("gemm: alpha must be +-1 and beta 0 or 1");
    }
    if m == 0 || n == 0 {
        return;
    }
    let okc = lc.last(m, n).is_some_and(|e| e < c.len()) && no_alias(&lc, m, n);
    let oka = k == 0 || la.last(m, k).is_some_and(|e| e < a.len());
    let okb = k == 0 || lb.last(k, n).is_some_and(|e| e < b.len());
    if !(okc && oka && okb) {
        panic!("gemm: operand outside its slice or aliasing output");
    }
    if k == 0 {
        if beta == 0.0 {
            for i in 0..m {
                for j in 0..n {
                    c[lc.off + i * lc.rs + j * lc.cs] = 0.0;
                }
            }
        }
        return;
    }
    let to_i = |x: usize| x as isize;
    // SAFETY: every element the call touches lies inside its slice (checked above: the largest index of each operand
    // is below the slice length, and the strides are non-negative, so every index is); `c` is a unique borrow and
    // its layout maps distinct (i, j) to distinct elements; `a` and `b` are shared borrows that cannot alias `c`.
    // With beta = 0 matrixmultiply does not read `c`.
    unsafe {
        matrixmultiply::dgemm(
            m,
            k,
            n,
            alpha,
            a.as_ptr().add(la.off),
            to_i(la.rs),
            to_i(la.cs),
            b.as_ptr().add(lb.off),
            to_i(lb.rs),
            to_i(lb.cs),
            beta,
            c.as_mut_ptr().add(lc.off),
            to_i(lc.rs),
            to_i(lc.cs),
        );
    }
}

/// A view of a scalar slice as f64 words (the identity for `f64`; re, im interleaved for `c64`).
pub(crate) fn as_words<S: Scalar>(x: &[S]) -> &[f64] {
    // SAFETY: `Scalar` is sealed to f64 (one word) and c64 = num_complex::Complex<f64>, which is #[repr(C)]
    // { re: f64, im: f64 }; both have align 8 and size 8 * WORDS with no padding, so the slice reinterprets as
    // WORDS * len f64 with the same lifetime.
    unsafe { std::slice::from_raw_parts(x.as_ptr().cast::<f64>(), S::WORDS * x.len()) }
}

/// A mutable view of a scalar slice as f64 words.
pub(crate) fn as_words_mut<S: Scalar>(x: &mut [S]) -> &mut [f64] {
    // SAFETY: as `as_words`; the unique borrow is moved into the returned slice.
    unsafe { std::slice::from_raw_parts_mut(x.as_mut_ptr().cast::<f64>(), S::WORDS * x.len()) }
}

/// Whether `op(A)` is conjugated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Conj {
    No,
    Yes,
}

/// `C <- alpha op(A) B + beta C` over the scalar type (layouts in elements of `S`). For `c64`: four real products of
/// the split parts, in the order `Re += Ar Br; Re -/+= Ai Bi; Im += Ar Bi; Im +/-= Ai Br` (the sign by `conj`), each
/// chunked identically, so the bits obey the same contract as [`dgemm`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn gemm<S: Scalar>(
    m: usize,
    k: usize,
    n: usize,
    alpha: f64,
    a: &[S],
    la: Lay,
    conj: Conj,
    b: &[S],
    lb: Lay,
    beta: f64,
    c: &mut [S],
    lc: Lay,
) {
    if S::IS_REAL {
        let (aw, bw, cw) = (as_words(a), as_words(b), as_words_mut(c));
        dgemm(m, k, n, alpha, aw, la, bw, lb, beta, cw, lc);
        return;
    }
    let (aw, bw, cw) = (as_words(a), as_words(b), as_words_mut(c));
    let w2 = |l: Lay, part: usize| Lay {
        off: 2 * l.off + part,
        rs: 2 * l.rs,
        cs: 2 * l.cs,
    };
    let (ar, ai, br, bi, cr, ci) = (
        w2(la, 0),
        w2(la, 1),
        w2(lb, 0),
        w2(lb, 1),
        w2(lc, 0),
        w2(lc, 1),
    );
    let s = if conj == Conj::Yes { 1.0 } else { -1.0 };
    // Re
    dgemm(m, k, n, alpha, aw, ar, bw, br, beta, cw, cr);
    dgemm(m, k, n, alpha * s, aw, ai, bw, bi, 1.0, cw, cr);
    // Im
    dgemm(m, k, n, alpha, aw, ar, bw, bi, beta, cw, ci);
    dgemm(m, k, n, -alpha * s, aw, ai, bw, br, 1.0, cw, ci);
}

/// Rows of `C` per rayon task in [`gemm_par`].
pub(crate) const PAR_ROWS: usize = 64;

/// [`gemm`] with the rows of `C` cut into bands of [`PAR_ROWS`] on the caller's rayon pool when `par` (feature
/// `rayon`; otherwise and for a `C` that is not row-major with unit column stride, it is [`gemm`]). The bits are
/// those of [`gemm`] whatever the thread count (see the module notes). `par` is off unless a caller opts in.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gemm_par<S: Scalar>(
    m: usize,
    k: usize,
    n: usize,
    alpha: f64,
    a: &[S],
    la: Lay,
    conj: Conj,
    b: &[S],
    lb: Lay,
    beta: f64,
    c: &mut [S],
    lc: Lay,
    par: bool,
) {
    #[cfg(feature = "rayon")]
    if par && m > PAR_ROWS && n > 0 && lc.cs == 1 && lc.rs >= n && lc.off <= c.len() {
        use rayon::prelude::*;
        c[lc.off..]
            .par_chunks_mut(PAR_ROWS * lc.rs)
            .enumerate()
            .for_each(|(i, cb)| {
                let r0 = i * PAR_ROWS;
                if r0 >= m {
                    return;
                }
                let nr = PAR_ROWS.min(m - r0);
                let la_b = Lay {
                    off: la.off + r0 * la.rs,
                    ..la
                };
                gemm(
                    nr,
                    k,
                    n,
                    alpha,
                    a,
                    la_b,
                    conj,
                    b,
                    lb,
                    beta,
                    cb,
                    Lay { off: 0, ..lc },
                );
            });
        return;
    }
    let _ = par;
    gemm(m, k, n, alpha, a, la, conj, b, lb, beta, c, lc);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c64;

    #[test]
    fn complex_split_matches_naive() {
        let (m, k, n) = (3, 5, 2);
        let a: Vec<c64> = (0..m * k)
            .map(|i| c64::new(i as f64 * 0.5 - 1.0, 0.25 * i as f64))
            .collect();
        let b: Vec<c64> = (0..k * n)
            .map(|i| c64::new(1.0 - 0.3 * i as f64, 0.1 * i as f64 - 0.2))
            .collect();
        for conj in [Conj::No, Conj::Yes] {
            let mut c = vec![c64::new(0.0, 0.0); m * n];
            // op(A) = A (m x k row-major) or conj(A)
            gemm(
                m,
                k,
                n,
                1.0,
                &a,
                Lay::rm(0, k),
                conj,
                &b,
                Lay::rm(0, n),
                0.0,
                &mut c,
                Lay::rm(0, n),
            );
            for i in 0..m {
                for j in 0..n {
                    let mut s = c64::new(0.0, 0.0);
                    for l in 0..k {
                        let x = if conj == Conj::Yes {
                            a[i * k + l].conj()
                        } else {
                            a[i * k + l]
                        };
                        s += x * b[l * n + j];
                    }
                    assert!((s - c[i * n + j]).norm() < 1e-13);
                }
            }
        }
    }

    #[test]
    fn par_bands_same_bits() {
        let (m, k, n) = (3 * PAR_ROWS + 5, 300, 7);
        let a: Vec<c64> = (0..m * k)
            .map(|i| c64::new(((i * 37) % 101) as f64 / 7.0 - 7.0, ((i * 11) % 13) as f64))
            .collect();
        let b: Vec<c64> = (0..k * n)
            .map(|i| c64::new(1.0 / (1 + i % 17) as f64, -0.5 + (i % 5) as f64))
            .collect();
        let mut c0 = vec![c64::new(0.0, 0.0); m * n];
        gemm(
            m,
            k,
            n,
            1.0,
            &a,
            Lay::rm(0, k),
            Conj::No,
            &b,
            Lay::rm(0, n),
            0.0,
            &mut c0,
            Lay::rm(0, n),
        );
        for par in [false, true] {
            let mut c1 = vec![c64::new(0.0, 0.0); m * n];
            gemm_par(
                m,
                k,
                n,
                1.0,
                &a,
                Lay::rm(0, k),
                Conj::No,
                &b,
                Lay::rm(0, n),
                0.0,
                &mut c1,
                Lay::rm(0, n),
                par,
            );
            assert!(
                c0.iter()
                    .zip(&c1)
                    .all(|(x, y)| x.re.to_bits() == y.re.to_bits()
                        && x.im.to_bits() == y.im.to_bits())
            );
        }
        // a row subset of A gives the same rows of C (tile independence)
        let mut c2 = vec![c64::new(0.0, 0.0); 9 * n];
        gemm(
            9,
            k,
            n,
            1.0,
            &a,
            Lay::rm(70 * k, k),
            Conj::No,
            &b,
            Lay::rm(0, n),
            0.0,
            &mut c2,
            Lay::rm(0, n),
        );
        assert!(
            c2.iter()
                .zip(&c0[70 * n..79 * n])
                .all(|(x, y)| x.re.to_bits() == y.re.to_bits() && x.im.to_bits() == y.im.to_bits())
        );
    }

    #[test]
    #[should_panic]
    fn rejects_other_alpha() {
        let a = [1.0];
        let mut c = [0.0];
        dgemm(
            1,
            1,
            1,
            2.0,
            &a,
            Lay::rm(0, 1),
            &a,
            Lay::rm(0, 1),
            0.0,
            &mut c,
            Lay::rm(0, 1),
        );
    }
}
