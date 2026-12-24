//! Fixed-lane-order reductions (the SIMD kernels; default of [`KrylovOpts::simd`](crate::krylov::KrylovOpts::simd)
//! and [`LinearOpts::simd`](crate::linear::LinearOpts::simd) for GMRES).
//!
//! The default kernels sum each chunk in element order (one dependency chain per accumulator), which pins the bits but
//! keeps a single reduction from using SIMD lanes. Here each chunk is summed instead in a fixed lane order that maps onto
//! AVX2 registers, so the bits are again fixed (independent of the thread count, `par`, the machine and whether the
//! vector code path runs) but **different from the default kernels**:
//!
//! - `p16`: 16 `f64` lanes; word `w` of the chunk (an `f64`, or the re / im word of a `c64`) goes to lane `w mod 16`:
//!   `p[l] += x[w] y[w]`, in word order per lane. A short last block is padded with zeros on both sides.
//! - `pq8` (`c64` only): 8 lanes over the words of 4 elements at a time, `p[l] += x[w] y[w]` and
//!   `q[l] += x[w] y[w ^ 1]` (the swapped partner word), padded the same way.
//! - The lanes are added once per chunk in a fixed tree: adjacent pairs, then pairs of pairs (`tree16`, `tree4`); for
//!   `c64` the re / im parts first combine the two words of each element (`p[2m] +- p[2m+1]`, `q[2m] -+ q[2m+1]`).
//! - Chunks are still [`VCHUNK`](crate::VCHUNK) elements and their results are still added in chunk order.
//!
//! Two forms compute exactly these sums: the safe Rust model below (a plain loop over fixed-size lane arrays, written
//! so that LLVM can vectorize it but correct as scalar code), and the AVX2 kernels of `crate::simd_avx2` (runtime
//! detection). With `fma`, each `acc + x y` is one fused multiply-add (`f64::mul_add` in the model, `vfmadd` in the
//! AVX2 code: both correctly rounded, so again the same bits); without, a multiply then an add.
//!
//! Selection ([`resolve`]): `LAMELLAR_SOLVERS_SIMD`, when set, overrides every solver: `off` (the default kernels),
//! `lanes` / `avx2` (the no-FMA sums: the AVX2 code when the CPU has it, else the model; same bits), `lanes-fma` /
//! `avx2-fma` (the FMA sums: AVX2+FMA code or the `mul_add` model; same bits). Unset, each solver's `simd` option
//! decides: Krylov propagation uses the FMA sums, GMRES the no-FMA sums, both on the AVX2 code only (without it,
//! the default kernels); the other solvers use the default kernels.
//! Read once per process.

#![forbid(unsafe_code)]

use crate::scalar::Scalar;
use std::sync::OnceLock;

/// A fixed-lane-order variant: FMA or not, and whether the AVX2 code may run (it is only set when the CPU has it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sel {
    /// fused multiply-add sums
    pub fma: bool,
    /// the AVX2 code path (detected)
    pub accel: bool,
}

/// Whether this CPU runs the AVX2 code of `simd_avx2` (with FMA when `fma`).
pub(crate) fn accel_available(fma: bool) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
            && (!fma || std::arch::is_x86_feature_detected!("fma"))
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = fma;
        false
    }
}

/// A variant by name (`lanes`, `lanes-fma`: the model; `avx2`, `avx2-fma`: the AVX2 code if available), `None` for
/// `off`; unknown names give `None` too.
pub(crate) fn sel_named(name: &str) -> Option<Sel> {
    let (fma, accel) = match name {
        "lanes" => (false, false),
        "lanes-fma" => (true, false),
        "avx2" => (false, true),
        "avx2-fma" => (true, true),
        _ => return None,
    };
    Some(Sel {
        fma,
        accel: accel && accel_available(fma),
    })
}

/// The process-wide override `LAMELLAR_SOLVERS_SIMD`, read once: `None` when unset or empty, `Some(None)` for `off`,
/// `Some(Some(sel))` for a named variant. An unknown name counts as `off` (with a warning on stderr, once).
pub(crate) fn env_override() -> Option<Option<Sel>> {
    static S: OnceLock<Option<Option<Sel>>> = OnceLock::new();
    *S.get_or_init(|| {
        let v = std::env::var("LAMELLAR_SOLVERS_SIMD").ok()?;
        let v = v.trim();
        if v.is_empty() {
            return None;
        }
        let sel = sel_named(v);
        if sel.is_none() && v != "off" && warning_enabled() {
            eprintln!(
                "[LAMELLAR-SOLVERS WARNING] LAMELLAR_SOLVERS_SIMD={v} is not one of off, lanes, avx2, lanes-fma, \
                 avx2-fma: using off (the default kernels)."
            );
        }
        Some(sel)
    })
}

/// Whether the SIMD fallback warning is on (`LAMELLAR_SOLVERS_SIMD_WARNING=0` turns it off).
fn warning_enabled() -> bool {
    !matches!(
        std::env::var("LAMELLAR_SOLVERS_SIMD_WARNING")
            .as_deref()
            .map(str::trim),
        Ok("0" | "false" | "off")
    )
}

