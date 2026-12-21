//! Dense polynomial matrices over `F_p` and their exact products: schoolbook (lazy accumulation), Karatsuba, and
//! the NTT (three primes and CRT, or one transform mod `p` when `p` is NTT-friendly). Every path gives the same
//! residues (exact arithmetic); the thresholds only choose the path (design note §3).

use super::ntt::{self, Crt, Plan};
use crate::modp::field::PrimeField;

/// Schoolbook below this shorter-input length, Karatsuba from it (measured on one 64-core node, 20 Dec 2026, design
/// §8.1: Karatsuba gains at most ~25% over the lazy schoolbook, from about 192 coefficients).
pub(crate) const KARA_FROM: usize = 160;
/// The default NTT threshold (`BmMethod::DivideAndConquer { ntt_from: 0 }`), by inner dimension `K` of the product
/// (measured, design §8.1): the NTT wins from about 96 coefficients at `K = 64` (`b = 32`) and from about 512 at
/// `K = 16` (`b = 8`).
pub(crate) fn ntt_from_default(k_inner: usize) -> usize {
    if k_inner >= 48 {
        80
    } else if k_inner >= 24 {
        192
    } else {
        448
    }
}

/// Below this much work (`rows K cols T`) the NTT path runs serially (rayon overhead).
const PAR_MIN_WORK: usize = 1 << 18;

/// Which product to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MulCfg {
    pub(crate) kara_from: usize,
    /// 0 = by the inner dimension ([`ntt_from_default`])
    pub(crate) ntt_from: usize,
    pub(crate) par: bool,
}

impl MulCfg {
    pub(crate) fn new(ntt_from: usize, par: bool) -> Self {
        Self {
            kara_from: KARA_FROM,
            ntt_from,
            par,
        }
    }
}

/// A `rows x cols` polynomial matrix, every entry of length `len` (coefficients low degree first, zero padded),
/// entry-major: `data[(i * cols + j) * len + k]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PMat<E> {
    pub(crate) rows: usize,
    pub(crate) cols: usize,
    pub(crate) len: usize,
    pub(crate) data: Vec<E>,
}

impl<E: Copy> PMat<E> {
    pub(crate) fn zeros(rows: usize, cols: usize, len: usize, z: E) -> Self {
        Self {
            rows,
            cols,
            len,
            data: vec![z; rows * cols * len],
        }
    }

    #[inline]
    pub(crate) fn entry(&self, i: usize, j: usize) -> &[E] {
        let o = (i * self.cols + j) * self.len;
        &self.data[o..o + self.len]
    }

    #[inline]
    pub(crate) fn entry_mut(&mut self, i: usize, j: usize) -> &mut [E] {
        let o = (i * self.cols + j) * self.len;
        &mut self.data[o..o + self.len]
    }

    /// Coefficients `lo .. hi` of every entry (zero beyond `len`).
    pub(crate) fn slice(&self, lo: usize, hi: usize, z: E) -> Self {
        let n = hi.saturating_sub(lo);
        let mut r = Self::zeros(self.rows, self.cols, n, z);
        for i in 0..self.rows {
            for j in 0..self.cols {
                let src = self.entry(i, j);
                let dst = r.entry_mut(i, j);
                for (k, d) in dst.iter_mut().enumerate() {
                    if let Some(&v) = src.get(lo + k) {
                        *d = v;
                    }
                }
            }
        }
        r
    }
}

impl<E: Copy + Eq> PMat<E> {
    /// Shrink `len` to one more than the largest degree (at least 1).
    pub(crate) fn trim(&mut self, z: E) {
        let mut m = 0;
        for e in self.data.chunks(self.len.max(1)) {
            if let Some(k) = e.iter().rposition(|&c| c != z) {
                m = m.max(k + 1);
            }
        }
        let m = m.max(1);
        if m < self.len {
            *self = self.slice(0, m, z);
        }
    }
}

fn par_map<T: Send, G: Fn(usize) -> T + Sync + Send>(par: bool, n: usize, g: G) -> Vec<T> {
    #[cfg(feature = "rayon")]
    if par {
        use rayon::prelude::*;
        return (0..n).into_par_iter().map(g).collect();
    }
    let _ = par;
    (0..n).map(g).collect()
}

