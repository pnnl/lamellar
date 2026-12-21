//! Prime fields `Z/p` with a modulus fixed at construction: [`Barrett31`] (odd `p < 2^31`), [`Mont64`] (odd
//! `p < 2^63`, Montgomery form) and [`Mersenne61`] (`p = 2^61 - 1`, special form), with lazy-reduction accumulators,
//! a deterministic primality test, seeded prime choice and a layout-independent [`Sampler`].
//!
//! # Lazy reduction (corrected bounds, design review M1)
//!
//! Each field has two accumulators of different scales, which must never be mixed in one `Acc`:
//!
//! - **products** of two elements ([`PrimeField::acc_mul_add`], reduced by [`PrimeField::acc_reduce`]), at most
//!   [`PrimeField::lazy_terms`] terms between two reductions;
//! - **small signed multiples** `c * a` of one element ([`PrimeField::acc_add_small`], reduced by
//!   [`PrimeField::acc_reduce_small`]), at most [`PrimeField::lazy_terms_small`]`(C)` terms with `|c| <= C`.
//!
//! | Field | Acc | Constraint | `lazy_terms` | `lazy_terms_small(C)` |
//! |---|---|---|---|---|
//! | `Barrett31` | u64 | sum < 2^64 | `floor((2^64 - 1) / (p - 1)^2)` | `floor((2^64 - 1) / (C (p - 1)))` |
//! | `Mersenne61` | u128 | sum < 2^128 | `floor((2^128 - 1) / (p - 1)^2)` = 64 | `floor((2^128 - 1) / (C (p - 1)))` |
//! | `Mont64` | u128 | REDC precondition `t < p * 2^64` | `floor(2^64 / p) - 1` (7 at 2^61 - 1, 3 at 2^62 - 57, 1 near 2^63) | `floor(2^64 / C) - 1` |
//!
//! The `Mont64` product count is conservative: products of stored values are at most `(p - 1)^2`, so the exact
//! crossing count is `ceil(p 2^64 / (p - 1)^2)` (9, 5 and 3 for the three primes above); the tests check both the
//! stated count and the crossing.
//!
//! For `Mont64` the two scales differ: a product accumulator holds `(sum a b) R^2` and REDC gives the Montgomery form
//! `(sum a b) R`; a small accumulator holds `(sum c a) R` and REDC gives the *canonical* residue, so
//! `acc_reduce_small = REDC(REDC(t) * (R^2 mod p))`. For `Barrett31` and `Mersenne61` both accumulators share one
//! scale. A negative coefficient adds `|c| * (p - a)` (the representation of `-a`), so accumulators stay unsigned.
//!
//! # Invariants every field guarantees (tested)
//!
//! - the element 0 is the bit pattern 0;
//! - every element has a unique representation (no unreduced value escapes `add`, `mul`, `acc_reduce`,
//!   `acc_reduce_small`), so equal elements have equal bits;
//! - [`PrimeField::to_canonical`] is the residue in `0..p`.

#![forbid(unsafe_code)]

use std::fmt;

pub(crate) mod sealed {
    /// Seals [`super::PrimeField`] (the closed set of 0.1).
    pub trait Sealed {}
}

/// Errors of field construction and prime choice.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldError {
    /// The modulus is not prime.
    NotPrime(u64),
    /// The modulus is outside the field type's range.
    OutOfRange {
        /// the modulus given
        p: u64,
        /// the largest modulus (exclusive) of the type
        max: u64,
    },
    /// [`seeded_prime`] found no (or not enough) primes in the range.
    NoPrimeInRange,
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FieldError::NotPrime(p) => write!(f, "{p} is not prime"),
            FieldError::OutOfRange { p, max } => {
                write!(
                    f,
                    "modulus {p} out of range (need an odd prime below {max})"
                )
            }
            FieldError::NoPrimeInRange => write!(f, "no prime in the range"),
        }
    }
}

impl std::error::Error for FieldError {}

