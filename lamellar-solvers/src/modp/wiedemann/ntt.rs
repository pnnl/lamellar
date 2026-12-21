//! Exact number-theoretic transforms for polynomial-matrix products mod `p` (design note
//! `LAMELLAR-SOLVERS-MODP-BM-DESIGN.md` §3.3).
//!
//! `p = 2^61 - 1` has no large 2-power roots of unity, so a product of canonical residues is computed exactly over
//! the integers, modulo two or three NTT-friendly primes below `2^62`, and reconstructed by Garner's CRT. An entry of
//! a `K`-term product of polynomials of lengths `la <= lb` is an integer in `[0, K la (p-1)^2]`; the reconstruction is
//! exact when the product of the primes exceeds that bound ([`primes_for`] checks it). When `p` itself is
//! NTT-friendly (`p < 2^62`, `2^k | p - 1` with `2^k` at least the transform length), one transform mod `p` is used.
//!
//! Arithmetic: Montgomery form with `R = 2^64` for the twiddles; data stay in plain residues `0..q` (a plain value
//! times a Montgomery twiddle is plain). Forward: Gentleman-Sande decimation in frequency, natural order in,
//! bit-reversed out. Inverse: Cooley-Tukey decimation in time, bit-reversed in, natural out. No bit reversal pass.

/// The three NTT primes: `4087 * 2^50 + 1`, `2019 * 2^51 + 1`, `501 * 2^53 + 1` (all below `2^62`), with a
/// primitive root each.
pub(crate) const NTT_PRIMES: [(u64, u64); 3] = [
    (4_601_552_919_265_804_289, 3),
    (4_546_383_823_830_515_713, 10),
    (4_512_606_826_625_236_993, 7),
];

/// Largest transform length the three primes support (`2^50`).
pub(crate) const MAX_LOG_LEN: u32 = 50;

/// Transform blocks of at most this many values (32 KiB, the L1 data cache) run stage by stage.
const BLOCK: usize = 1 << 12;

/// Arithmetic modulo one odd prime `q < 2^62`, Montgomery with `R = 2^64`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Modq {
    pub(crate) q: u64,
    /// `-q^{-1} mod 2^64`
    qneg_inv: u64,
    /// `R^2 mod q`
    r2: u64,
    /// `6q > 2^64`: any `u64` is below `6q`, so [`Self::red64`] needs only three conditional subtractions
    big: bool,
}

impl Modq {
    pub(crate) fn new(q: u64) -> Self {
        debug_assert!(q % 2 == 1 && q < (1 << 62));
        // Newton iteration for q^{-1} mod 2^64
        let mut inv: u64 = 1;
        for _ in 0..7 {
            inv = inv.wrapping_mul(2u64.wrapping_sub(q.wrapping_mul(inv)));
        }
        let r = ((1u128 << 64) % q as u128) as u64;
        let r2 = ((r as u128 * r as u128) % q as u128) as u64;
        Self {
            q,
            qneg_inv: inv.wrapping_neg(),
            r2,
            big: q > u64::MAX / 6,
        }
    }

    /// `x mod q` for any `x < 2^64` (no division for the NTT primes, which are above `2^64 / 6`).
    #[inline(always)]
    pub(crate) fn red64(&self, x: u64) -> u64 {
        if self.big {
            // x < 6q: subtract 2q (< 2^63) twice, then q
            let q2 = self.q << 1;
            let x = x.min(x.wrapping_sub(q2));
            let x = x.min(x.wrapping_sub(q2));
            x.min(x.wrapping_sub(self.q))
        } else {
            x % self.q
        }
    }

    /// `t mod q` for any `t < 2^128`, without division: `hi 2^64 = hi R = mmul(hi, R^2)`, which is a valid
    /// Montgomery product because `hi < 2^64` and `R^2 mod q < q`, so `hi (R^2 mod q) < q 2^64`.
    #[inline(always)]
    pub(crate) fn reduce128(&self, t: u128) -> u64 {
        self.add(self.mmul((t >> 64) as u64, self.r2), self.red64(t as u64))
    }

