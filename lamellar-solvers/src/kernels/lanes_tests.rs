//! Tests of the fixed-lane-order reductions (the SIMD kernels): the AVX2 code equals the safe model bit for bit
//! (with and without FMA), the model equals a direct statement of the lane order, the results do not depend on the
//! thread count, and they agree with the default kernels to rounding. The ignored `simd_accuracy` prints the error of
//! each variant against a double-double reference (a measurement, not a test).

use super::lanes::{self, Sel};
use super::{Host, Kernels, Simd};
use crate::scalar::Scalar;
use crate::{VCHUNK, c64};

struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// uniform in [-0.5, 0.5) times 2^e, e in [-span, span)
    fn f(&mut self, span: i32, special: bool) -> f64 {
        let r = self.next();
        if special && r.is_multiple_of(89) {
            return [
                0.0,
                -0.0,
                f64::INFINITY,
                f64::NEG_INFINITY,
                5e-324,
                f64::NAN,
            ][(r >> 8) as usize % 6];
        }
        let m = (r >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
        if span == 0 {
            m
        } else {
            m * 2f64.powi(((r >> 3) % (2 * span as u64)) as i32 - span)
        }
    }
}

fn cv(g: &mut Gen, n: usize, span: i32, special: bool) -> Vec<c64> {
    (0..n)
        .map(|_| c64::new(g.f(span, special), g.f(span, special)))
        .collect()
}

fn fv(g: &mut Gen, n: usize, span: i32, special: bool) -> Vec<f64> {
    (0..n).map(|_| g.f(span, special)).collect()
}

const MODEL: Sel = Sel {
    fma: false,
    accel: false,
};
const MODEL_FMA: Sel = Sel {
    fma: true,
    accel: false,
};

fn words<S: Scalar>(x: &[S]) -> Vec<f64> {
    let mut w = Vec::new();
    crate::scalar::push_words(x, &mut w);
    w
}

/// The lane order stated directly: words padded with zeros to a multiple of `l`, word `w` to lane `w mod l`.
#[allow(clippy::needless_range_loop)]
fn spec_p<S: Scalar>(x: &[S], y: &[S], fma: bool) -> [f64; 16] {
    let (mut a, mut b) = (words(x), words(y));
    let n = a.len().div_ceil(16) * 16;
    a.resize(n, 0.0);
    b.resize(n, 0.0);
    let mut p = [0.0; 16];
    for w in 0..n {
        p[w % 16] = if fma {
            a[w].mul_add(b[w], p[w % 16])
        } else {
            p[w % 16] + a[w] * b[w]
        };
    }
    p
}

#[allow(clippy::needless_range_loop)]
fn spec_pq(x: &[c64], y: &[c64], fma: bool) -> ([f64; 8], [f64; 8]) {
    let (mut a, mut b) = (words(x), words(y));
    let n = a.len().div_ceil(8) * 8;
    a.resize(n, 0.0);
    b.resize(n, 0.0);
    let (mut p, mut q) = ([0.0; 8], [0.0; 8]);
    for w in 0..n {
        let l = w % 8;
        if fma {
            p[l] = a[w].mul_add(b[w], p[l]);
            q[l] = a[w].mul_add(b[w ^ 1], q[l]);
        } else {
            p[l] += a[w] * b[w];
            q[l] += a[w] * b[w ^ 1];
        }
    }
    (p, q)
}

/// Bits with every NaN mapped to one pattern (Rust leaves NaN sign and payload unspecified).
fn cb(x: f64) -> u64 {
    if x.is_nan() {
        f64::NAN.to_bits()
    } else {
        x.to_bits()
    }
}

fn b16(p: &[f64; 16]) -> Vec<u64> {
    p.iter().map(|&x| cb(x)).collect()
}

fn b8(p: &[f64; 8]) -> Vec<u64> {
    p.iter().map(|&x| cb(x)).collect()
}

fn test_lengths() -> Vec<usize> {
    let mut v: Vec<usize> = (0..=41).collect();
    v.extend([100, 1001, VCHUNK - 1, VCHUNK]);
    v
}

