//! Differential tests: the kernels of this module against the kernels before the blocked rewrite
//! ([`super::reference`]), bit for bit, over lengths around the chunk and chunk-group boundaries, every block remainder
//! of the multi-vector kernels, signed zeros, infinities, subnormals and NaNs, with and without `par`.

use super::reference as old;
use super::{CB, Host, JB, Kernels};
use crate::scalar::Scalar;
use crate::{VCHUNK, c64};

/// A deterministic generator (splitmix64).
struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// A value spread over many binades (so that the order of a sum changes its bits), with now and then a special
    /// value when `special`.
    fn f(&mut self, special: bool) -> f64 {
        let r = self.next();
        if special && r.is_multiple_of(97) {
            return [
                0.0,
                -0.0,
                f64::INFINITY,
                f64::NEG_INFINITY,
                5e-324,
                -2.2e-308,
                f64::NAN,
            ][(r >> 8) as usize % 7];
        }
        let m = (r >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
        m * 2f64.powi(((r >> 3) % 40) as i32 - 20)
    }
}

fn cvec(g: &mut Gen, n: usize, special: bool) -> Vec<c64> {
    (0..n)
        .map(|_| c64::new(g.f(special), g.f(special)))
        .collect()
}

fn fvec(g: &mut Gen, n: usize, special: bool) -> Vec<f64> {
    (0..n).map(|_| g.f(special)).collect()
}

/// The bits of `x`, with every NaN mapped to one pattern: Rust leaves the sign and payload of a NaN result unspecified
/// (the compiler may commute operands), so only NaN-ness is part of the bits a kernel can promise.
fn cb(x: f64) -> u64 {
    if x.is_nan() {
        f64::NAN.to_bits()
    } else {
        x.to_bits()
    }
}

fn bits_f(a: &[f64]) -> Vec<u64> {
    a.iter().map(|&x| cb(x)).collect()
}

fn bits_c(a: &[c64]) -> Vec<(u64, u64)> {
    a.iter().map(|x| (cb(x.re), cb(x.im))).collect()
}

/// [`bits_f`] of the words of scalars.
fn bits_s<S: Scalar>(a: &[S]) -> Vec<u64> {
    let mut w = Vec::new();
    crate::scalar::push_words(a, &mut w);
    bits_f(&w)
}

/// Lengths around the chunk and chunk-group boundaries.
fn lengths() -> Vec<usize> {
    vec![
        0,
        1,
        2,
        3,
        7,
        100,
        VCHUNK - 1,
        VCHUNK,
        VCHUNK + 1,
        2 * VCHUNK + 3,
        CB * VCHUNK - 1,
        CB * VCHUNK,
        CB * VCHUNK + 1,
        (CB + 1) * VCHUNK + 17,
        (2 * CB + 1) * VCHUNK - 3,
    ]
}

/// Vector counts: every remainder of the [`JB`] blocking, and a few larger ones.
fn counts(n: usize) -> Vec<usize> {
    let mut k: Vec<usize> = (0..=2 * JB + 1).collect();
    k.extend([13, 17]);
    if n <= 3 * VCHUNK {
        k.push(64);
    }
    k
}