    /// A value congruent to `t` mod `q` and below `q + 2^64`: after it, 16 more products of residues below `q` still
    /// fit in a `u128` (`q < 2^62`, so `2^64 + q + 16 (q-1)^2 < 2^128`).
    #[inline(always)]
    pub(crate) fn fold(&self, t: u128) -> u128 {
        self.mmul((t >> 64) as u64, self.r2) as u128 + (t as u64) as u128
    }

    #[inline(always)]
    fn redc(&self, t: u128) -> u64 {
        // t < q * 2^64, so the result is < 2q
        let m = (t as u64).wrapping_mul(self.qneg_inv);
        let u = ((t + m as u128 * self.q as u128) >> 64) as u64;
        // branch-free: u - q wraps above u unless u >= q
        u.min(u.wrapping_sub(self.q))
    }

    /// `a b R^{-1} mod q` for `a, b < q`.
    #[inline(always)]
    pub(crate) fn mmul(&self, a: u64, b: u64) -> u64 {
        self.redc(a as u128 * b as u128)
    }

    /// The Montgomery form `a R mod q`.
    #[inline(always)]
    pub(crate) fn mont(&self, a: u64) -> u64 {
        self.mmul(a % self.q, self.r2)
    }

    /// `a + b mod q` for `a, b < q` (branch-free: the transforms see random data).
    #[inline(always)]
    pub(crate) fn add(&self, a: u64, b: u64) -> u64 {
        let s = a + b;
        s.min(s.wrapping_sub(self.q))
    }

    /// `a - b mod q` for `a, b < q` (branch-free).
    #[inline(always)]
    pub(crate) fn sub(&self, a: u64, b: u64) -> u64 {
        let d = a.wrapping_sub(b);
        d.min(d.wrapping_add(self.q))
    }

    /// Plain `a b mod q`.
    pub(crate) fn mul(&self, a: u64, b: u64) -> u64 {
        self.mmul(self.mont(a), b % self.q)
    }

    pub(crate) fn pow(&self, a: u64, mut e: u64) -> u64 {
        let (mut r, mut b) = (1u64, a % self.q);
        while e > 0 {
            if e & 1 == 1 {
                r = self.mul(r, b);
            }
            b = self.mul(b, b);
            e >>= 1;
        }
        r
    }

    pub(crate) fn inv(&self, a: u64) -> u64 {
        self.pow(a, self.q - 2)
    }
}

/// Twiddle tables for one prime and one length `T = 2^k`: `fw[h + j] = w_{2h}^j` and `iv[h + j] = w_{2h}^{-j}`
/// (Montgomery form) for `h = 1, 2, .., T/2`, `j < h`, and the final scale.
pub(crate) struct Plan {
    pub(crate) m: Modq,
    pub(crate) len: usize,
    fw: Vec<u64>,
    iv: Vec<u64>,
    /// Montgomery form of `T^{-1} R`: `mmul(x, scale) = x T^{-1} R`, which undoes the inverse's factor `T` and
    /// one pointwise `R^{-1}`.
    #[cfg_attr(not(test), allow(dead_code))]
    scale: u64,
    /// Montgomery form of `T^{-1}`: `mmul(x, scale_plain) = x T^{-1}` (for plain pointwise sums).
    scale_plain: u64,
}

impl Plan {
    /// `w` must have order exactly `len` mod `q`.
    pub(crate) fn new(q: u64, w: u64, len: usize) -> Self {
        let m = Modq::new(q);
        let mut fw = vec![0u64; len.max(2)];
        let mut iv = vec![0u64; len.max(2)];
        let winv = m.inv(w);
        let mut h = 1;
        while h < len {
            // w_{2h} = w^(len / 2h)
            let e = (len / (2 * h)) as u64;
            let (wh, wih) = (m.mont(m.pow(w, e)), m.mont(m.pow(winv, e)));
            let (mut a, mut b) = (m.mont(1), m.mont(1));
            for j in 0..h {
                fw[h + j] = a;
                iv[h + j] = b;
                a = m.mmul(a, wh);
                b = m.mmul(b, wih);
            }
            h *= 2;
        }
        let tinv = m.inv(len as u64 % q);
        let r = ((1u128 << 64) % q as u128) as u64;
        let scale = m.mont(m.mul(tinv, r));
        let scale_plain = m.mont(tinv);
        Self {
            m,
            len,
            fw,
            iv,
            scale,
            scale_plain,
        }
    }