/// A prime field `Z/p` with a modulus fixed at construction. Elements are stored as `Self::Elem` in an
/// implementation-defined representation (canonical residue, or Montgomery form). See the
/// [module documentation](self) for the invariants and the lazy-reduction bounds.
///
/// Sealed in 0.1: [`Barrett31`], [`Mont64`] and [`Mersenne61`] are the closed set.
pub trait PrimeField: Copy + Send + Sync + fmt::Debug + sealed::Sealed + 'static {
    /// `u32` for `p < 2^31`, `u64` otherwise.
    type Elem: Copy
        + Eq
        + Ord
        + std::hash::Hash
        + Default
        + Send
        + Sync
        + fmt::Debug
        + crate::sparse::SparseValue
        + 'static;
    /// Accumulator for lazy reduction: `u64` for `p < 2^31`, `u128` for larger `p`.
    type Acc: Copy + Send + Sync + fmt::Debug;

    /// The prime `p`.
    fn modulus(&self) -> u64;
    /// The element 0 (bit pattern 0).
    fn zero(&self) -> Self::Elem;
    /// The element 1.
    fn one(&self) -> Self::Elem;
    /// The element `x mod p`.
    #[allow(clippy::wrong_self_convention)]
    fn from_u64(&self, x: u64) -> Self::Elem;
    /// The element `x mod p` for a signed `x`.
    #[allow(clippy::wrong_self_convention)]
    fn from_i64(&self, x: i64) -> Self::Elem;
    /// The residue in `0..p`.
    fn to_canonical(&self, a: Self::Elem) -> u64;
    /// `out[i] = to_canonical(a[i])`: internal form to canonical residues, for results and persisted data.
    ///
    /// # Panics
    /// If the lengths differ.
    fn to_canonical_slice(&self, a: &[Self::Elem], out: &mut [u64]) {
        assert_eq!(a.len(), out.len(), "to_canonical_slice: lengths differ");
        for (o, &x) in out.iter_mut().zip(a) {
            *o = self.to_canonical(x);
        }
    }
    /// `out[i] = from_u64(a[i])`: canonical data (any `u64`, reduced mod `p`) to the internal form, for an
    /// operator input.
    ///
    /// # Panics
    /// If the lengths differ.
    #[allow(clippy::wrong_self_convention)]
    fn from_canonical_slice(&self, a: &[u64], out: &mut [Self::Elem]) {
        assert_eq!(a.len(), out.len(), "from_canonical_slice: lengths differ");
        for (o, &x) in out.iter_mut().zip(a) {
            *o = self.from_u64(x);
        }
    }
    /// `a == 0`.
    fn is_zero(&self, a: Self::Elem) -> bool;
    /// `a + b`.
    fn add(&self, a: Self::Elem, b: Self::Elem) -> Self::Elem;
    /// `a - b`.
    fn sub(&self, a: Self::Elem, b: Self::Elem) -> Self::Elem;
    /// `-a`.
    fn neg(&self, a: Self::Elem) -> Self::Elem;
    /// `a * b`.
    fn mul(&self, a: Self::Elem, b: Self::Elem) -> Self::Elem;
    /// The inverse, `None` for zero. (Behaviour change from the application's `inv(0) == 0`.)
    fn inv(&self, a: Self::Elem) -> Option<Self::Elem> {
        if self.is_zero(a) {
            None
        } else {
            Some(self.pow(a, self.modulus() - 2))
        }
    }
    /// `a^e`.
    fn pow(&self, a: Self::Elem, mut e: u64) -> Self::Elem {
        let (mut r, mut b) = (self.one(), a);
        while e > 0 {
            if e & 1 == 1 {
                r = self.mul(r, b);
            }
            b = self.mul(b, b);
            e >>= 1;
        }
        r
    }

    /// The empty accumulator (either scale).
    fn acc_zero(&self) -> Self::Acc;
    /// `acc + a * b`, unreduced. At most [`Self::lazy_terms`] calls between two [`Self::acc_reduce`]s.
    fn acc_mul_add(&self, acc: Self::Acc, a: Self::Elem, b: Self::Elem) -> Self::Acc;
    /// Reduce a product accumulator to an element.
    fn acc_reduce(&self, acc: Self::Acc) -> Self::Elem;
    /// `acc + c * a` for a small signed integer `c`; a negative `c` adds `|c| * (p - a)`. At most
    /// [`Self::lazy_terms_small`]`(C)` calls between two [`Self::acc_reduce_small`]s, where `C >= |c|` for every `c`
    /// added.
    fn acc_add_small(&self, acc: Self::Acc, c: i32, a: Self::Elem) -> Self::Acc;
    /// Reduce a small-coefficient accumulator to an element.
    fn acc_reduce_small(&self, acc: Self::Acc) -> Self::Elem;
    /// Products per product accumulator, for this `p` (at least 1).
    fn lazy_terms(&self) -> u64;
    /// Small-coefficient terms per accumulator, given the largest `|c|` that will be added (callers pass the
    /// matrix's actual maximum, review M13). At least 1.
    fn lazy_terms_small(&self, max_abs_c: u32) -> u64;
}

