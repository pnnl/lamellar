//! AVX2 (and AVX2+FMA) forms of the fixed-lane-order chunk sums of `kernels::lanes` (feature `simd-kernels`,
//! x86-64 only). They compute exactly the sums of the safe model there, lane for lane, so their bits equal the model's;
//! the kernel tests check that. The only `unsafe` code of the crate's kernels: unaligned loads from the two input
//! slices, and calls of `#[target_feature]` functions after runtime detection.

#![allow(unsafe_code)]
// the arithmetic intrinsics are safe inside `#[target_feature]` functions on recent toolchains and `unsafe` on older
// ones: their blocks may be redundant
#![allow(unused_unsafe)]

use crate::kernels::lanes::{p16_tail, pq8_tail};
use crate::scalar::Scalar;
use std::arch::x86_64::{
    _mm256_add_pd, _mm256_fmadd_pd, _mm256_loadu_pd, _mm256_mul_pd, _mm256_permute_pd,
    _mm256_setzero_pd, _mm256_storeu_pd,
};

/// `S` (`f64` or `c64`, the only `Scalar` types: the trait is sealed) as `S::WORDS` contiguous `f64` words.
fn words_ok<S: Scalar>() -> bool {
    std::mem::size_of::<S>() == 8 * S::WORDS
        && std::mem::align_of::<S>() == std::mem::align_of::<f64>()
}

/// `acc + a b` (`fma` false) or one fused multiply-add (`fma` true), in a function with the matching target features.
macro_rules! madd {
    (false, $a:expr, $b:expr, $acc:expr) => {
        // SAFETY: used only in functions with the AVX2 target feature (safe intrinsics there in recent toolchains)
        unsafe { _mm256_add_pd($acc, _mm256_mul_pd($a, $b)) }
    };
    (true, $a:expr, $b:expr, $acc:expr) => {
        // SAFETY: used only in functions with the AVX2 and FMA target features
        unsafe { _mm256_fmadd_pd($a, $b, $acc) }
    };
}

/// `p[l] += x[w] y[w]` over 16-word blocks (four registers of four lanes), then the model's tail.
macro_rules! p16_fn {
    ($name:ident, $feat:literal, $fma:tt) => {
        #[target_feature(enable = $feat)]
        fn $name<S: Scalar>(x: &[S], y: &[S]) -> [f64; 16] {
            let n = x.len();
            let y = &y[..n];
            let per = 16 / S::WORDS;
            let blocks = n / per;
            let (xp, yp) = (x.as_ptr() as *const f64, y.as_ptr() as *const f64);
            // SAFETY: AVX is enabled in this function
            let mut acc = [unsafe { _mm256_setzero_pd() }; 4];
            for b in 0..blocks {
                for (r, a) in acc.iter_mut().enumerate() {
                    let o = 16 * b + 4 * r;
                    // SAFETY: `S` is `S::WORDS` contiguous f64 words (`words_ok`, asserted by the dispatcher), so `x`
                    // and `y` hold `n S::WORDS` words each, and `o + 4 <= 16 blocks <= n S::WORDS`; `loadu` needs no
                    // alignment.
                    let (u, v) =
                        unsafe { (_mm256_loadu_pd(xp.add(o)), _mm256_loadu_pd(yp.add(o))) };
                    *a = madd!($fma, u, v, *a);
                }
            }
            let mut p = [0.0f64; 16];
            for (k, v) in acc.iter().enumerate() {
                // SAFETY: `p[4k..4k + 4]` is in bounds (k < 4); `storeu` needs no alignment.
                unsafe { _mm256_storeu_pd(p.as_mut_ptr().add(4 * k), *v) };
            }
            p16_tail::<S, $fma>(&mut p, &x[blocks * per..], &y[blocks * per..]);
            p
        }
    };
}

/// `p[l] += x[w] y[w]`, `q[l] += x[w] y[w ^ 1]` over 8-word blocks (four `c64`, two registers each), then the
/// model's tail.
macro_rules! pq8_fn {
    ($name:ident, $feat:literal, $fma:tt) => {
        #[target_feature(enable = $feat)]
        #[allow(clippy::needless_range_loop)]
        fn $name<S: Scalar>(x: &[S], y: &[S]) -> ([f64; 8], [f64; 8]) {
            let n = x.len();
            let y = &y[..n];
            let blocks = n / 4;
            let (xp, yp) = (x.as_ptr() as *const f64, y.as_ptr() as *const f64);
            // SAFETY: AVX is enabled in this function
            let z = unsafe { _mm256_setzero_pd() };
            let (mut p, mut q) = ([z; 2], [z; 2]);
            for b in 0..blocks {
                for r in 0..2 {
                    let o = 8 * b + 4 * r;
                    // SAFETY: as in `p16_fn`, with `S` = `c64` (2 words, asserted): `o + 4 <= 8 blocks <= 2 n`.
                    let (u, v) =
                        unsafe { (_mm256_loadu_pd(xp.add(o)), _mm256_loadu_pd(yp.add(o))) };
                    // 0b0101 swaps the two words of each element: (v1, v0, v3, v2)
                    // SAFETY: AVX is enabled in this function
                    let vs = unsafe { _mm256_permute_pd::<0b0101>(v) };
                    p[r] = madd!($fma, u, v, p[r]);
                    q[r] = madd!($fma, u, vs, q[r]);
                }
            }
            let (mut p8, mut q8) = ([0.0f64; 8], [0.0f64; 8]);
            for r in 0..2 {
                // SAFETY: `p8[4r..4r + 4]`, `q8[4r..4r + 4]` are in bounds (r < 2); `storeu` needs no alignment.
                unsafe {
                    _mm256_storeu_pd(p8.as_mut_ptr().add(4 * r), p[r]);
                    _mm256_storeu_pd(q8.as_mut_ptr().add(4 * r), q[r]);
                }
            }
            pq8_tail::<S, $fma>(&mut p8, &mut q8, &x[blocks * 4..], &y[blocks * 4..]);
            (p8, q8)
        }
    };
}

p16_fn!(p16_avx2, "avx2", false);
p16_fn!(p16_fma, "avx2,fma", true);
pq8_fn!(pq8_avx2, "avx2", false);
pq8_fn!(pq8_fma, "avx2,fma", true);

/// `p16` with the AVX2 code; the caller has detected AVX2 (and FMA when `fma`).
pub(crate) fn p16<S: Scalar>(x: &[S], y: &[S], fma: bool) -> [f64; 16] {
    assert!(words_ok::<S>() && y.len() >= x.len());
    debug_assert!(crate::kernels::lanes::accel_available(fma));
    // SAFETY: the CPU has AVX2 (and FMA when `fma`): `Sel::accel` is only set after `is_x86_feature_detected!`.
    unsafe { if fma { p16_fma(x, y) } else { p16_avx2(x, y) } }
}

/// `pq8` with the AVX2 code (`S` = `c64`); the caller has detected AVX2 (and FMA when `fma`).
pub(crate) fn pq8<S: Scalar>(x: &[S], y: &[S], fma: bool) -> ([f64; 8], [f64; 8]) {
    assert!(words_ok::<S>() && S::WORDS == 2 && y.len() >= x.len());
    debug_assert!(crate::kernels::lanes::accel_available(fma));
    // SAFETY: as in `p16`.
    unsafe { if fma { pq8_fma(x, y) } else { pq8_avx2(x, y) } }
}