    /// The plan for NTT prime `idx` of [`NTT_PRIMES`] and length `len` (a power of two, at most `2^50`).
    pub(crate) fn for_prime(idx: usize, len: usize) -> Self {
        let (q, g) = NTT_PRIMES[idx];
        let w = Modq::new(q).pow(g, (q - 1) / len as u64);
        Self::new(q, w, len)
    }

    /// Forward transform in place (plain residues in `0..q`; output in bit-reversed order).
    ///
    /// Stage `h` uses only the table of `w_{2h}`, which does not depend on the transform length, so the stages can
    /// run depth first: one stage over the whole vector, then each half recursively, down to [`BLOCK`] values (in
    /// L1), where they run stage by stage. The butterflies, and so the result, are those of the stage-by-stage order.
    pub(crate) fn forward(&self, a: &mut [u64]) {
        debug_assert_eq!(a.len(), self.len);
        self.fwd_rec(a);
    }

    fn fwd_rec(&self, a: &mut [u64]) {
        let n = a.len();
        if n <= BLOCK {
            let mut h = n / 2;
            while h >= 1 {
                for blk in a.chunks_exact_mut(2 * h) {
                    self.fwd_stage(blk);
                }
                h /= 2;
            }
            return;
        }
        self.fwd_stage(a);
        let (lo, hi) = a.split_at_mut(n / 2);
        self.fwd_rec(lo);
        self.fwd_rec(hi);
    }

    /// One Gentleman-Sande stage over a block of `2h` values.
    #[inline(always)]
    fn fwd_stage(&self, blk: &mut [u64]) {
        let m = &self.m;
        let h = blk.len() / 2;
        let (lo, hi) = blk.split_at_mut(h);
        let tw = &self.fw[h..2 * h];
        for ((x, y), &w) in lo.iter_mut().zip(hi.iter_mut()).zip(tw) {
            let (u, v) = (*x, *y);
            *x = m.add(u, v);
            *y = m.mmul(m.sub(u, v), w);
        }
    }

    /// Inverse transform in place (bit-reversed in, natural out), with the final scale (see `scale`).
    #[cfg(test)]
    pub(crate) fn inverse(&self, a: &mut [u64]) {
        self.inverse_with(a, self.scale);
    }

    fn inverse_with(&self, a: &mut [u64], scale: u64) {
        let m = &self.m;
        debug_assert_eq!(a.len(), self.len);
        self.inv_rec(a);
        for x in a.iter_mut() {
            *x = m.mmul(*x, scale);
        }
    }

    /// The inverse stages depth first (the mirror of [`Self::fwd_rec`]): both halves, then the combining stage.
    fn inv_rec(&self, a: &mut [u64]) {
        let n = a.len();
        if n <= BLOCK {
            let mut h = 1;
            while h < n {
                for blk in a.chunks_exact_mut(2 * h) {
                    self.inv_stage(blk);
                }
                h *= 2;
            }
            return;
        }
        let (lo, hi) = a.split_at_mut(n / 2);
        self.inv_rec(lo);
        self.inv_rec(hi);
        self.inv_stage(a);
    }

    /// One Cooley-Tukey stage over a block of `2h` values.
    #[inline(always)]
    fn inv_stage(&self, blk: &mut [u64]) {
        let m = &self.m;
        let h = blk.len() / 2;
        let (lo, hi) = blk.split_at_mut(h);
        let tw = &self.iv[h..2 * h];
        for ((x, y), &w) in lo.iter_mut().zip(hi.iter_mut()).zip(tw) {
            let u = *x;
            let t = m.mmul(*y, w);
            *x = m.add(u, t);
            *y = m.sub(u, t);
        }
    }

    /// [`Self::inverse`] for plain pointwise products (no `R^{-1}` to undo): scales by `T^{-1}` only.
    pub(crate) fn inverse_plain(&self, a: &mut [u64]) {
        self.inverse_with(a, self.scale_plain);
    }