fn check_prime(p: u64, max: u64) -> Result<(), FieldError> {
    if p < 3 || p >= max || p.is_multiple_of(2) {
        return Err(FieldError::OutOfRange { p, max });
    }
    if !is_prime_u64(p) {
        return Err(FieldError::NotPrime(p));
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------ Barrett31

/// Canonical residues mod an odd prime `p < 2^31`, Barrett reduction of 62-bit products. `Elem = u32`,
/// `Acc = u64`. Reproduces the reference kernel's arithmetic entry for entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Barrett31 {
    p: u64,
    /// floor(2^64 / p)
    m: u64,
}

impl sealed::Sealed for Barrett31 {}

impl Barrett31 {
    /// The field `Z/p` for an odd prime `p < 2^31` (primality checked).
    pub fn new(p: u64) -> Result<Self, FieldError> {
        check_prime(p, 1 << 31)?;
        Ok(Self {
            p,
            m: ((1u128 << 64) / p as u128) as u64,
        })
    }

    /// `x mod p` for any `x < 2^64`.
    #[inline(always)]
    fn reduce(&self, x: u64) -> u64 {
        let q = ((x as u128 * self.m as u128) >> 64) as u64;
        let r = x - q * self.p;
        if r >= self.p { r - self.p } else { r }
    }
}

impl PrimeField for Barrett31 {
    type Elem = u32;
    type Acc = u64;
    #[inline(always)]
    fn modulus(&self) -> u64 {
        self.p
    }
    #[inline(always)]
    fn zero(&self) -> u32 {
        0
    }
    #[inline(always)]
    fn one(&self) -> u32 {
        1
    }
    #[inline(always)]
    fn from_u64(&self, x: u64) -> u32 {
        self.reduce(x) as u32
    }
    #[inline(always)]
    fn from_i64(&self, x: i64) -> u32 {
        x.rem_euclid(self.p as i64) as u32
    }
    #[inline(always)]
    fn to_canonical(&self, a: u32) -> u64 {
        a as u64
    }
    #[inline(always)]
    fn is_zero(&self, a: u32) -> bool {
        a == 0
    }
    #[inline(always)]
    fn add(&self, a: u32, b: u32) -> u32 {
        let s = a as u64 + b as u64;
        (if s >= self.p { s - self.p } else { s }) as u32
    }
    #[inline(always)]
    fn sub(&self, a: u32, b: u32) -> u32 {
        if a >= b {
            a - b
        } else {
            (a as u64 + self.p - b as u64) as u32
        }
    }
    #[inline(always)]
    fn neg(&self, a: u32) -> u32 {
        if a == 0 {
            0
        } else {
            (self.p - a as u64) as u32
        }
    }
    #[inline(always)]
    fn mul(&self, a: u32, b: u32) -> u32 {
        self.reduce(a as u64 * b as u64) as u32
    }
    #[inline(always)]
    fn acc_zero(&self) -> u64 {
        0
    }
    #[inline(always)]
    fn acc_mul_add(&self, acc: u64, a: u32, b: u32) -> u64 {
        debug_assert!(acc.checked_add(a as u64 * b as u64).is_some());
        acc.wrapping_add(a as u64 * b as u64)
    }
    #[inline(always)]
    fn acc_reduce(&self, acc: u64) -> u32 {
        self.reduce(acc) as u32
    }
    #[inline(always)]
    fn acc_add_small(&self, acc: u64, c: i32, a: u32) -> u64 {
        let v = if c >= 0 { a } else { self.neg(a) };
        let t = c.unsigned_abs() as u64 * v as u64;
        debug_assert!(acc.checked_add(t).is_some());
        acc.wrapping_add(t)
    }
    #[inline(always)]
    fn acc_reduce_small(&self, acc: u64) -> u32 {
        self.reduce(acc) as u32
    }
    fn lazy_terms(&self) -> u64 {
        let q = (self.p - 1) * (self.p - 1);
        (u64::MAX / q).max(1)
    }
    fn lazy_terms_small(&self, max_abs_c: u32) -> u64 {
        if max_abs_c == 0 {
            return u64::MAX;
        }
        (u64::MAX / (max_abs_c as u64 * (self.p - 1))).max(1)
    }
}

// ------------------------------------------------------------------------------------------------ Mont64

/// Montgomery arithmetic (`R = 2^64`) mod an odd prime `p < 2^63`. `Elem = u64` in Montgomery form (`a R mod p`),
/// `Acc = u128`. Stores `+p^{-1} mod 2^64` and uses the subtractive REDC: `m = (t mod R) p^{-1} mod R`,
/// `u = (t - m p) / R`, add `p` if negative. Precondition `t < p R` (checked by a `debug_assert`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mont64 {
    p: u64,
    /// +p^{-1} mod 2^64
    pinv: u64,
    /// R mod p (the element 1)
    r1: u64,
    /// R^2 mod p
    r2: u64,
}

impl sealed::Sealed for Mont64 {}

impl Mont64 {
    /// The field `Z/p` for an odd prime `p < 2^63` (primality checked).
    pub fn new(p: u64) -> Result<Self, FieldError> {
        check_prime(p, 1 << 63)?;
        let mut pinv: u64 = 1; // Newton iteration: 6 steps double the correct bits 1 -> 64
        for _ in 0..6 {
            pinv = pinv.wrapping_mul(2u64.wrapping_sub(p.wrapping_mul(pinv)));
        }
        let r1 = ((1u128 << 64) % p as u128) as u64;
        let r2 = ((r1 as u128 * r1 as u128) % p as u128) as u64;
        Ok(Self { p, pinv, r1, r2 })
    }

    /// REDC: `t / R mod p` in `0..p`, for `t < p R`.
    #[inline(always)]
    fn redc(&self, t: u128) -> u64 {
        debug_assert!(t < (self.p as u128) << 64, "REDC precondition t < p * 2^64");
        let lo = t as u64;
        let hi = (t >> 64) as u64;
        let m = lo.wrapping_mul(self.pinv);
        let mp_hi = ((m as u128 * self.p as u128) >> 64) as u64;
        let (r, borrow) = hi.overflowing_sub(mp_hi);
        if borrow { r.wrapping_add(self.p) } else { r }
    }
}