#[test]
fn model_matches_the_stated_lane_order() {
    let mut g = Gen(1);
    for n in test_lengths() {
        for special in [false, true] {
            for fma in [false, true] {
                let s = Sel { fma, accel: false };
                let (x, y) = (fv(&mut g, n, 20, special), fv(&mut g, n, 20, special));
                assert_eq!(
                    b16(&lanes::p16(&x, &y, s)),
                    b16(&spec_p(&x, &y, fma)),
                    "f64 p16 n={n} fma={fma}"
                );
                let (x, y) = (cv(&mut g, n, 20, special), cv(&mut g, n, 20, special));
                assert_eq!(
                    b16(&lanes::p16(&x, &y, s)),
                    b16(&spec_p(&x, &y, fma)),
                    "c64 p16 n={n} fma={fma}"
                );
                let (p, q) = lanes::pq8(&x, &y, s);
                let (sp, sq) = spec_pq(&x, &y, fma);
                assert_eq!(
                    (b8(&p), b8(&q)),
                    (b8(&sp), b8(&sq)),
                    "c64 pq8 n={n} fma={fma}"
                );
            }
        }
    }
}

#[test]
fn avx2_code_equals_the_model() {
    for fma in [false, true] {
        if !lanes::accel_available(fma) {
            println!(
                "AVX2{} not available: skipped",
                if fma { "+FMA" } else { "" }
            );
            continue;
        }
        let (acc, model) = (Sel { fma, accel: true }, Sel { fma, accel: false });
        let mut g = Gen(2 + fma as u64);
        for n in test_lengths() {
            for special in [false, true] {
                // unaligned starts too: offset 1 into a longer vector
                for off in [0usize, 1] {
                    let (x, y) = (
                        fv(&mut g, n + off, 20, special),
                        fv(&mut g, n + off, 20, special),
                    );
                    let (x, y) = (&x[off..], &y[off..]);
                    assert_eq!(
                        b16(&lanes::p16(x, y, acc)),
                        b16(&lanes::p16(x, y, model)),
                        "f64 n={n} fma={fma}"
                    );
                    let (x, y) = (
                        cv(&mut g, n + off, 20, special),
                        cv(&mut g, n + off, 20, special),
                    );
                    let (x, y) = (&x[off..], &y[off..]);
                    assert_eq!(
                        b16(&lanes::p16(x, y, acc)),
                        b16(&lanes::p16(x, y, model)),
                        "c64 p16 n={n} fma={fma}"
                    );
                    let (p, q) = lanes::pq8(x, y, acc);
                    let (mp, mq) = lanes::pq8(x, y, model);
                    assert_eq!(
                        (b8(&p), b8(&q)),
                        (b8(&mp), b8(&mq)),
                        "c64 pq8 n={n} fma={fma}"
                    );
                }
            }
        }
    }
}

/// Every reduction through the kernels in each variant: AVX2 = model, and the thread count does not matter.
#[cfg(feature = "rayon")]
#[test]
fn kernels_in_every_variant_are_thread_count_independent() {
    let mut g = Gen(5);
    let n = 9 * VCHUNK + 13;
    let v: Vec<Vec<c64>> = (0..5).map(|_| cv(&mut g, n, 10, false)).collect();
    let vr: Vec<&[c64]> = v.iter().map(|x| x.as_slice()).collect();
    let w = cv(&mut g, n, 10, false);
    let wf = fv(&mut g, n, 10, false);
    let all = |sel: Simd, par: bool| -> Vec<u64> {
        let mut out: Vec<f64> = super::local_dots_impl(sel, &vr, &w, par, true);
        out.push(super::local_norm2_with(sel, &w, par));
        out.push(super::local_re_dot_with(sel, vr[0], &w));
        let d = super::gen_dot_with(sel, vr[0], &w, par, true);
        let u = super::gen_dot_with(sel, vr[0], &w, par, false);
        out.extend([d.re, d.im, u.re, u.im, super::gen_norm2_with(sel, &wf, par)]);
        out.push(super::gen_dot_with(sel, &wf, &wf[..], par, true));
        let mut o = vec![c64::new(0.0, 0.0); 5];
        super::gen_dots_with(sel, &vr, &w, par, &mut o);
        out.extend(o.iter().flat_map(|z| [z.re, z.im]));
        out.iter().map(|x| x.to_bits()).collect()
    };
    for fma in [false, true] {
        let model = all(Some(Sel { fma, accel: false }), false);
        if lanes::accel_available(fma) {
            assert_eq!(
                model,
                all(Some(Sel { fma, accel: true }), false),
                "avx2 fma={fma}"
            );
        }
        for threads in [1, 3, 8] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            let sel = lanes::sel_named(if fma { "avx2-fma" } else { "avx2" });
            assert_eq!(
                model,
                pool.install(|| all(sel, true)),
                "threads={threads} fma={fma}"
            );
        }
    }
}