/// Every case of the krylov kernels (c64, interleaved dots) for one length, one vector count and one `par`.
fn krylov_case(g: &mut Gen, n: usize, k: usize, par: bool, special: bool) {
    let v: Vec<Vec<c64>> = (0..k).map(|_| cvec(g, n, special)).collect();
    let vr: Vec<&[c64]> = v.iter().map(|x| x.as_slice()).collect();
    let w = cvec(g, n, special);
    let ctx = format!("n={n} k={k} par={par} special={special}");
    let (a, b) = (
        old::local_dots(&vr, &w, par),
        super::local_dots(None, &vr, &w, par),
    );
    assert_eq!(bits_f(&a), bits_f(&b), "local_dots {ctx}");
    let (a2, b2) = (
        old::local_dots_norm(&vr, &w, par),
        super::local_dots_norm(None, &vr, &w, par),
    );
    assert_eq!(bits_f(&a2), bits_f(&b2), "local_dots_norm {ctx}");
    let (a3, b3) = (old::local_norm2(&w, par), super::local_norm2(None, &w, par));
    assert_eq!(cb(a3), cb(b3), "local_norm2 {ctx}");
    if let Some(v0) = v.first() {
        let (a4, b4) = (old::local_re_dot(v0, &w), super::local_re_dot(v0, &w));
        assert_eq!(cb(a4), cb(b4), "local_re_dot {ctx}");
        // unequal lengths: both stop at the shorter one
        let m = n / 2 + 1;
        let (a5, b5) = (
            old::local_re_dot(&v0[..m.min(n)], &w),
            super::local_re_dot(&v0[..m.min(n)], &w),
        );
        assert_eq!(cb(a5), cb(b5), "local_re_dot short {ctx}");
    }
    // the combination with the computed dots (a realistic h) and with an h shorter than v
    let mut h = a.clone();
    let mut w1 = w.clone();
    let mut w2 = w.clone();
    old::sub_comb(&vr, &h, &mut w1, par);
    super::sub_comb(&vr, &h, &mut w2, par);
    assert_eq!(bits_c(&w1), bits_c(&w2), "sub_comb {ctx}");
    if h.len() >= 2 {
        h.truncate(h.len() - 1);
        old::sub_comb(&vr, &h, &mut w1, par);
        super::sub_comb(&vr, &h, &mut w2, par);
        assert_eq!(bits_c(&w1), bits_c(&w2), "sub_comb short h {ctx}");
    }
    let s = 1.0 + g.f(false).abs();
    let (mut o1, mut o2) = (vec![c64::new(0.0, 0.0); n], vec![c64::new(0.0, 0.0); n]);
    old::div_into(&mut o1, &w, s, par);
    super::div_into(&mut o2, &w, s, par);
    assert_eq!(bits_c(&o1), bits_c(&o2), "div_into {ctx}");
    old::scale_div(&mut o1, s, par);
    super::scale_div(&mut o2, s, par);
    assert_eq!(bits_c(&o1), bits_c(&o2), "scale_div {ctx}");
    if k > 0 {
        let c = cvec(g, k, false);
        old::combine(&vr, &c, s, &mut o1, par);
        super::combine(&vr, &c, s, &mut o2, par);
        assert_eq!(bits_c(&o1), bits_c(&o2), "combine {ctx}");
    }
}

/// Every reduction and combination of [`Kernels`] for one scalar type.
fn generic_case<S: Scalar>(
    n: usize,
    k: usize,
    par: bool,
    mk: &mut dyn FnMut(usize) -> Vec<S>,
    ctx: &str,
) {
    let (r, h) = (old::RefHost, Host);
    let v: Vec<Vec<S>> = (0..k).map(|_| mk(n)).collect();
    let vr: Vec<&[S]> = v.iter().map(|x| x.as_slice()).collect();
    let (x, y) = (mk(n), mk(n));
    let ctx = format!("{ctx} n={n} k={k} par={par}");
    let eq = |a: &[S], b: &[S], what: &str| assert_eq!(bits_s(a), bits_s(b), "{what} {ctx}");
    eq(
        &[r.local_dot(&x, &y, par)],
        &[h.local_dot(&x, &y, par)],
        "local_dot",
    );
    eq(
        &[r.local_dotu(&x, &y, par)],
        &[h.local_dotu(&x, &y, par)],
        "local_dotu",
    );
    assert_eq!(
        cb(r.local_norm2(&x, par)),
        cb(h.local_norm2(&x, par)),
        "local_norm2 {ctx}"
    );
    let (mut d1, mut d2) = (vec![S::zero(); k + 1], vec![S::zero(); k + 1]);
    r.local_dots(&vr, &y, par, &mut d1);
    h.local_dots(&vr, &y, par, &mut d2);
    eq(&d1, &d2, "local_dots");
    // `out` shorter than `v`
    if k > 1 {
        r.local_dots(&vr, &y, par, &mut d1[..k - 1]);
        h.local_dots(&vr, &y, par, &mut d2[..k - 1]);
        eq(&d1, &d2, "local_dots short out");
    }
    let (mut w1, mut w2) = (y.clone(), y.clone());
    r.sub_comb(&vr, &d1[..k], &mut w1, par);
    h.sub_comb(&vr, &d2[..k], &mut w2, par);
    eq(&w1, &w2, "sub_comb");
    r.add_comb(&vr, &d1[..k / 2], &mut w1, par);
    h.add_comb(&vr, &d2[..k / 2], &mut w2, par);
    eq(&w1, &w2, "add_comb short c");
    let a = mk(1)[0];
    r.axpy(a, &x, &mut w1, par);
    h.axpy(a, &x, &mut w2, par);
    eq(&w1, &w2, "axpy");
    r.xpay(&x, a, &mut w1, par);
    h.xpay(&x, a, &mut w2, par);
    eq(&w1, &w2, "xpay");
    r.mul_into(&x, &y, &mut w1, par);
    h.mul_into(&x, &y, &mut w2, par);
    eq(&w1, &w2, "mul_into");
    r.rsub(&x, &mut w1, par);
    h.rsub(&x, &mut w2, par);
    eq(&w1, &w2, "rsub");
    let ch = [(a, mk(1)[0]), (mk(1)[0], a), (a, a)];
    for m in 0..=3 {
        r.affine_chain(&ch[..m], &x, &mut w1, par);
        h.affine_chain(&ch[..m], &x, &mut w2, par);
        eq(&w1, &w2, "affine_chain");
    }
    r.scale_real(1.5, &mut w1, par);
    h.scale_real(1.5, &mut w2, par);
    eq(&w1, &w2, "scale_real");
    r.copy(&mut w1, &x, par);
    h.copy(&mut w2, &x, par);
    eq(&w1, &w2, "copy");
    r.fill(&mut w1, a, par);
    h.fill(&mut w2, a, par);
    eq(&w1, &w2, "fill");
}