/// `r[lo..] += a * b` restricted to coefficients `lo .. lo + r.len()` (schoolbook, lazy accumulation).
fn school_into<F: PrimeField>(f: &F, a: &[F::Elem], b: &[F::Elem], lo: usize, r: &mut [F::Elem]) {
    if a.is_empty() || b.is_empty() {
        return;
    }
    let lazy = f.lazy_terms().max(1) as usize;
    for (t, rt) in r.iter_mut().enumerate() {
        let c = lo + t;
        // k ranges over max(0, c - (lb-1)) ..= min(c, la-1)
        let k0 = c.saturating_sub(b.len() - 1);
        let k1 = c.min(a.len() - 1);
        if k0 > k1 {
            continue;
        }
        let mut acc = f.acc_zero();
        let mut cnt = 0;
        let mut s = *rt;
        for k in k0..=k1 {
            acc = f.acc_mul_add(acc, a[k], b[c - k]);
            cnt += 1;
            if cnt == lazy {
                s = f.add(s, f.acc_reduce(acc));
                acc = f.acc_zero();
                cnt = 0;
            }
        }
        *rt = f.add(s, f.acc_reduce(acc));
    }
}

/// Full product of two polynomials of the same length `m` by Karatsuba (schoolbook below `from`), into `out` of
/// length `2m - 1`.
fn kara_eq<F: PrimeField>(f: &F, a: &[F::Elem], b: &[F::Elem], from: usize, out: &mut [F::Elem]) {
    let m = a.len();
    debug_assert_eq!(b.len(), m);
    debug_assert_eq!(out.len(), 2 * m - 1);
    if m < from.max(2) {
        out.fill(f.zero());
        school_into(f, a, b, 0, out);
        return;
    }
    let h = m.div_ceil(2);
    let (a0, a1) = a.split_at(h);
    let (b0, b1) = b.split_at(h);
    let mut z0 = vec![f.zero(); 2 * h - 1];
    kara_eq(f, a0, b0, from, &mut z0);
    let l1 = m - h;
    let mut z2 = vec![f.zero(); 2 * l1 - 1];
    kara_eq(f, a1, b1, from, &mut z2);
    let sa: Vec<F::Elem> = (0..h)
        .map(|i| f.add(a0[i], a1.get(i).copied().unwrap_or(f.zero())))
        .collect();
    let sb: Vec<F::Elem> = (0..h)
        .map(|i| f.add(b0[i], b1.get(i).copied().unwrap_or(f.zero())))
        .collect();
    let mut z1 = vec![f.zero(); 2 * h - 1];
    kara_eq(f, &sa, &sb, from, &mut z1);
    for (i, v) in z0.iter().enumerate() {
        z1[i] = f.sub(z1[i], *v);
    }
    for (i, v) in z2.iter().enumerate() {
        z1[i] = f.sub(z1[i], *v);
    }
    out.fill(f.zero());
    for (i, v) in z0.iter().enumerate() {
        out[i] = f.add(out[i], *v);
    }
    for (i, v) in z1.iter().enumerate() {
        out[h + i] = f.add(out[h + i], *v);
    }
    for (i, v) in z2.iter().enumerate() {
        out[2 * h + i] = f.add(out[2 * h + i], *v);
    }
}

/// `r += [x^lo ..) (a * b)` by Karatsuba on chunks of the longer input of the shorter's length.
fn kara_into<F: PrimeField>(
    f: &F,
    a: &[F::Elem],
    b: &[F::Elem],
    lo: usize,
    from: usize,
    r: &mut [F::Elem],
) {
    let (s, l) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let m = s.len();
    if m == 0 {
        return;
    }
    let mut prod = vec![f.zero(); 2 * m - 1];
    let mut chunk = vec![f.zero(); m];
    let hi = lo + r.len();
    let mut off = 0;
    while off < l.len() {
        // this chunk contributes to coefficients off .. off + 2m - 1
        if off + 2 * m - 1 > lo && off < hi {
            let n = (l.len() - off).min(m);
            chunk[..n].copy_from_slice(&l[off..off + n]);
            chunk[n..].fill(f.zero());
            kara_eq(f, s, &chunk, from, &mut prod);
            for (t, &v) in prod.iter().enumerate() {
                let c = off + t;
                if c >= lo && c < hi {
                    r[c - lo] = f.add(r[c - lo], v);
                }
            }
        }
        off += m;
    }
}