/// `|a - b| <= tol * sum |terms|` for the lane variants against the default kernels (rounding-level agreement).
#[test]
fn lane_variants_agree_with_the_default_kernels() {
    let mut g = Gen(6);
    for n in [1usize, 7, 100, VCHUNK + 3, 5 * VCHUNK + 1] {
        let (x, y) = (cv(&mut g, n, 10, false), cv(&mut g, n, 10, false));
        let mag: f64 = x.iter().zip(&y).map(|(a, b)| a.norm() * b.norm()).sum();
        let tol = 4.0 * (n as f64).max(16.0) * f64::EPSILON * mag;
        let a = Host.local_dot(&x, &y, false);
        for s in [MODEL, MODEL_FMA] {
            let b = super::gen_dot_with(Some(s), &x, &y, false, true);
            assert!((a - b).norm() <= tol, "n={n} {s:?}: {a} vs {b}");
            let (na, nb) = (
                Host.local_norm2(&x, false),
                super::gen_norm2_with(Some(s), &x, false),
            );
            assert!(
                (na - nb).abs() <= 4.0 * n as f64 * f64::EPSILON * na,
                "norm n={n} {s:?}"
            );
        }
    }
}

#[test]
fn selection_by_name() {
    assert_eq!(lanes::sel_named("off"), None);
    assert_eq!(lanes::sel_named("lanes"), Some(MODEL));
    assert_eq!(lanes::sel_named("lanes-fma"), Some(MODEL_FMA));
    let a = lanes::sel_named("avx2").unwrap();
    assert!(!a.fma && a.accel == lanes::accel_available(false));
}

/// The resolution on hosts with and without the CPU features (the check injected): without AVX2 (Krylov: AVX2 and
/// FMA) `simd = true` gives the default kernels for both solvers; the override wins in every case.
#[test]
fn selection_without_cpu_features() {
    use crate::outcome::KernelVariant;
    let none: fn(bool) -> bool = |_| false;
    let avx2_only: fn(bool) -> bool = |fma| !fma;
    let all: fn(bool) -> bool = |_| true;
    // Krylov (FMA sums) and GMRES (no-FMA sums) on a host without AVX2: off
    assert_eq!(lanes::resolve_with(None, true, true, false, none), None);
    assert_eq!(lanes::resolve_with(None, true, false, false, none), None);
    assert_eq!(
        KernelVariant::of(lanes::resolve_with(None, true, true, false, none)),
        KernelVariant::Off
    );
    // AVX2 without FMA: GMRES runs the AVX2 code, Krylov falls back to off
    assert_eq!(
        lanes::resolve_with(None, true, true, false, avx2_only),
        None
    );
    assert_eq!(
        KernelVariant::of(lanes::resolve_with(None, true, false, false, avx2_only)),
        KernelVariant::Avx2
    );
    // a full host
    assert_eq!(
        KernelVariant::of(lanes::resolve_with(None, true, true, false, all)),
        KernelVariant::Avx2Fma
    );
    assert_eq!(
        KernelVariant::of(lanes::resolve_with(None, true, false, false, all)),
        KernelVariant::Avx2
    );
    // `simd = false`: off everywhere
    assert_eq!(lanes::resolve_with(None, false, true, false, all), None);
    // the override: the portable models stay reachable on any host, and `off` wins over `simd = true`
    for host in [none, all] {
        assert_eq!(
            lanes::resolve_with(Some(Some(MODEL_FMA)), true, true, false, host),
            Some(MODEL_FMA)
        );
        assert_eq!(
            lanes::resolve_with(Some(Some(MODEL)), false, false, false, host),
            Some(MODEL)
        );
        assert_eq!(
            lanes::resolve_with(Some(None), true, true, false, host),
            None
        );
    }
}

/// The solver options decide unless `LAMELLAR_SOLVERS_SIMD` is set: `simd` false gives the default kernels, true the
/// requested sums, on AVX2 when the CPU has it; the recorded variant names follow.
#[test]
fn selection_by_option() {
    use crate::outcome::KernelVariant;
    if let Some(o) = lanes::env_override() {
        for (simd, fma) in [(false, false), (true, false), (true, true)] {
            assert_eq!(lanes::resolve(simd, fma, false), o, "the override wins");
        }
        return;
    }
    assert_eq!(lanes::resolve(false, true, false), None);
    assert_eq!(lanes::resolve(false, false, false), None);
    // `simd = true` runs the AVX2 code when the CPU has it, else the default kernels
    let k = lanes::resolve(true, true, false);
    assert_eq!(k.is_some(), lanes::accel_available(true));
    assert!(k.is_none_or(|k| k.fma && k.accel));
    let g = lanes::resolve(true, false, false);
    assert_eq!(g.is_some(), lanes::accel_available(false));
    assert!(g.is_none_or(|g| !g.fma && g.accel));
    assert_eq!(KernelVariant::of(None).as_str(), "off");
    assert_eq!(KernelVariant::of(Some(MODEL)).as_str(), "lanes");
    assert_eq!(KernelVariant::of(Some(MODEL_FMA)).as_str(), "lanes-fma");
    let names = ["off", "lanes", "lanes-fma", "avx2", "avx2-fma"];
    for n in names {
        let v = KernelVariant::of(lanes::sel_named(n));
        // a named AVX2 variant runs the model (and is recorded so) on a CPU without AVX2
        assert!(
            v.as_str() == n || (n.starts_with("avx2") && v.as_str() == n.replace("avx2", "lanes"))
        );
    }
    let opts = crate::krylov::KrylovOpts::new(30, 1e-10);
    assert!(opts.simd);
    assert_eq!(opts.kernel_variant(), KernelVariant::of(k));
    assert_eq!(opts.with_simd(false).kernel_variant(), KernelVariant::Off);
    let lin = crate::linear::LinearOpts::default();
    assert!(lin.simd);
    assert_eq!(lin.gmres_kernel_variant(), KernelVariant::of(g));
}