impl PrimeField for Mont64 {
    type Elem = u64;
    type Acc = u128;
    #[inline(always)]
    fn modulus(&self) -> u64 {
        self.p
    }
    #[inline(always)]
    fn zero(&self) -> u64 {
        0
    }
    #[inline(always)]
    fn one(&self) -> u64 {
        self.r1
    }
    #[inline(always)]
    fn from_u64(&self, x: u64) -> u64 {
        self.redc((x % self.p) as u128 * self.r2 as u128)
    }
    #[inline(always)]
    fn from_i64(&self, x: i64) -> u64 {
        let r = x.rem_euclid(self.p as i64) as u64;
        self.redc(r as u128 * self.r2 as u128)
    }
    #[inline(always)]
    fn to_canonical(&self, a: u64) -> u64 {
        self.redc(a as u128)
    }
    #[inline(always)]
    fn is_zero(&self, a: u64) -> bool {
        a == 0
    }
    #[inline(always)]
    fn add(&self, a: u64, b: u64) -> u64 {
        let s = a + b; // a, b < p < 2^63
        if s >= self.p { s - self.p } else { s }
    }
    #[inline(always)]
    fn sub(&self, a: u64, b: u64) -> u64 {
        let (d, borrow) = a.overflowing_sub(b);
        if borrow { d.wrapping_add(self.p) } else { d }
    }
    #[inline(always)]
    fn neg(&self, a: u64) -> u64 {
        if a == 0 { 0 } else { self.p - a }
    }
    #[inline(always)]
    fn mul(&self, a: u64, b: u64) -> u64 {
        self.redc(a as u128 * b as u128)
    }
    #[inline(always)]
    fn acc_zero(&self) -> u128 {
        0
    }
    #[inline(always)]
    fn acc_mul_add(&self, acc: u128, a: u64, b: u64) -> u128 {
        acc + a as u128 * b as u128
    }
    #[inline(always)]
    fn acc_reduce(&self, acc: u128) -> u64 {
        self.redc(acc)
    }
    #[inline(always)]
    fn acc_add_small(&self, acc: u128, c: i32, a: u64) -> u128 {
        let v = if c >= 0 { a } else { self.neg(a) };
        acc + c.unsigned_abs() as u128 * v as u128
    }
    #[inline(always)]
    fn acc_reduce_small(&self, acc: u128) -> u64 {
        self.redc(self.redc(acc) as u128 * self.r2 as u128)
    }
    fn lazy_terms(&self) -> u64 {
        ((1u128 << 64) / self.p as u128 - 1).max(1) as u64
    }
    fn lazy_terms_small(&self, max_abs_c: u32) -> u64 {
        if max_abs_c == 0 {
            return u64::MAX;
        }
        ((1u128 << 64) / max_abs_c as u128 - 1).max(1) as u64
    }
}

// ------------------------------------------------------------------------------------------------ Mersenne61

/// `2^61 - 1`.
pub const P61: u64 = (1 << 61) - 1;

/// `p = 2^61 - 1` in special form: canonical residues, reduction by shift-and-add (`t mod p = (t & p) + (t >> 61)`,
/// folded until below `2^62`, then one conditional subtraction). `Elem = u64`, `Acc = u128`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mersenne61;

impl sealed::Sealed for Mersenne61 {}

impl Mersenne61 {
    #[inline(always)]
    fn reduce(t: u128) -> u64 {
        let p = P61 as u128;
        let r = (t & p) + (t >> 61); // < 2^61 + 2^67
        let r = (r & p) + (r >> 61); // < 2^61 + 2^7
        let r = r as u64;
        if r >= P61 { r - P61 } else { r }
    }
}

