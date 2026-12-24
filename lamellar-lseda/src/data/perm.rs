//! A seeded bijection of `0..n` ([`Perm`]), applied to row ids before partitioning so that ordered inputs (by
//! class, by time) spread over the PEs. It is computed per id in O(1) memory (a 4-round Feistel network on the
//! smallest even-bit domain `>= n` with cycle walking), so no PE holds a permutation array, and it is the same for
//! every PE count and thread count.

use lamellar_solvers::seed::bits;

/// A bijection of `0..n` from a seed (or the identity).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Perm {
    n: u64,
    seed: Option<u64>,
    half: u32,
}

const ROUNDS: u64 = 4;

impl Perm {
    /// The identity of `0..n`.
    pub fn identity(n: u64) -> Self {
        Self {
            n,
            seed: None,
            half: 0,
        }
    }

    /// The bijection of `0..n` for `seed`.
    pub fn new(n: u64, seed: u64) -> Self {
        let mut half = 1u32;
        while half < 32 && (1u64 << (2 * half)) < n {
            half += 1;
        }
        Self {
            n,
            seed: Some(seed),
            half,
        }
    }

    /// Domain size.
    pub fn n(&self) -> u64 {
        self.n
    }

    /// The seed (`None` for the identity).
    pub fn seed(&self) -> Option<u64> {
        self.seed
    }

    #[inline]
    fn feistel(&self, s: u64, x: u64, inverse: bool) -> u64 {
        let h = self.half;
        let mask = (1u64 << h) - 1;
        let (mut l, mut r) = (x >> h, x & mask);
        if !inverse {
            for k in 0..ROUNDS {
                let f = bits(s, 0x7065_726d_0000 + k, r) & mask;
                (l, r) = (r, l ^ f);
            }
        } else {
            for k in (0..ROUNDS).rev() {
                let f = bits(s, 0x7065_726d_0000 + k, l) & mask;
                (l, r) = (r ^ f, l);
            }
        }
        (l << h) | r
    }

    /// The new id of original id `i` (`i < n`).
    #[inline]
    pub fn apply(&self, i: u64) -> u64 {
        match self.seed {
            None => i,
            Some(s) => {
                let mut x = self.feistel(s, i, false);
                while x >= self.n {
                    x = self.feistel(s, x, false);
                }
                x
            }
        }
    }

    /// The original id of new id `j` (`j < n`).
    #[inline]
    pub fn invert(&self, j: u64) -> u64 {
        match self.seed {
            None => j,
            Some(s) => {
                let mut x = self.feistel(s, j, true);
                while x >= self.n {
                    x = self.feistel(s, x, true);
                }
                x
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bijective() {
        for n in [1u64, 2, 3, 17, 1000, 4097] {
            let p = Perm::new(n, 99);
            let mut seen = vec![false; n as usize];
            for i in 0..n {
                let j = p.apply(i);
                assert!(j < n && !seen[j as usize]);
                seen[j as usize] = true;
                assert_eq!(p.invert(j), i);
            }
        }
    }
}
