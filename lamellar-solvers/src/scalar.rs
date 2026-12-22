//! The scalar type of the vectors of the `linear` and `time` modules: [`Scalar`], implemented for `f64` and
//! [`c64`] only (sealed).
//!
//! Every reduction, halo and checkpoint block maps a scalar to [`Scalar::WORDS`] `f64` words (1 for `f64`, 2 for
//! `c64`: re then im), so the library's fixed-order reductions and its checkpoint format serve both.

#![forbid(unsafe_code)]

use crate::c64;
use std::fmt::Debug;
use std::ops::{Add, AddAssign, Div, Mul, MulAssign, Neg, Sub, SubAssign};

mod sealed {
    pub trait Sealed {}
    impl Sealed for f64 {}
    impl Sealed for crate::c64 {}
}

/// `f64` or [`c64`]. Sealed: the library's reductions and checkpoints know both, and nothing else.
pub trait Scalar:
    Copy
    + Send
    + Sync
    + Default
    + PartialEq
    + Debug
    + 'static
    + Add<Output = Self>
    + Sub<Output = Self>
    + Mul<Output = Self>
    + Div<Output = Self>
    + Neg<Output = Self>
    + AddAssign
    + SubAssign
    + MulAssign
    + sealed::Sealed
{
    /// `f64` words per element in a reduction, a halo or a checkpoint block: 1 (`f64`) or 2 (`c64`, re then im).
    const WORDS: usize;
    /// `true` for `f64`.
    const IS_REAL: bool;
    /// 0.
    fn zero() -> Self;
    /// 1.
    fn one() -> Self;
    /// The real number `r`.
    fn from_real(r: f64) -> Self;
    /// `re + i im` (`im` is dropped for `f64`).
    fn from_parts(re: f64, im: f64) -> Self;
    /// `self * r` for a real `r`: one multiplication per word (no complex product with a zero imaginary part).
    fn mul_real(self, r: f64) -> Self;
    /// The complex conjugate (the identity for `f64`).
    fn conj(self) -> Self;
    /// The real part.
    fn re(self) -> f64;
    /// The imaginary part (0 for `f64`).
    fn im(self) -> f64;
    /// `|self|^2`.
    fn abs2(self) -> f64;
    /// `|self|`.
    fn abs(self) -> f64 {
        self.abs2().sqrt()
    }
    /// Every word is finite.
    fn is_finite(self) -> bool;
    /// Write the [`Self::WORDS`] words of `self` into `out[..WORDS]`.
    fn to_words(self, out: &mut [f64]);
    /// Read a scalar from `w[..WORDS]`.
    fn from_words(w: &[f64]) -> Self;
    /// Bitwise equality of every word (unlike `==`, `NaN` equals itself and `-0.0` differs from `0.0`).
    fn bits_eq(self, other: Self) -> bool;
}

impl Scalar for f64 {
    const WORDS: usize = 1;
    const IS_REAL: bool = true;
    #[inline]
    fn zero() -> Self {
        0.0
    }
    #[inline]
    fn one() -> Self {
        1.0
    }
    #[inline]
    fn from_real(r: f64) -> Self {
        r
    }
    #[inline]
    fn from_parts(re: f64, _im: f64) -> Self {
        re
    }
    #[inline]
    fn mul_real(self, r: f64) -> Self {
        self * r
    }
    #[inline]
    fn conj(self) -> Self {
        self
    }
    #[inline]
    fn re(self) -> f64 {
        self
    }
    #[inline]
    fn im(self) -> f64 {
        0.0
    }
    #[inline]
    fn abs2(self) -> f64 {
        self * self
    }
    #[inline]
    fn abs(self) -> f64 {
        f64::abs(self)
    }
    #[inline]
    fn is_finite(self) -> bool {
        f64::is_finite(self)
    }
    #[inline]
    fn to_words(self, out: &mut [f64]) {
        out[0] = self;
    }
    #[inline]
    fn from_words(w: &[f64]) -> Self {
        w[0]
    }
    #[inline]
    fn bits_eq(self, other: Self) -> bool {
        self.to_bits() == other.to_bits()
    }
}

impl Scalar for c64 {
    const WORDS: usize = 2;
    const IS_REAL: bool = false;
    #[inline]
    fn zero() -> Self {
        c64::new(0.0, 0.0)
    }
    #[inline]
    fn one() -> Self {
        c64::new(1.0, 0.0)
    }
    #[inline]
    fn from_real(r: f64) -> Self {
        c64::new(r, 0.0)
    }
    #[inline]
    fn from_parts(re: f64, im: f64) -> Self {
        c64::new(re, im)
    }
    #[inline]
    fn mul_real(self, r: f64) -> Self {
        c64::new(self.re * r, self.im * r)
    }
    #[inline]
    fn conj(self) -> Self {
        c64::new(self.re, -self.im)
    }
    #[inline]
    fn re(self) -> f64 {
        self.re
    }
    #[inline]
    fn im(self) -> f64 {
        self.im
    }
    #[inline]
    fn abs2(self) -> f64 {
        self.re * self.re + self.im * self.im
    }
    #[inline]
    fn is_finite(self) -> bool {
        self.re.is_finite() && self.im.is_finite()
    }
    #[inline]
    fn to_words(self, out: &mut [f64]) {
        out[0] = self.re;
        out[1] = self.im;
    }
    #[inline]
    fn from_words(w: &[f64]) -> Self {
        c64::new(w[0], w[1])
    }
    #[inline]
    fn bits_eq(self, other: Self) -> bool {
        self.re.to_bits() == other.re.to_bits() && self.im.to_bits() == other.im.to_bits()
    }
}

/// Bitwise equality of two slices of scalars ([`Scalar::bits_eq`] element by element, and equal lengths).
pub fn slices_bits_eq<S: Scalar>(a: &[S], b: &[S]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.bits_eq(*y))
}

/// The words of a slice of scalars, appended to `out` (`WORDS` per element).
pub(crate) fn push_words<S: Scalar>(x: &[S], out: &mut Vec<f64>) {
    let mut w = [0.0f64; 2];
    for v in x {
        v.to_words(&mut w);
        out.extend_from_slice(&w[..S::WORDS]);
    }
}

/// Scalars from words (`WORDS` per element) into `out`.
pub(crate) fn from_words_into<S: Scalar>(w: &[f64], out: &mut [S]) {
    for (i, o) in out.iter_mut().enumerate() {
        *o = S::from_words(&w[i * S::WORDS..(i + 1) * S::WORDS]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_round_trip() {
        let z = c64::new(1.5, -2.25);
        let mut w = [0.0; 2];
        z.to_words(&mut w);
        assert!(c64::from_words(&w).bits_eq(z));
        let x = -0.0f64;
        x.to_words(&mut w);
        assert!(f64::from_words(&w).bits_eq(x));
        assert!(!0.0f64.bits_eq(-0.0));
        let mut v = Vec::new();
        push_words(&[z, z.conj()], &mut v);
        let mut back = [c64::zero(); 2];
        from_words_into(&v, &mut back);
        assert!(slices_bits_eq(&back, &[z, z.conj()]));
    }

    #[test]
    fn mul_real_is_per_word() {
        let z = c64::new(3.0, -0.0);
        let y = z.mul_real(2.0);
        assert_eq!(y.re.to_bits(), 6.0f64.to_bits());
        assert_eq!(y.im.to_bits(), (-0.0f64).to_bits());
        assert_eq!(2.0f64.mul_real(0.5), 1.0);
        assert_eq!(c64::new(3.0, 4.0).abs(), 5.0);
    }
}