/// The product path for two inputs whose shorter length is `short`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Path {
    School,
    Kara,
    Ntt,
}

pub(crate) fn path_for(cfg: &MulCfg, short: usize, k_inner: usize) -> Path {
    let nf = if cfg.ntt_from == 0 {
        ntt_from_default(k_inner)
    } else {
        cfg.ntt_from
    };
    if short >= nf {
        Path::Ntt
    } else if short >= cfg.kara_from {
        Path::Kara
    } else {
        Path::School
    }
}

/// Coefficients `lo .. hi` of `A B` (`A: r x K`, `B: K x c`).
pub(crate) fn mul_range<F: PrimeField>(
    f: &F,
    a: &PMat<F::Elem>,
    b: &PMat<F::Elem>,
    lo: usize,
    hi: usize,
    cfg: &MulCfg,
) -> PMat<F::Elem> {
    assert_eq!(a.cols, b.rows);
    let short = a.len.min(b.len);
    match path_for(cfg, short, a.cols) {
        Path::Ntt => mul_range_ntt(f, a, b, lo, hi, cfg.par),
        p => mul_range_poly(f, a, b, lo, hi, p == Path::Kara, cfg),
    }
}

/// Coefficients `lo .. hi` of `A B` by schoolbook or Karatsuba per entry pair (rayon over output entries).
pub(crate) fn mul_range_poly<F: PrimeField>(
    f: &F,
    a: &PMat<F::Elem>,
    b: &PMat<F::Elem>,
    lo: usize,
    hi: usize,
    kara: bool,
    cfg: &MulCfg,
) -> PMat<F::Elem> {
    let (r, kk, c) = (a.rows, a.cols, b.cols);
    let n = hi.saturating_sub(lo);
    let par = cfg.par && r * kk * c * a.len.min(b.len) * a.len.max(b.len) >= PAR_MIN_WORK;
    let ents = par_map(par, r * c, |e| {
        let (i, j) = (e / c, e % c);
        let mut out = vec![f.zero(); n];
        for l in 0..kk {
            let (x, y) = (a.entry(i, l), b.entry(l, j));
            if kara {
                kara_into(f, x, y, lo, cfg.kara_from, &mut out);
            } else {
                school_into(f, x, y, lo, &mut out);
            }
        }
        out
    });
    PMat {
        rows: r,
        cols: c,
        len: n,
        data: ents.concat(),
    }
}

/// Coefficients `lo .. hi` of `A B` by the NTT (three primes and CRT, two for small `p`, or directly mod `p`).
pub(crate) fn mul_range_ntt<F: PrimeField>(
    f: &F,
    a: &PMat<F::Elem>,
    b: &PMat<F::Elem>,
    lo: usize,
    hi: usize,
    par: bool,
) -> PMat<F::Elem> {
    let (r, kk, c) = (a.rows, a.cols, b.cols);
    let n = hi.saturating_sub(lo);
    let p = f.modulus();
    if a.len == 0 || b.len == 0 || n == 0 {
        return PMat::zeros(r, c, n, f.zero());
    }
    let full = a.len + b.len - 1;
    // cyclic length: aliasing of t + T onto t must miss lo .. hi (T >= full - lo), and cover hi (T >= hi - lo)
    let need = (full.saturating_sub(lo)).max(n).max(2);
    let tlen = need.next_power_of_two();
    let lg = tlen.trailing_zeros();
    let short = a.len.min(b.len);
    // direct transform mod p when p is NTT-friendly
    if let Some(w) = ntt::direct_root(p, tlen) {
        let pl = Plan::new(p, w, tlen);
        let res = ntt_one(f, &pl, a, b, lo, n, par, |x| x);
        return PMat {
            rows: r,
            cols: c,
            len: n,
            data: res.into_iter().map(|v| f.from_u64(v)).collect(),
        };
    }
    let k = match ntt::primes_for(p, kk, short) {
        Some(k) if lg <= ntt::MAX_LOG_LEN => k,
        // never for p < 2^63 at the sizes the crate supports; fall back to the exact Karatsuba path
        _ => {
            let cfg = MulCfg {
                kara_from: KARA_FROM,
                ntt_from: usize::MAX,
                par,
            };
            return mul_range_poly(f, a, b, lo, hi, true, &cfg);
        }
    };
    // one prime at a time (peak memory: the transforms of one prime)
    let mut res: Vec<Vec<u64>> = Vec::with_capacity(k);
    for idx in 0..k {
        let pl = Plan::for_prime(idx, tlen);
        let q = pl.m.q;
        res.push(ntt_one(f, &pl, a, b, lo, n, par, |x| x % q));
        trace_mark!(r * c * n * 8, "ntt {r}x{kk}x{c} T={tlen} n={n} prime {idx}");
    }
    let crt = Crt::new(k, p);
    let total = r * c * n;
    let par = par && r * kk * c * tlen >= PAR_MIN_WORK;
    let data = par_map(par, total.div_ceil(4096), |blk| {
        let s = blk * 4096;
        let e = (s + 4096).min(total);
        (s..e)
            .map(|t| {
                let rr = [res[0][t], res[1][t], if k == 3 { res[2][t] } else { 0 }];
                f.from_u64(crt.reconstruct(rr))
            })
            .collect::<Vec<_>>()
    })
    .concat();
    trace_mark!(r * c * n * 8, "ntt {r}x{kk}x{c} T={tlen} n={n} crt");
    PMat {
        rows: r,
        cols: c,
        len: n,
        data,
    }
}

