//! A counter-based generator: every value is a pure function of `(seed, stream, index)`, so seeded fields and
//! couplings drawn by a decomposition-independent index (a lexicographic grid index, a lattice rank) are the same
//! for every PE count, decomposition and thread count, and can be reproduced outside Rust (the JAX comparison).
//!
//! # Definition
//!
//! With `mix` the SplitMix64 finalizer of a counter `z` (Steele, Lea and Flood, OOPSLA 2014):
//!
//! ```text
//! mix(z):  z = z + 0x9E3779B97F4A7C15 (wrapping)
//!          z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9 (wrapping)
//!          z = (z ^ (z >> 27)) * 0x94D049BB133111EB (wrapping)
//!          return z ^ (z >> 31)
//! key(seed, stream)       = mix(mix(seed) ^ stream)
//! bits(seed, stream, i)   = mix(key(seed, stream) ^ i)
//! uniform(seed, stream, i) = (bits(seed, stream, i) >> 11) * 2^-53            in [0, 1)
//! normal(seed, stream, i)  = sqrt(-2 ln(1 - u1)) cos(2 pi u2),
//!                            u1 = uniform(seed, 2 stream, i), u2 = uniform(seed, 2 stream + 1, i)
//! ```
//!
//! `mix` is a bijection of `u64`, so for a fixed `(seed, stream)` distinct indices give distinct bits. `uniform` is
//! exact (53 bits). `normal` is Box-Muller on the two uniform streams `2 stream` and `2 stream + 1` (both defined
//! above, so another implementation reproduces them); its `ln` and `cos` come from the platform's libm, so its last
//! bits are platform-dependent, while `bits` and `uniform` are bitwise portable.
//!
//! This module is planned to move to the `lamellar-gadgets` crate; it will stay re-exported here.

#![forbid(unsafe_code)]

/// The SplitMix64 finalizer of a counter (see the [module documentation](self)).
#[inline]
#[must_use]
pub const fn mix(z: u64) -> u64 {
    let mut z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The key of a stream: `mix(mix(seed) ^ stream)`.
#[inline]
#[must_use]
pub const fn key(seed: u64, stream: u64) -> u64 {
    mix(mix(seed) ^ stream)
}

/// 64 random bits at `index` of `stream` under `seed`: `mix(key(seed, stream) ^ index)`.
#[inline]
#[must_use]
pub const fn bits(seed: u64, stream: u64, index: u64) -> u64 {
    mix(key(seed, stream) ^ index)
}

/// A uniform number in `[0, 1)` with 53 random bits: `(bits >> 11) * 2^-53`.
#[inline]
#[must_use]
pub fn uniform(seed: u64, stream: u64, index: u64) -> f64 {
    (bits(seed, stream, index) >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
}

/// A standard normal number by Box-Muller on the uniform streams `2 stream` and `2 stream + 1` (see the
/// [module documentation](self)). `stream` must be below `2^63`.
#[inline]
#[must_use]
pub fn normal(seed: u64, stream: u64, index: u64) -> f64 {
    let u1 = uniform(seed, stream.wrapping_mul(2), index);
    let u2 = uniform(seed, stream.wrapping_mul(2).wrapping_add(1), index);
    (-2.0 * (1.0 - u1).ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
}

/// A `(seed, stream)` pair, for drawing many values of one stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Generator {
    /// the seed
    pub seed: u64,
    /// the stream
    pub stream: u64,
}

impl Generator {
    /// The generator of `stream` under `seed`.
    #[must_use]
    pub const fn new(seed: u64, stream: u64) -> Self {
        Self { seed, stream }
    }
    /// [`bits`] at `index`.
    #[must_use]
    pub const fn bits(&self, index: u64) -> u64 {
        bits(self.seed, self.stream, index)
    }
    /// [`uniform`] at `index`.
    #[must_use]
    pub fn uniform(&self, index: u64) -> f64 {
        uniform(self.seed, self.stream, index)
    }
    /// [`normal`] at `index`.
    #[must_use]
    pub fn normal(&self, index: u64) -> f64 {
        normal(self.seed, self.stream, index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitmix_reference_values() {
        // SplitMix64 seeded with 0 (state increments by the golden gamma): the first outputs of the reference
        // generator are mix(0), mix(gamma), ... with mix as defined above.
        assert_eq!(mix(0), 0xE220_A839_7B1D_CDAF);
        assert_eq!(mix(0x9E37_79B9_7F4A_7C15), 0x6E78_9E6A_A1B9_65F4);
    }

    #[test]
    fn uniform_range_and_moments() {
        let n = 200_000u64;
        let (mut s, mut s2) = (0.0, 0.0);
        for i in 0..n {
            let u = uniform(7, 3, i);
            assert!((0.0..1.0).contains(&u));
            s += u;
            s2 += u * u;
        }
        let mean = s / n as f64;
        let var = s2 / n as f64 - mean * mean;
        // standard error of the mean of U(0,1) over n draws: sqrt(1/12 / n) ~ 6.5e-4; 6 sigma
        assert!((mean - 0.5).abs() < 4e-3, "mean {mean}");
        assert!((var - 1.0 / 12.0).abs() < 4e-3, "var {var}");
        let (mut m, mut m2) = (0.0, 0.0);
        for i in 0..n {
            let z = normal(7, 3, i);
            m += z;
            m2 += z * z;
        }
        assert!((m / n as f64).abs() < 0.015);
        assert!((m2 / n as f64 - 1.0).abs() < 0.02);
    }

    #[test]
    fn streams_and_seeds_differ() {
        assert_ne!(bits(1, 0, 5), bits(2, 0, 5));
        assert_ne!(bits(1, 0, 5), bits(1, 1, 5));
        assert_eq!(Generator::new(9, 4).bits(11), bits(9, 4, 11));
    }
}