    /// `acc += a * b` pointwise (transform domain; the `R^{-1}` is removed by the inverse's scale).
    #[cfg(test)]
    pub(crate) fn mul_acc(&self, acc: &mut [u64], a: &[u64], b: &[u64]) {
        let m = &self.m;
        for ((c, &x), &y) in acc.iter_mut().zip(a).zip(b) {
            *c = m.add(*c, m.mmul(x, y));
        }
    }
}

/// A root of unity of order exactly `len = 2^k` mod the prime `p`, if `p < 2^62` and `2^k | p - 1` (found without
/// factoring `p - 1`: `a^((p-1)/2^k)` has order `2^k` iff its `2^(k-1)`-th power is `-1`).
pub(crate) fn direct_root(p: u64, len: usize) -> Option<u64> {
    if !(3..(1 << 62)).contains(&p) || len < 2 || !(p - 1).is_multiple_of(len as u64) {
        return None;
    }
    let m = Modq::new(p);
    let e = (p - 1) / len as u64;
    (2u64..200).find_map(|a| {
        let w = m.pow(a, e);
        (m.pow(w, len as u64 / 2) == p - 1).then_some(w)
    })
}

/// How many of the NTT primes make the reconstruction exact when every reconstructed integer is a sum of at most
/// `terms` products of residues in `0..p`: the smallest `k` with `prod q_i > terms (p-1)^2`. `None` if even three
/// do not suffice (never for `p < 2^63` and `terms < 2^59`).
///
/// For a `K`-term product of polynomials of lengths `la`, `lb` without wrap-around, `terms = K min(la, lb)`; a
/// cyclic transform of length `T` that folds coefficients onto each other multiplies it (see `pmat`).
pub(crate) fn primes_for(p: u64, terms: u128) -> Option<usize> {
    // bound = terms * (p-1)^2 as a 4-limb integer; compare with the prime products
    let pm1 = (p - 1) as u128;
    let sq = pm1 * pm1; // < 2^126
    if terms >> 64 != 0 {
        return None;
    }
    let bound = mul_u128(sq, terms); // 256-bit (hi, lo)
    let mut prod: (u128, u128) = (0, 1);
    for (k, &(q, _)) in NTT_PRIMES.iter().enumerate() {
        prod = mul_256_u64(prod, q)?;
        if k >= 1 && prod > bound {
            return Some(k + 1);
        }
    }
    None
}

/// `a * b` as (hi, lo) 128-bit halves.
fn mul_u128(a: u128, b: u128) -> (u128, u128) {
    let (a0, a1) = (a as u64 as u128, a >> 64);
    let (b0, b1) = (b as u64 as u128, b >> 64);
    let p00 = a0 * b0;
    let p01 = a0 * b1;
    let p10 = a1 * b0;
    let p11 = a1 * b1;
    let mid = (p00 >> 64) + (p01 as u64 as u128) + (p10 as u64 as u128);
    let lo = (p00 as u64 as u128) | (mid << 64);
    let hi = p11 + (p01 >> 64) + (p10 >> 64) + (mid >> 64);
    (hi, lo)
}

fn mul_256_u64(x: (u128, u128), q: u64) -> Option<(u128, u128)> {
    let (hi, lo) = x;
    let (lh, ll) = mul_u128(lo, q as u128);
    let (hh, hl) = mul_u128(hi, q as u128);
    if hh != 0 {
        return None;
    }
    let hi2 = hl.checked_add(lh)?;
    Some((hi2, ll))
}

/// Garner reconstruction of residues mod the first `k` NTT primes into the integer `c` and its residue mod `p`.
pub(crate) struct Crt {
    #[cfg_attr(not(test), allow(dead_code))]
    k: usize,
    m: [Modq; 3],
    /// q1^{-1} mod q2, (q1 q2)^{-1} mod q3, q1 mod q3 (plain)
    i12: u64,
    i123: u64,
    q1_mod_q3: u64,
    /// q1 mod p, q1 q2 mod p
    c1: u64,
    c2: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    p: u64,
}