// ------------------------------------------------------------------------------------------------ accuracy study

/// `a + b = s + e` exactly.
fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let bb = s - a;
    (s, (a - (s - bb)) + (b - bb))
}

/// A double-double accumulator.
#[derive(Clone, Copy, Default)]
struct Dd(f64, f64);

impl Dd {
    fn add_prod(&mut self, a: f64, b: f64) {
        let p = a * b;
        let e = a.mul_add(b, -p);
        let (s, t) = two_sum(self.0, p);
        let t = t + self.1 + e;
        let (s2, t2) = two_sum(s, t);
        *self = Dd(s2, t2);
    }
    fn get(self) -> f64 {
        self.0 + self.1
    }
}

/// Error measures of one result against the reference: relative to `|exact|`, and to `sum |terms|` (the condition-free
/// measure: what a backward-stable sum guarantees as `O(n eps)`).
fn errs(r: f64, exact: f64, mag: f64) -> (f64, f64) {
    let d = (r - exact).abs();
    (if exact != 0.0 { d / exact.abs() } else { d }, d / mag)
}

#[test]
#[ignore = "measurement: run by name with --ignored --nocapture"]
fn simd_accuracy() {
    let mut g = Gen(0xacc);
    let variants: [(&str, Simd); 3] = [
        ("a", None),
        ("b-nofma", Some(MODEL)),
        ("b-fma", Some(MODEL_FMA)),
    ];
    for &n in &[1_000usize, 10_000, 100_000, 1_000_000] {
        for (dname, span) in [("uniform", 0), ("wide", 20)] {
            let trials = if n >= 1_000_000 { 5 } else { 20 };
            // per variant: max rel err (dot re), max err / sum|terms| (dot re), same for the norm, max |a - b| / sum
            let mut m = vec![[0.0f64; 5]; variants.len()];
            for _ in 0..trials {
                let (x, y) = (cv(&mut g, n, span, false), cv(&mut g, n, span, false));
                let (mut re, mut nrm) = (Dd::default(), Dd::default());
                let (mut mag, mut nmag) = (0.0, 0.0);
                for (a, b) in x.iter().zip(&y) {
                    re.add_prod(a.re, b.re);
                    re.add_prod(a.im, b.im);
                    nrm.add_prod(a.re, a.re);
                    nrm.add_prod(a.im, a.im);
                    mag += (a.re * b.re).abs() + (a.im * b.im).abs();
                    nmag += a.norm_sqr();
                }
                let (exact, nexact) = (re.get(), nrm.get());
                let ra = super::gen_dot_with(None, &x, &y, false, true).re;
                for (k, (_, sel)) in variants.iter().enumerate() {
                    let r = super::gen_dot_with(*sel, &x, &y, false, true).re;
                    let nr = super::gen_norm2_with(*sel, &x, false);
                    let (e1, e2) = errs(r, exact, mag);
                    let (e3, e4) = errs(nr, nexact, nmag);
                    let dab = (r - ra).abs() / mag;
                    for (slot, e) in m[k].iter_mut().zip([e1, e2, e3, e4, dab]) {
                        *slot = slot.max(e);
                    }
                }
            }
            for (k, (name, _)) in variants.iter().enumerate() {
                println!(
                    "KACC n={n} data={dname} trials={trials} variant={name} dot_relerr={:.3e} dot_err_over_abs={:.3e} norm_relerr={:.3e} norm_err_over_abs={:.3e} diff_vs_a_over_abs={:.3e}",
                    m[k][0], m[k][1], m[k][2], m[k][3], m[k][4]
                );
            }
        }
    }
}