impl PrimeField for Mersenne61 {
    type Elem = u64;
    type Acc = u128;
    #[inline(always)]
    fn modulus(&self) -> u64 {
        P61
    }
    #[inline(always)]
    fn zero(&self) -> u64 {
        0
    }
    #[inline(always)]
    fn one(&self) -> u64 {
        1
    }
    #[inline(always)]
    fn from_u64(&self, x: u64) -> u64 {
        Self::reduce(x as u128)
    }
    #[inline(always)]
    fn from_i64(&self, x: i64) -> u64 {
        x.rem_euclid(P61 as i64) as u64
    }
    #[inline(always)]
    fn to_canonical(&self, a: u64) -> u64 {
        a
    }
    #[inline(always)]
    fn is_zero(&self, a: u64) -> bool {
        a == 0
    }
    #[inline(always)]
    fn add(&self, a: u64, b: u64) -> u64 {
        let s = a + b;
        if s >= P61 { s - P61 } else { s }
    }
    #[inline(always)]
    fn sub(&self, a: u64, b: u64) -> u64 {
        if a >= b { a - b } else { a + P61 - b }
    }
    #[inline(always)]
    fn neg(&self, a: u64) -> u64 {
        if a == 0 { 0 } else { P61 - a }
    }
    #[inline(always)]
    fn mul(&self, a: u64, b: u64) -> u64 {
        Self::reduce(a as u128 * b as u128)
    }
    #[inline(always)]
    fn acc_zero(&self) -> u128 {
        0
    }
    #[inline(always)]
    fn acc_mul_add(&self, acc: u128, a: u64, b: u64) -> u128 {
        debug_assert!(acc.checked_add(a as u128 * b as u128).is_some());
        acc.wrapping_add(a as u128 * b as u128)
    }
    #[inline(always)]
    fn acc_reduce(&self, acc: u128) -> u64 {
        Self::reduce(acc)
    }
    #[inline(always)]
    fn acc_add_small(&self, acc: u128, c: i32, a: u64) -> u128 {
        let v = if c >= 0 { a } else { self.neg(a) };
        let t = c.unsigned_abs() as u128 * v as u128;
        debug_assert!(acc.checked_add(t).is_some());
        acc.wrapping_add(t)
    }
    #[inline(always)]
    fn acc_reduce_small(&self, acc: u128) -> u64 {
        Self::reduce(acc)
    }
    fn lazy_terms(&self) -> u64 {
        let q = (P61 as u128 - 1) * (P61 as u128 - 1);
        (u128::MAX / q) as u64
    }
    fn lazy_terms_small(&self, max_abs_c: u32) -> u64 {
        if max_abs_c == 0 {
            return u64::MAX;
        }
        (u128::MAX / (max_abs_c as u128 * (P61 as u128 - 1))).min(u64::MAX as u128) as u64
    }
}

// ------------------------------------------------------------------------------------------------ primes

#[inline]
fn mulmod(a: u64, b: u64, n: u64) -> u64 {
    (a as u128 * b as u128 % n as u128) as u64
}

fn powmod(mut a: u64, mut e: u64, n: u64) -> u64 {
    let mut r = 1 % n;
    a %= n;
    while e > 0 {
        if e & 1 == 1 {
            r = mulmod(r, a, n);
        }
        a = mulmod(a, a, n);
        e >>= 1;
    }
    r
}

/// The Miller-Rabin bases: the first 12 primes, a proven deterministic set for every `n < 2^64` (Sorenson and
/// Webster 2017; review M14). Part of the documented contract.
pub const MR_BASES: [u64; 12] = [2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37];

/// Deterministic Miller-Rabin for all `u64` with the bases [`MR_BASES`].
pub fn is_prime_u64(n: u64) -> bool {
    if n < 2 {
        return false;
    }
    for &b in &MR_BASES {
        if n == b {
            return true;
        }
        if n.is_multiple_of(b) {
            return false;
        }
    }
    let s = (n - 1).trailing_zeros();
    let d = (n - 1) >> s;
    'bases: for &a in &MR_BASES {
        let mut x = powmod(a, d, n);
        if x == 1 || x == n - 1 {
            continue;
        }
        for _ in 1..s {
            x = mulmod(x, x, n);
            if x == n - 1 {
                continue 'bases;
            }
        }
        return false;
    }
    true
}

/// SplitMix64 finaliser.
#[inline]
pub(crate) fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
fn prf(seed: u64, stream: u64, i: u64, j: u64, ctr: u64) -> u64 {
    let mut h = mix64(seed ^ 0x6c61_6d65_6c6c_6172);
    h = mix64(h ^ stream);
    h = mix64(h ^ i);
    h = mix64(h ^ j.rotate_left(17));
    mix64(h ^ ctr.rotate_left(41))
}

/// The `k`-th prime (from 0) in `[lo, hi)` of a sequence determined by `seed`: reproducible prime choice for repeated
/// runs. Small ranges (at most 2^16 numbers) are enumerated and ordered by a seeded hash; larger ranges are sampled
/// (distinct primes, at most `2^20 (k + 1)` candidates). `Err(NoPrimeInRange)` if fewer than `k + 1` primes are found.
pub fn seeded_prime(seed: u64, k: u64, lo: u64, hi: u64) -> Result<u64, FieldError> {
    if hi <= lo {
        return Err(FieldError::NoPrimeInRange);
    }
    let w = hi - lo;
    if w <= 1 << 16 {
        let mut ps: Vec<u64> = (lo..hi).filter(|&x| is_prime_u64(x)).collect();
        ps.sort_by_key(|&x| (prf(seed, 0x5052, x, 0, 0), x));
        return ps
            .get(k as usize)
            .copied()
            .ok_or(FieldError::NoPrimeInRange);
    }
    let mut found: Vec<u64> = Vec::new();
    let limit = (k + 1).saturating_mul(1 << 20);
    for t in 0..limit {
        let x = lo + prf(seed, 0x5052, t, 1, 0) % w;
        if is_prime_u64(x) && !found.contains(&x) {
            if found.len() as u64 == k {
                return Ok(x);
            }
            found.push(x);
        }
    }
    Err(FieldError::NoPrimeInRange)
}

/// Counter-based, layout-independent pseudo-random field elements: the value depends only on
/// `(seed, stream, i, j)`, never on PE, thread or call order (§6 of the design). Rejection sampling, so values are
/// uniform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sampler {
    seed: u64,
}