impl Crt {
    pub(crate) fn new(k: usize, p: u64) -> Self {
        let m = [
            Modq::new(NTT_PRIMES[0].0),
            Modq::new(NTT_PRIMES[1].0),
            Modq::new(NTT_PRIMES[2].0),
        ];
        let (q1, q2) = (NTT_PRIMES[0].0, NTT_PRIMES[1].0);
        let i12 = m[1].inv(q1 % q2);
        let q1q2_mod_q3 = m[2].mul(q1 % m[2].q, q2 % m[2].q);
        let i123 = m[2].inv(q1q2_mod_q3);
        let c1 = q1 % p;
        let c2 = ((q1 as u128 * q2 as u128) % p as u128) as u64;
        Self {
            k,
            m,
            i12,
            i123,
            q1_mod_q3: q1 % m[2].q,
            c1,
            c2,
            p,
        }
    }

    /// `c mod p` from `r[i] = c mod q_i`, `0 <= c < prod q_i`.
    #[cfg(test)]
    pub(crate) fn reconstruct(&self, r: [u64; 3]) -> u64 {
        let a0 = r[0];
        let a1 = self.m[1].mul(self.m[1].sub(r[1], a0 % self.m[1].q), self.i12);
        let mut acc = a0 as u128 + a1 as u128 * self.c1 as u128;
        if self.k == 3 {
            let q3 = &self.m[2];
            // r3 - a0 - a1 q1 mod q3
            let t = q3.sub(q3.sub(r[2], a0 % q3.q), q3.mul(a1 % q3.q, self.q1_mod_q3));
            let a2 = q3.mul(t, self.i123);
            acc += a2 as u128 * self.c2 as u128;
        }
        (acc % self.p as u128) as u64
    }
}

/// [`Crt`] with the result formed in the field (no 128-bit division): `c = a0 + a1 q1 + a2 q1 q2`, so `c mod p =
/// a0 + a1 (q1 mod p) + a2 (q1 q2 mod p)` in `F_p`, the same residue as [`Crt::reconstruct`]. The Garner digits use
/// Montgomery constants (one `redc` per multiplication) and [`Modq::red64`].
pub(crate) struct CrtField<E> {
    k: usize,
    m: [Modq; 3],
    /// Montgomery forms of `q1^{-1} mod q2`, `(q1 q2)^{-1} mod q3`, `q1 mod q3`
    i12: u64,
    i123: u64,
    q1_q3: u64,
    /// `q1 mod p`, `q1 q2 mod p` in the field
    c1: E,
    c2: E,
}

impl<E: Copy> CrtField<E> {
    pub(crate) fn new<F: crate::modp::field::PrimeField<Elem = E>>(f: &F, k: usize) -> Self {
        let c = Crt::new(k, f.modulus());
        Self {
            k,
            m: c.m,
            i12: c.m[1].mont(c.i12),
            i123: c.m[2].mont(c.i123),
            q1_q3: c.m[2].mont(c.q1_mod_q3),
            c1: f.from_u64(c.c1),
            c2: f.from_u64(c.c2),
        }
    }