/// The variant a solver runs with. Precedence: `LAMELLAR_SOLVERS_SIMD` when set, then the solver's `simd` option
/// (`fma`: the FMA sums, else the no-FMA sums, both on the AVX2 code), then the default kernels (`None`). A CPU
/// without AVX2 (or without FMA, for the FMA sums), and every target other than x86_64, runs the default kernels
/// for `simd = true`: the bits of `simd = false`, at its speed (the portable model of the lane sums is slower). The
/// first such fallback in the process prints one warning on stderr when `announce` (rank 0 of the solver's team),
/// unless `LAMELLAR_SOLVERS_SIMD_WARNING=0`. The portable models stay reachable through `LAMELLAR_SOLVERS_SIMD`
/// (`lanes`, `lanes-fma`).
pub(crate) fn resolve(simd: bool, fma: bool, announce: bool) -> Option<Sel> {
    resolve_with(env_override(), simd, fma, announce, accel_available)
}

/// [`resolve`] with the override and the CPU feature check given (`accel(fma)`: whether the AVX2 code, with FMA when
/// `fma`, can run), so that tests can stand in for any host.
pub(crate) fn resolve_with(
    env: Option<Option<Sel>>,
    simd: bool,
    fma: bool,
    announce: bool,
    accel: impl Fn(bool) -> bool,
) -> Option<Sel> {
    if let Some(o) = env {
        return o;
    }
    if !simd {
        return None;
    }
    if accel(fma) {
        return Some(Sel { fma, accel: true });
    }
    if announce && warning_enabled() {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            let need = if fma { "AVX2 and FMA" } else { "AVX2" };
            eprintln!(
                "[LAMELLAR-SOLVERS WARNING] SIMD kernels requested (simd = true) but this CPU lacks {need}: using \
                 the non-SIMD kernels (simd = false), with their results and speed. Set \
                 LAMELLAR_SOLVERS_SIMD_WARNING=0 to silence this warning."
            );
        }
    }
    None
}

/// `acc + a b`, fused or not.
#[inline(always)]
fn madd<const FMA: bool>(a: f64, b: f64, acc: f64) -> f64 {
    if FMA { a.mul_add(b, acc) } else { acc + a * b }
}

/// The words of element `x` (`S::WORDS` of them: re, then im).
#[inline(always)]
fn word<S: Scalar>(x: S, w: usize) -> f64 {
    if S::IS_REAL || w == 0 { x.re() } else { x.im() }
}

/// One 16-word block of `p16`: `p[l] += a[l] b[l]`.
#[inline(always)]
pub(crate) fn p16_step<const FMA: bool>(p: &mut [f64; 16], a: &[f64; 16], b: &[f64; 16]) {
    for ((pl, &al), &bl) in p.iter_mut().zip(a).zip(b) {
        *pl = madd::<FMA>(al, bl, *pl);
    }
}

/// One 8-word block of `pq8`: `p[l] += a[l] b[l]`, `q[l] += a[l] b[l ^ 1]`.
#[inline(always)]
#[allow(clippy::needless_range_loop)]
pub(crate) fn pq8_step<const FMA: bool>(
    p: &mut [f64; 8],
    q: &mut [f64; 8],
    a: &[f64; 8],
    b: &[f64; 8],
) {
    for l in 0..8 {
        p[l] = madd::<FMA>(a[l], b[l], p[l]);
        q[l] = madd::<FMA>(a[l], b[l ^ 1], q[l]);
    }
}

/// The words of `x[e0..]`, zero-padded to `N` (the last block).
#[inline]
fn pad_words<S: Scalar, const N: usize>(x: &[S]) -> [f64; N] {
    let mut out = [0.0; N];
    for (e, &v) in x.iter().enumerate() {
        for w in 0..S::WORDS {
            out[e * S::WORDS + w] = word(v, w);
        }
    }
    out
}

/// The last (short) block of `p16` from the words left after the full blocks.
pub(crate) fn p16_tail<S: Scalar, const FMA: bool>(p: &mut [f64; 16], x: &[S], y: &[S]) {
    if !x.is_empty() {
        p16_step::<FMA>(p, &pad_words::<S, 16>(x), &pad_words::<S, 16>(y));
    }
}

/// The last (short) block of `pq8`.
pub(crate) fn pq8_tail<S: Scalar, const FMA: bool>(
    p: &mut [f64; 8],
    q: &mut [f64; 8],
    x: &[S],
    y: &[S],
) {
    if !x.is_empty() {
        pq8_step::<FMA>(p, q, &pad_words::<S, 8>(x), &pad_words::<S, 8>(y));
    }
}