fn pars() -> Vec<bool> {
    if cfg!(feature = "rayon") {
        vec![false, true]
    } else {
        vec![false]
    }
}

/// With `LAMELLAR_SOLVERS_SIMD` naming a lane variant the reductions give other bits by design: these tests then compare
/// nothing (run them with `LAMELLAR_SOLVERS_SIMD=off`).
fn simd_selected() -> bool {
    let on = super::simd().is_some();
    if on {
        eprintln!(
            "skipped: a fixed-lane-order variant is selected (LAMELLAR_SOLVERS_SIMD=off runs this test)"
        );
    }
    on
}

#[test]
fn krylov_kernels_bitwise_equal_to_reference() {
    if simd_selected() {
        return;
    }
    let mut g = Gen(0x4b32);
    for n in lengths() {
        for k in counts(n) {
            for &par in &pars() {
                krylov_case(&mut g, n, k, par, false);
            }
            krylov_case(&mut g, n, k, false, true);
        }
    }
}

#[test]
fn generic_kernels_bitwise_equal_to_reference() {
    if simd_selected() {
        return;
    }
    let mut g = Gen(0x9e2);
    for n in lengths() {
        for k in counts(n) {
            for &par in &pars() {
                for special in [false, true] {
                    let ctx = format!("c64 special={special}");
                    generic_case::<c64>(n, k, par, &mut |m| cvec(&mut g, m, special), &ctx);
                    let ctx = format!("f64 special={special}");
                    generic_case::<f64>(n, k, par, &mut |m| fvec(&mut g, m, special), &ctx);
                }
            }
        }
    }
}

/// Vectors long enough for the skewed blocks (at least `SKEW_MIN_BYTES`): around the threshold, and with a last
/// partial chunk long enough for skewed blocks of 2, 3 and 4 vectors, or too short for any.
#[test]
fn skewed_kernels_bitwise_equal_to_reference() {
    if simd_selected() {
        return;
    }
    let mut g = Gen(0x5e3);
    let tails = |d: usize| [0, 1, d - 1, d + 1, 2 * d + 1, 3 * d + 1, VCHUNK - 1];
    let lens = |size: usize| {
        let m = super::SKEW_MIN_BYTES / size;
        let mut l = vec![m - 1];
        l.extend(tails(super::SKEW_BYTES / size).map(|t| m + t));
        l
    };
    let ks = [1, 2, 3, 4, 5, 6, 7, 9];
    for n in lens(16) {
        for k in ks {
            for &par in &pars() {
                krylov_case(&mut g, n, k, par, false);
                generic_case::<c64>(n, k, par, &mut |m| cvec(&mut g, m, false), "c64 skewed");
            }
        }
    }
    for n in lens(8) {
        for k in ks {
            generic_case::<f64>(n, k, false, &mut |m| fvec(&mut g, m, true), "f64 skewed");
        }
    }
}

/// The new kernels on rayon pools of several sizes give the serial bits (the reference already does).
#[cfg(feature = "rayon")]
#[test]
fn blocked_kernels_thread_count_independent() {
    if simd_selected() {
        return;
    }
    let mut g = Gen(0x77);
    let n = (2 * CB + 1) * VCHUNK + 5;
    let v: Vec<Vec<c64>> = (0..7).map(|_| cvec(&mut g, n, false)).collect();
    let vr: Vec<&[c64]> = v.iter().map(|x| x.as_slice()).collect();
    let w = cvec(&mut g, n, false);
    let s0 = (
        super::local_dots_norm(None, &vr, &w, false),
        Host.local_norm2(&w, false),
    );
    for threads in [1, 2, 3, 7, 16] {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        let s1 = pool.install(|| {
            (
                super::local_dots_norm(None, &vr, &w, true),
                Host.local_norm2(&w, true),
            )
        });
        assert_eq!(bits_f(&s0.0), bits_f(&s1.0), "threads {threads}");
        assert_eq!(s0.1.to_bits(), s1.1.to_bits(), "threads {threads}");
    }
}