    /// `c mod p` from `r[i] = c mod q_i` (`i < k`), `0 <= c < prod q_i`.
    #[inline(always)]
    pub(crate) fn reconstruct<F: crate::modp::field::PrimeField<Elem = E>>(
        &self,
        f: &F,
        r: [u64; 3],
    ) -> E {
        let a0 = r[0];
        let q2 = &self.m[1];
        let a1 = q2.mmul(q2.sub(r[1], q2.red64(a0)), self.i12);
        let mut v = f.add(f.from_u64(a0), f.mul(f.from_u64(a1), self.c1));
        if self.k == 3 {
            let q3 = &self.m[2];
            let t = q3.sub(
                q3.sub(r[2], q3.red64(a0)),
                q3.mmul(q3.red64(a1), self.q1_q3),
            );
            let a2 = q3.mmul(t, self.i123);
            v = f.add(v, f.mul(f.from_u64(a2), self.c2));
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schoolbook(a: &[u64], b: &[u64], q: u64) -> Vec<u64> {
        let mut r = vec![0u128; a.len() + b.len() - 1];
        for (i, &x) in a.iter().enumerate() {
            for (j, &y) in b.iter().enumerate() {
                r[i + j] = (r[i + j] + x as u128 * y as u128) % q as u128;
            }
        }
        r.into_iter().map(|v| v as u64).collect()
    }

    #[test]
    fn roots_have_the_stated_order() {
        for (i, &(q, g)) in NTT_PRIMES.iter().enumerate() {
            let m = Modq::new(q);
            let k = (q - 1).trailing_zeros();
            assert!(k >= MAX_LOG_LEN, "prime {i}");
            let w = m.pow(g, (q - 1) >> k);
            assert_eq!(m.pow(w, 1u64 << (k - 1)), q - 1, "prime {i}");
            assert_eq!(m.pow(w, 1u64 << k), 1);
            // Montgomery round trip
            let x = 123_456_789_012_345u64 % q;
            assert_eq!(m.mmul(m.mont(x), 1), x);
        }
    }

    #[test]
    fn transform_round_trip_and_convolution() {
        let mut s = 0x1234_5678_9abc_def0u64;
        let mut rnd = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for idx in 0..3 {
            for lg in [1usize, 2, 3, 5, 8] {
                let n = 1 << lg;
                let pl = Plan::for_prime(idx, n);
                let q = pl.m.q;
                let a: Vec<u64> = (0..n / 2).map(|_| rnd() % q).collect();
                let b: Vec<u64> = (0..n / 2).map(|_| rnd() % q).collect();
                let mut fa = a.clone();
                fa.resize(n, 0);
                let mut fb = b.clone();
                fb.resize(n, 0);
                pl.forward(&mut fa);
                pl.forward(&mut fb);
                let mut acc = vec![0u64; n];
                pl.mul_acc(&mut acc, &fa, &fb);
                pl.inverse(&mut acc);
                let want = schoolbook(&a, &b, q);
                assert_eq!(&acc[..want.len()], &want[..], "prime {idx} len {n}");
            }
        }
    }

    #[test]
    fn direct_roots() {
        // 998244353 = 119 * 2^23 + 1
        let w = direct_root(998_244_353, 1 << 20).unwrap();
        let m = Modq::new(998_244_353);
        assert_eq!(m.pow(w, 1 << 19), 998_244_352);
        assert!(direct_root((1u64 << 61) - 1, 4).is_none());
    }

    #[test]
    fn crt_bounds_and_reconstruction() {
        let p61 = (1u64 << 61) - 1;
        assert_eq!(primes_for(p61, 128 << 30), Some(3));
        assert_eq!(primes_for(2_147_483_647, 128 << 30), Some(2));
        let pbig = 9_223_372_036_854_775_783u64; // a prime near 2^63
        assert_eq!(primes_for(pbig, 128 << 50), Some(3));
        assert_eq!(primes_for(pbig, 1 << 70), None);
        // c = 0, c = Q - 1 and a random c below Q, against u128/manual arithmetic
        let q: Vec<u64> = NTT_PRIMES.iter().map(|x| x.0).collect();
        let crt = Crt::new(3, p61);
        assert_eq!(crt.reconstruct([0, 0, 0]), 0);
        let r = [q[0] - 1, q[1] - 1, q[2] - 1]; // c = Q - 1
        // Q mod p
        let qmodp =
            ((q[0] as u128 * q[1] as u128) % p61 as u128 * q[2] as u128 % p61 as u128) as u64;
        assert_eq!(crt.reconstruct(r), (qmodp + p61 - 1) % p61);
        // c = x * y with x, y < 2^90 (fits in Q)
        let x: u128 = (1u128 << 89) + 12345;
        let y: u128 = (1u128 << 90) - 777;
        let (hi, lo) = mul_u128(x, y);
        // (hi 2^128 + lo) mod m by 64-bit limbs (each partial product < 2^127)
        let rm = |m: u64| -> u64 {
            let m = m as u128;
            let mut r: u128 = 0;
            for limb in [(hi >> 64), hi as u64 as u128, (lo >> 64), lo as u64 as u128] {
                r = (((r << 32) % m) << 32) % m;
                r = (r + limb % m) % m;
            }
            r as u64
        };
        let r = [rm(q[0]), rm(q[1]), rm(q[2])];
        assert_eq!(crt.reconstruct(r), rm(p61));
    }
}