/// The model of `p16` (safe Rust).
fn p16_model<S: Scalar, const FMA: bool>(x: &[S], y: &[S]) -> [f64; 16] {
    let n = x.len();
    let y = &y[..n];
    let per = 16 / S::WORDS; // elements per block
    let full = n / per * per;
    let mut p = [0.0f64; 16];
    if S::IS_REAL {
        for (a, b) in x[..full]
            .as_chunks::<16>()
            .0
            .iter()
            .zip(y[..full].as_chunks::<16>().0)
        {
            let a: [f64; 16] = std::array::from_fn(|l| a[l].re());
            let b: [f64; 16] = std::array::from_fn(|l| b[l].re());
            p16_step::<FMA>(&mut p, &a, &b);
        }
    } else {
        for (a, b) in x[..full]
            .as_chunks::<8>()
            .0
            .iter()
            .zip(y[..full].as_chunks::<8>().0)
        {
            let a: [f64; 16] = std::array::from_fn(|l| word(a[l / 2], l % 2));
            let b: [f64; 16] = std::array::from_fn(|l| word(b[l / 2], l % 2));
            p16_step::<FMA>(&mut p, &a, &b);
        }
    }
    p16_tail::<S, FMA>(&mut p, &x[full..], &y[full..]);
    p
}

/// The model of `pq8` (safe Rust; `S` is `c64`).
fn pq8_model<S: Scalar, const FMA: bool>(x: &[S], y: &[S]) -> ([f64; 8], [f64; 8]) {
    let n = x.len();
    let y = &y[..n];
    let full = n / 4 * 4;
    let (mut p, mut q) = ([0.0f64; 8], [0.0f64; 8]);
    for (a, b) in x[..full]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(y[..full].as_chunks::<4>().0)
    {
        let a: [f64; 8] = std::array::from_fn(|l| word(a[l / 2], l % 2));
        let b: [f64; 8] = std::array::from_fn(|l| word(b[l / 2], l % 2));
        pq8_step::<FMA>(&mut p, &mut q, &a, &b);
    }
    pq8_tail::<S, FMA>(&mut p, &mut q, &x[full..], &y[full..]);
    (p, q)
}

/// `p16` of `x` and `y` (equal lengths) in variant `s`.
pub(crate) fn p16<S: Scalar>(x: &[S], y: &[S], s: Sel) -> [f64; 16] {
    #[cfg(target_arch = "x86_64")]
    if s.accel {
        return crate::simd_avx2::p16(x, y, s.fma);
    }
    if s.fma {
        p16_model::<S, true>(x, y)
    } else {
        p16_model::<S, false>(x, y)
    }
}

/// `pq8` of `x` and `y` (equal lengths, `S` complex) in variant `s`.
pub(crate) fn pq8<S: Scalar>(x: &[S], y: &[S], s: Sel) -> ([f64; 8], [f64; 8]) {
    debug_assert!(!S::IS_REAL);
    #[cfg(target_arch = "x86_64")]
    if s.accel {
        return crate::simd_avx2::pq8(x, y, s.fma);
    }
    if s.fma {
        pq8_model::<S, true>(x, y)
    } else {
        pq8_model::<S, false>(x, y)
    }
}

/// The fixed tree over 16 lanes: adjacent pairs, then pairs of pairs.
#[inline]
pub(crate) fn tree16(p: &[f64; 16]) -> f64 {
    let a: [f64; 8] = std::array::from_fn(|i| p[2 * i] + p[2 * i + 1]);
    tree8(&a)
}

#[inline]
fn tree8(a: &[f64; 8]) -> f64 {
    let b: [f64; 4] = std::array::from_fn(|i| a[2 * i] + a[2 * i + 1]);
    tree4(&b)
}

/// `(a0 + a1) + (a2 + a3)`.
#[inline]
pub(crate) fn tree4(a: &[f64; 4]) -> f64 {
    (a[0] + a[1]) + (a[2] + a[3])
}

/// `sum conj(x_i) y_i` of one chunk.
pub(crate) fn dot<S: Scalar>(x: &[S], y: &[S], s: Sel) -> S {
    if S::IS_REAL {
        return S::from_real(tree16(&p16(x, y, s)));
    }
    let (p, q) = pq8(x, y, s);
    let re: [f64; 4] = std::array::from_fn(|m| p[2 * m] + p[2 * m + 1]);
    let im: [f64; 4] = std::array::from_fn(|m| q[2 * m] - q[2 * m + 1]);
    S::from_parts(tree4(&re), tree4(&im))
}

/// `sum x_i y_i` (unconjugated) of one chunk.
pub(crate) fn dotu<S: Scalar>(x: &[S], y: &[S], s: Sel) -> S {
    if S::IS_REAL {
        return S::from_real(tree16(&p16(x, y, s)));
    }
    let (p, q) = pq8(x, y, s);
    let re: [f64; 4] = std::array::from_fn(|m| p[2 * m] - p[2 * m + 1]);
    let im: [f64; 4] = std::array::from_fn(|m| q[2 * m] + q[2 * m + 1]);
    S::from_parts(tree4(&re), tree4(&im))
}

/// `sum |x_i|^2` of one chunk.
pub(crate) fn norm2<S: Scalar>(x: &[S], s: Sel) -> f64 {
    tree16(&p16(x, x, s))
}

/// `Re sum conj(x_i) y_i` of one chunk (all 16 lanes of `p16`: the re and im products alike).
pub(crate) fn re_dot(x: &[crate::c64], y: &[crate::c64], s: Sel) -> f64 {
    tree16(&p16(x, y, s))
}