/// One transform modulus: forward transforms of every entry of `A` and `B`, pointwise accumulation over the inner
/// index, inverse transforms; returns the residues of coefficients `lo .. lo + n`, entry-major.
#[allow(clippy::too_many_arguments)]
fn ntt_one<F: PrimeField>(
    f: &F,
    pl: &Plan,
    a: &PMat<F::Elem>,
    b: &PMat<F::Elem>,
    lo: usize,
    n: usize,
    par: bool,
    lift: impl Fn(u64) -> u64 + Sync + Send,
) -> Vec<u64> {
    let (r, kk, c) = (a.rows, a.cols, b.cols);
    let t = pl.len;
    let fwd = |m: &PMat<F::Elem>, e: usize| {
        let src = &m.data[e * m.len..(e + 1) * m.len];
        let mut v = vec![0u64; t];
        // cyclic wrap of the input itself (only when len > T, which the length choice avoids)
        for (k, &x) in src.iter().enumerate() {
            v[k % t] = pl.m.add(v[k % t], lift(f.to_canonical(x)));
        }
        pl.forward(&mut v);
        v
    };
    let work = r * kk * c * t;
    let par = par && work >= PAR_MIN_WORK;
    let ta = par_map(par, r * kk, |e| fwd(a, e));
    let tb = par_map(par, kk * c, |e| fwd(b, e));
    // pointwise products by blocks of points: per point a small dense r x K by K x c product with u128 lazy
    // accumulation (16 products of plain values < q^2 < 2^124 per reduction)
    // pointwise sums over the inner index per output entry, u128 lazy (15 products of plain values < q^2 < 2^124
    // per reduction), then the inverse transform
    let res = par_map(par, r * c, |e| {
        let (i, j) = (e / c, e % c);
        let mut acc = vec![0u128; t];
        let mut cnt = 0;
        for l in 0..kk {
            let (x, y) = (&ta[i * kk + l], &tb[l * c + j]);
            for ((z, &u), &v) in acc.iter_mut().zip(x).zip(y) {
                *z += u as u128 * v as u128;
            }
            cnt += 1;
            if cnt == 15 && l + 1 < kk {
                for z in acc.iter_mut() {
                    *z = pl.reduce128(*z) as u128;
                }
                cnt = 0;
            }
        }
        let mut v: Vec<u64> = acc.iter().map(|&z| pl.reduce128(z)).collect();
        pl.inverse_plain(&mut v);
        (0..n).map(|s| v[(lo + s) % t]).collect::<Vec<u64>>()
    });
    res.concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modp::field::{Barrett31, Mersenne61, Mont64};

    fn rnd(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    fn random<F: PrimeField>(f: &F, r: usize, c: usize, len: usize, seed: u64) -> PMat<F::Elem> {
        let mut s = seed | 1;
        let mut m = PMat::zeros(r, c, len, f.zero());
        for x in m.data.iter_mut() {
            *x = f.from_u64(rnd(&mut s));
        }
        m
    }

    fn all_max<F: PrimeField>(f: &F, r: usize, c: usize, len: usize) -> PMat<F::Elem> {
        let mut m = PMat::zeros(r, c, len, f.zero());
        let v = f.from_u64(f.modulus() - 1);
        m.data.fill(v);
        m
    }

    fn check<F: PrimeField>(f: &F, a: &PMat<F::Elem>, b: &PMat<F::Elem>) {
        let full = a.len + b.len - 1;
        let school = MulCfg {
            kara_from: usize::MAX,
            ntt_from: usize::MAX,
            par: false,
        };
        let want = mul_range(f, a, b, 0, full, &school);
        let short = a.len.min(b.len);
        for (kf, nf) in [
            (2, usize::MAX),
            (short, usize::MAX),
            (short + 1, usize::MAX),
            (usize::MAX, short),
            (2, 1),
        ] {
            for par in [false, true] {
                let cfg = MulCfg {
                    kara_from: kf,
                    ntt_from: nf,
                    par,
                };
                assert_eq!(mul_range(f, a, b, 0, full, &cfg), want, "kf {kf} nf {nf}");
                // a middle range
                let lo = full / 3;
                let hi = (2 * full / 3).max(lo + 1);
                assert_eq!(
                    mul_range(f, a, b, lo, hi, &cfg),
                    want.slice(lo, hi, f.zero()),
                    "middle kf {kf} nf {nf}"
                );
            }
        }
    }

    #[test]
    fn products_agree_with_schoolbook() {
        let b31 = Barrett31::new(2_147_483_647).unwrap();
        let b3 = Barrett31::new(3).unwrap();
        let m61 = Mersenne61;
        let mn = Mont64::new((1u64 << 62) - 57).unwrap();
        let mbig = Mont64::new(9_223_372_036_854_775_783).unwrap();
        let friendly = Barrett31::new(998_244_353).unwrap();
        let mut seed = 7u64;
        for &(r, k, c) in &[(1, 1, 1), (2, 3, 2), (3, 5, 4)] {
            for &(la, lb) in &[
                (1, 1),
                (2, 3),
                (7, 7),
                (31, 32),
                (32, 33),
                (33, 17),
                (64, 65),
                (100, 40),
            ] {
                seed += 1;
                check(
                    &b31,
                    &random(&b31, r, k, la, seed),
                    &random(&b31, k, c, lb, seed + 9),
                );
                check(
                    &b3,
                    &random(&b3, r, k, la, seed),
                    &random(&b3, k, c, lb, seed + 9),
                );
                check(
                    &m61,
                    &random(&m61, r, k, la, seed),
                    &random(&m61, k, c, lb, seed + 9),
                );
                check(
                    &mn,
                    &random(&mn, r, k, la, seed),
                    &random(&mn, k, c, lb, seed + 9),
                );
                check(
                    &mbig,
                    &random(&mbig, r, k, la, seed),
                    &random(&mbig, k, c, lb, seed + 9),
                );
                check(
                    &friendly,
                    &random(&friendly, r, k, la, seed),
                    &random(&friendly, k, c, lb, seed + 9),
                );
            }
        }
        // the CRT bound: all entries p - 1 at the largest inner dimension in use (2b = 128)
        let a = all_max(&mbig, 1, 128, 300);
        let b = all_max(&mbig, 128, 1, 300);
        check(&mbig, &a, &b);
        let a = all_max(&m61, 1, 128, 257);
        let b = all_max(&m61, 128, 1, 256);
        check(&m61, &a, &b);
    }

    #[test]
    fn trim_and_slice() {
        let f = Barrett31::new(7).unwrap();
        let mut m = PMat::zeros(2, 2, 5, f.zero());
        m.entry_mut(1, 0)[2] = f.one();
        m.trim(f.zero());
        assert_eq!(m.len, 3);
        assert_eq!(m.entry(1, 0), &[0, 0, 1]);
        let z = PMat::zeros(1, 1, 4, f.zero());
        let mut z2 = z.clone();
        z2.trim(f.zero());
        assert_eq!(z2.len, 1);
    }
}