impl Sampler {
    /// Recorded in checkpoint manifests and rank records; bumped (with a CHANGELOG entry) on any change of output.
    pub const VERSION: u32 = 1;

    /// A sampler with this seed.
    pub fn new(seed: u64) -> Self {
        Self { seed }
    }

    /// The seed.
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// A uniform element of `F_p`.
    pub fn elem<F: PrimeField>(&self, f: &F, stream: u64, i: u64, j: u64) -> F::Elem {
        let p = f.modulus();
        let lim = u64::MAX - u64::MAX % p; // values below lim are uniform mod p
        let mut ctr = 0;
        loop {
            let x = prf(self.seed, stream, i, j, ctr);
            if x < lim {
                return f.from_u64(x % p);
            }
            ctr += 1;
        }
    }

    /// A uniform element of `F_p \ {0}`.
    pub fn nonzero_elem<F: PrimeField>(&self, f: &F, stream: u64, i: u64, j: u64) -> F::Elem {
        let q = f.modulus() - 1;
        let lim = u64::MAX - u64::MAX % q;
        let mut ctr = 0;
        loop {
            let x = prf(self.seed, stream, i, j, ctr);
            if x < lim {
                return f.from_u64(1 + x % q);
            }
            ctr += 1;
        }
    }

    /// A raw 64-bit value of the same counter-based stream (for choices that are not field elements).
    pub fn raw(&self, stream: u64, i: u64, j: u64) -> u64 {
        prf(self.seed, stream, i, j, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const P62: u64 = (1 << 62) - 57;

    fn near63() -> u64 {
        let mut p = (1u64 << 63) - 1;
        while !is_prime_u64(p) {
            p -= 2;
        }
        p
    }

    fn xs(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    fn check<F: PrimeField>(f: F) {
        let p = f.modulus() as u128;
        let mut s = 0x1234_5678_9abc_def1u64 ^ f.modulus();
        assert_eq!(f.zero(), F::Elem::default());
        assert_eq!(f.to_canonical(f.one()), 1);
        assert_eq!(f.inv(f.zero()), None);
        for _ in 0..100_000 {
            let (x, y) = (xs(&mut s), xs(&mut s));
            let (a, b) = (f.from_u64(x), f.from_u64(y));
            let (xc, yc) = (x as u128 % p, y as u128 % p);
            assert_eq!(f.to_canonical(a) as u128, xc);
            assert_eq!(f.from_u64(f.to_canonical(a)), a, "unique representation");
            assert_eq!(f.to_canonical(f.mul(a, b)) as u128, xc * yc % p);
            assert_eq!(f.to_canonical(f.add(a, b)) as u128, (xc + yc) % p);
            assert_eq!(f.to_canonical(f.sub(a, b)) as u128, (xc + p - yc) % p);
            assert_eq!(f.to_canonical(f.neg(a)) as u128, (p - xc) % p);
            assert_eq!(f.is_zero(a), xc == 0);
            if let Some(ia) = f.inv(a) {
                assert_eq!(f.mul(a, ia), f.one());
            } else {
                assert_eq!(xc, 0);
            }
            let e = y % 1000;
            let mut r = 1u128;
            for _ in 0..e {
                r = r * xc % p;
            }
            assert_eq!(f.to_canonical(f.pow(a, e)) as u128, r);
            let z = (x >> 1) as i64 * if y & 1 == 1 { -1 } else { 1 };
            assert_eq!(
                f.to_canonical(f.from_i64(z)) as i128,
                (z as i128).rem_euclid(p as i128)
            );
        }
        assert_eq!(f.from_i64(i64::MIN), f.neg(f.from_u64(1u64 << 63)));
    }

    #[test]
    fn fields_against_u128() {
        for p in [3u64, 5, (1 << 31) - 1, 1_048_573] {
            check(Barrett31::new(p).unwrap());
        }
        check(Barrett31::new(seeded_prime(7, 0, 1 << 30, 1 << 31).unwrap()).unwrap());
        for p in [3u64, 5, (1 << 31) - 1, P61, P62, near63()] {
            check(Mont64::new(p).unwrap());
        }
        check(Mersenne61);
    }

    #[test]
    fn constructors_refuse() {
        assert_eq!(Barrett31::new(9), Err(FieldError::NotPrime(9)));
        assert!(matches!(
            Barrett31::new(1 << 31),
            Err(FieldError::OutOfRange { .. })
        ));
        assert!(matches!(
            Barrett31::new(2),
            Err(FieldError::OutOfRange { .. })
        ));
        assert!(matches!(Mont64::new(P61 * 3), Err(FieldError::NotPrime(_))));
        assert!(matches!(
            Mont64::new((1 << 63) + 29),
            Err(FieldError::OutOfRange { .. })
        ));
    }

    #[test]
    fn primality() {
        let primes = [
            2u64,
            3,
            5,
            37,
            41,
            P61,
            P62,
            (1 << 31) - 1,
            18_446_744_073_709_551_557,
        ];
        for p in primes {
            assert!(is_prime_u64(p), "{p}");
        }
        // Carmichael numbers and strong pseudoprimes to small base sets
        let composites = [
            0u64,
            1,
            4,
            561,
            1105,
            1729,
            2047,                      // spsp(2)
            1_373_653,                 // spsp(2, 3)
            25_326_001,                // spsp(2, 3, 5)
            3_215_031_751,             // spsp(2, 3, 5, 7)
            2_152_302_898_747,         // spsp(2..11)
            3_474_749_660_383,         // spsp(2..13)
            341_550_071_728_321,       // spsp(2..17)
            3_825_123_056_546_413_051, // spsp(2..23)
            P61 * 3,
            u64::MAX,
        ];
        for c in composites {
            assert!(!is_prime_u64(c), "{c}");
        }
        // against trial division
        for n in 0u64..20_000 {
            let td = n >= 2 && (2..).take_while(|d| d * d <= n).all(|d| n % d != 0);
            assert_eq!(is_prime_u64(n), td, "{n}");
        }
    }

    #[test]
    fn seeded_primes() {
        let a = seeded_prime(1, 0, 1 << 40, 1 << 41).unwrap();
        assert_eq!(a, seeded_prime(1, 0, 1 << 40, 1 << 41).unwrap());
        let b = seeded_prime(1, 1, 1 << 40, 1 << 41).unwrap();
        assert_ne!(a, b);
        assert!(is_prime_u64(a) && (1 << 40..1 << 41).contains(&a));
        assert_eq!(seeded_prime(1, 0, 24, 29), Err(FieldError::NoPrimeInRange));
        assert_eq!(seeded_prime(1, 0, 23, 24), Ok(23));
        assert_eq!(seeded_prime(1, 1, 23, 24), Err(FieldError::NoPrimeInRange));
    }

    /// Smallest k with k (p-1)^2 >= p 2^64: the first product count that can break the REDC precondition.
    fn mont_crossing(p: u64) -> u64 {
        let q = (p as u128 - 1) * (p as u128 - 1);
        let lim = (p as u128) << 64;
        lim.div_ceil(q) as u64
    }

    #[test]
    fn mont_lazy_bounds() {
        for (p, stated, cross) in [(P61, 7u64, 9u64), (P62, 3, 5), (near63(), 1, 3)] {
            let f = Mont64::new(p).unwrap();
            assert_eq!(f.lazy_terms(), stated, "p = {p}");
            assert_eq!(mont_crossing(p), cross, "p = {p}");
            // exactly lazy_terms worst-case products (both inputs p - 1, canonical and Montgomery)
            let top = f.from_u64(p - 1);
            let worst = p - 1; // the largest stored value
            let mut acc = f.acc_zero();
            let mut acc2 = f.acc_zero();
            for _ in 0..f.lazy_terms() {
                acc = f.acc_mul_add(acc, top, top);
                acc2 = f.acc_mul_add(acc2, worst, worst);
            }
            assert!(acc < (p as u128) << 64 && acc2 < (p as u128) << 64);
            let expect =
                (f.lazy_terms() as u128 * (p as u128 - 1) * (p as u128 - 1) % p as u128) as u64;
            assert_eq!(f.to_canonical(f.acc_reduce(acc)), expect);
            // worst-case stored values (p - 1 in Montgomery form is the element (p-1)/R) up to the crossing - 1
            let mut acc3 = f.acc_zero();
            for _ in 0..cross - 1 {
                acc3 = f.acc_mul_add(acc3, worst, worst);
            }
            assert!(acc3 < (p as u128) << 64);
            let e = f.mul(worst, worst);
            let mut sum = f.zero();
            for _ in 0..cross - 1 {
                sum = f.add(sum, e);
            }
            assert_eq!(f.acc_reduce(acc3), sum);
            // the crossing: the precondition no longer holds
            let acc4 = f.acc_mul_add(acc3, worst, worst);
            assert!(acc4 >= (p as u128) << 64);
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    fn mont_redc_assert_fires() {
        let f = Mont64::new(P61).unwrap();
        let w = P61 - 1;
        let r = std::panic::catch_unwind(|| {
            let mut acc = f.acc_zero();
            for _ in 0..mont_crossing(P61) {
                acc = f.acc_mul_add(acc, w, w);
            }
            f.acc_reduce(acc)
        });
        assert!(
            r.is_err(),
            "the REDC debug_assert must fire past the crossing"
        );
    }

    fn small_sum<F: PrimeField>(f: &F, cs: &[i32], a: F::Elem) -> F::Elem {
        let mut s = f.zero();
        for &c in cs {
            s = f.add(s, f.mul(f.from_i64(c as i64), a));
        }
        s
    }

    fn small_bounds<F: PrimeField>(f: F) {
        let top = f.from_u64(f.modulus() - 1);
        for cmax in [1u32, 3, 1 << 8, 1 << 15] {
            let k = f.lazy_terms_small(cmax);
            assert!(k >= 1);
            // full worst-case accumulation is only feasible for small k; otherwise a sampled check of the bound
            for sign in [1i32, -1] {
                let c = sign * cmax as i32;
                let n = k.min(5000);
                let mut acc = f.acc_zero();
                let cs: Vec<i32> = (0..n).map(|_| c).collect();
                for &ci in &cs {
                    acc = f.acc_add_small(acc, ci, top);
                }
                assert_eq!(f.acc_reduce_small(acc), small_sum(&f, &cs, top));
                let a = f.from_u64(12345);
                let mut acc = f.acc_zero();
                for &ci in &cs {
                    acc = f.acc_add_small(acc, ci, a);
                }
                assert_eq!(f.acc_reduce_small(acc), small_sum(&f, &cs, a));
            }
        }
    }

    #[test]
    fn small_coefficient_bounds() {
        small_bounds(Barrett31::new((1 << 31) - 1).unwrap());
        small_bounds(Barrett31::new(3).unwrap());
        small_bounds(Mont64::new(P61).unwrap());
        small_bounds(Mont64::new(near63()).unwrap());
        small_bounds(Mersenne61);
        let f = Mont64::new(P61).unwrap();
        assert_eq!(f.lazy_terms_small(1 << 15), (1u64 << 49) - 1);
        let b = Barrett31::new((1 << 31) - 1).unwrap();
        assert!(b.lazy_terms_small(1 << 15) >= 1 << 18);
        assert!(Mersenne61.lazy_terms_small(1 << 15) >= 1 << 52);
        assert_eq!(Mersenne61.lazy_terms(), 64);
        // Barrett at its stated count with worst-case products: no overflow, exact
        let t = b.from_u64(b.modulus() - 1);
        let mut acc = b.acc_zero();
        for _ in 0..b.lazy_terms() {
            acc = b.acc_mul_add(acc, t, t);
        }
        let mut s = 0;
        for _ in 0..b.lazy_terms() {
            s = b.add(s, b.mul(t, t));
        }
        assert_eq!(b.acc_reduce(acc), s);
        // Mersenne61 at 64 worst-case products
        let t = P61 - 1;
        let mut acc = Mersenne61.acc_zero();
        for _ in 0..64 {
            acc = Mersenne61.acc_mul_add(acc, t, t);
        }
        assert_eq!(
            Mersenne61.acc_reduce(acc),
            Mersenne61.mul(Mersenne61.from_u64(64), Mersenne61.mul(t, t))
        );
        // the small-coefficient bound at the boundary for Mont64, C = 2^15: each term < C p, k C p < p 2^64
        let f = Mont64::new(P61).unwrap();
        let k = f.lazy_terms_small(1 << 15) as u128;
        assert!(k * (1u128 << 15) * (P61 as u128 - 1) < (P61 as u128) << 64);
    }

    #[test]
    fn scales_are_different() {
        // a small accumulator reduced with acc_reduce has the wrong scale for Mont64 (the docs say never mix)
        let f = Mont64::new(P61).unwrap();
        let a = f.from_u64(5);
        let acc = f.acc_add_small(f.acc_zero(), 3, a);
        assert_eq!(f.to_canonical(f.acc_reduce_small(acc)), 15);
        assert_ne!(f.to_canonical(f.acc_reduce(acc)), 15);
        // products: correct scale
        let acc = f.acc_mul_add(f.acc_zero(), a, f.from_u64(3));
        assert_eq!(f.to_canonical(f.acc_reduce(acc)), 15);
    }

    #[test]
    fn sampler_is_layout_independent() {
        let s = Sampler::new(42);
        let f = Mont64::new(P61).unwrap();
        let fwd: Vec<u64> = (0..1000).map(|i| s.elem(&f, 3, i, 7)).collect();
        let mut rev: Vec<u64> = (0..1000).rev().map(|i| s.elem(&f, 3, i, 7)).collect();
        rev.reverse();
        assert_eq!(fwd, rev);
        assert_ne!(s.elem(&f, 3, 0, 7), s.elem(&f, 4, 0, 7));
        // chi-square sanity check over F_5 and F_7 (nonzero)
        let g = Barrett31::new(5).unwrap();
        let mut cnt = [0u64; 5];
        let n = 50_000;
        for i in 0..n {
            cnt[g.to_canonical(s.elem(&g, 1, i, 0)) as usize] += 1;
        }
        let e = n as f64 / 5.0;
        let chi: f64 = cnt.iter().map(|&c| (c as f64 - e).powi(2) / e).sum();
        assert!(chi < 20.0, "chi^2 = {chi}"); // 4 dof, p ~ 5e-4
        let h = Barrett31::new(7).unwrap();
        let mut cnt = [0u64; 7];
        for i in 0..n {
            cnt[h.to_canonical(s.nonzero_elem(&h, 1, i, 0)) as usize] += 1;
        }
        assert_eq!(cnt[0], 0);
        let e = n as f64 / 6.0;
        let chi: f64 = cnt[1..].iter().map(|&c| (c as f64 - e).powi(2) / e).sum();
        assert!(chi < 21.0, "chi^2 = {chi}");
    }
}
