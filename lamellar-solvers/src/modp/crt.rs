//! Chinese remaindering, the symmetric lift and rational reconstruction (scalar and vector with a common
//! denominator), for integer kernel vectors.

use num_bigint::{BigInt, BigUint, Sign};
use num_integer::Integer;
use num_traits::{One, Zero};
use std::fmt;

/// Errors of the CRT routines.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CrtError {
    /// A modulus given twice (or two moduli not coprime).
    RepeatedPrime(u64),
    /// Residue vectors of different lengths.
    LengthMismatch,
    /// A residue not in `0..p`.
    NotReduced {
        /// the prime
        p: u64,
        /// the residue
        x: u64,
    },
}

impl fmt::Display for CrtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CrtError::RepeatedPrime(p) => {
                write!(f, "modulus {p} given twice or not coprime to the others")
            }
            CrtError::LengthMismatch => write!(f, "residue vectors of different lengths"),
            CrtError::NotReduced { p, x } => write!(f, "residue {x} not reduced mod {p}"),
        }
    }
}

impl std::error::Error for CrtError {}

/// `a^{-1} mod p` for `gcd(a, p) = 1`.
fn inv_mod(a: u64, p: u64) -> Option<u64> {
    let (mut r0, mut r1) = (p as i128, (a % p) as i128);
    let (mut t0, mut t1) = (0i128, 1i128);
    while r1 != 0 {
        let q = r0 / r1;
        (r0, r1) = (r1, r0 - q * r1);
        (t0, t1) = (t1, t0 - q * t1);
    }
    if r0 != 1 {
        return None;
    }
    Some(t0.rem_euclid(p as i128) as u64)
}

fn mod_u64(x: &BigUint, p: u64) -> u64 {
    let r = x % p;
    r.iter_u64_digits().next().unwrap_or(0)
}

/// Combine residues `x_i mod p_i` (pairwise distinct primes) into `x mod prod p_i` (Garner's mixed-radix form).
/// Returns `(x, modulus)`; an empty input gives `(0, 1)`.
pub fn crt(residues: &[(u64, u64)]) -> Result<(BigUint, BigUint), CrtError> {
    let mut x = BigUint::zero();
    let mut m = BigUint::one();
    for &(p, r) in residues {
        if p < 2 || r >= p {
            return Err(CrtError::NotReduced { p, x: r });
        }
        let mp = mod_u64(&m, p);
        let inv = inv_mod(mp, p).ok_or(CrtError::RepeatedPrime(p))?;
        let xp = mod_u64(&x, p);
        let d = ((r as u128 + p as u128 - xp as u128) % p as u128 * inv as u128 % p as u128) as u64;
        x += &m * d;
        m *= p;
    }
    Ok((x, m))
}

/// The representative of `x mod m` in `(-m/2, m/2]`.
pub fn symmetric_lift(x: &BigUint, m: &BigUint) -> BigInt {
    let x = x % m;
    let twice: BigUint = &x << 1usize;
    if twice > *m {
        BigInt::from_biguint(Sign::Plus, x) - BigInt::from_biguint(Sign::Plus, m.clone())
    } else {
        BigInt::from_biguint(Sign::Plus, x)
    }
}

/// `x = n / d mod m` with `|n| <= num_bound`, `0 < d <= den_bound`, `gcd(d, m) = 1`, if one exists (unique when
/// `2 * num_bound * den_bound < m`). Extended Euclid stopped at the bound (Wang's method).
pub fn rational_reconstruct(
    x: &BigUint,
    m: &BigUint,
    num_bound: &BigUint,
    den_bound: &BigUint,
) -> Option<(BigInt, BigUint)> {
    if m.is_zero() {
        return None;
    }
    let nb = BigInt::from(num_bound.clone());
    let mut r0 = BigInt::from(m.clone());
    let mut r1 = BigInt::from(x % m);
    let mut t0 = BigInt::zero();
    let mut t1 = BigInt::one();
    while r1 > nb {
        let q = &r0 / &r1;
        let r2 = &r0 - &q * &r1;
        let t2 = &t0 - &q * &t1;
        (r0, r1) = (r1, r2);
        (t0, t1) = (t1, t2);
    }
    finish_rr(r1, t1, m, Some(den_bound))
}

fn finish_rr(
    r: BigInt,
    t: BigInt,
    m: &BigUint,
    den_bound: Option<&BigUint>,
) -> Option<(BigInt, BigUint)> {
    if t.is_zero() {
        return None;
    }
    let (n, d) = if t.sign() == Sign::Minus {
        (-r, -t)
    } else {
        (r, t)
    };
    let d = d.to_biguint()?;
    if den_bound.is_some_and(|b| d > *b) || !d.gcd(m).is_one() {
        return None;
    }
    Some((n, d))
}

/// Monagan's maximal-quotient rational reconstruction (ISSAC 2004): no a priori bounds; returns the convergent
/// before the largest quotient if that quotient exceeds `2^extra_bits` (then `2 |n| d < m` with high probability).
pub fn rational_reconstruct_mqrr(
    x: &BigUint,
    m: &BigUint,
    extra_bits: u32,
) -> Option<(BigInt, BigUint)> {
    if m.is_zero() {
        return None;
    }
    let x = x % m;
    if x.is_zero() {
        return Some((BigInt::zero(), BigUint::one()));
    }
    let mut r0 = BigInt::from(m.clone());
    let mut r1 = BigInt::from(x);
    let mut t0 = BigInt::zero();
    let mut t1 = BigInt::one();
    let mut best: Option<(BigInt, BigInt, BigInt)> = None;
    while !r1.is_zero() {
        let q = &r0 / &r1;
        if best.as_ref().is_none_or(|b| q > b.0) {
            best = Some((q.clone(), r1.clone(), t1.clone()));
        }
        let r2 = &r0 - &q * &r1;
        let t2 = &t0 - &q * &t1;
        (r0, r1) = (r1, r2);
        (t0, t1) = (t1, t2);
    }
    let (q, r, t) = best?;
    if q <= (BigInt::one() << extra_bits as usize) {
        return None;
    }
    let (n, d) = finish_rr(r, t, m, None)?;
    // the result must satisfy 2 |n| d < m
    let prod: BigUint = n.magnitude() * &d * 2u32;
    (prod < *m).then_some((n, d))
}

/// What [`VectorCrt::add_prime`] did with a prime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Accepted {
    /// Accumulated.
    Yes,
    /// Higher rank, or equal rank with a lexicographically earlier pivot set: the accumulation restarted with it.
    RestartedAtHigherRank,
    /// Lower rank than the reference: rejected.
    RejectedLowerRank,
    /// Equal rank, later pivot set: rejected.
    RejectedPivots,
}

/// Incremental vector CRT with a common denominator, for kernel vectors. Vectors mod `p` must be in
/// the RREF normalisation (1 at the vector's free coordinate) so that every prime describes the same rational
/// vector. Pivot rule: the reference pivot set is the lexicographically earliest among the primes of maximal
/// rank seen so far.
#[derive(Clone, Debug)]
pub struct VectorCrt {
    len: usize,
    rank: Option<u64>,
    pivots: Vec<u64>,
    primes: Vec<(u64, Vec<u64>)>,
}

impl VectorCrt {
    /// An empty accumulator for vectors of length `len`.
    pub fn new(len: usize) -> Self {
        Self {
            len,
            rank: None,
            pivots: Vec::new(),
            primes: Vec::new(),
        }
    }

    /// Add one prime's residue vector; `rank` and `pivots` are this prime's.
    pub fn add_prime(
        &mut self,
        p: u64,
        rank: u64,
        pivots: &[u64],
        residues: &[u64],
    ) -> Result<Accepted, CrtError> {
        if residues.len() != self.len {
            return Err(CrtError::LengthMismatch);
        }
        if let Some(&x) = residues.iter().find(|&&x| x >= p) {
            return Err(CrtError::NotReduced { p, x });
        }
        if p < 2 {
            return Err(CrtError::NotReduced { p, x: 0 });
        }
        if self.primes.iter().any(|(q, _)| *q == p) {
            return Err(CrtError::RepeatedPrime(p));
        }
        let restart = match self.rank {
            None => false,
            Some(r) if rank > r => true,
            Some(r) if rank < r => return Ok(Accepted::RejectedLowerRank),
            Some(_) => match pivots.cmp(&self.pivots) {
                std::cmp::Ordering::Less => true,
                std::cmp::Ordering::Greater => return Ok(Accepted::RejectedPivots),
                std::cmp::Ordering::Equal => false,
            },
        };
        let first = self.rank.is_none();
        if restart {
            self.primes.clear();
        }
        self.rank = Some(rank);
        self.pivots = pivots.to_vec();
        self.primes.push((p, residues.to_vec()));
        Ok(if restart && !first {
            Accepted::RestartedAtHigherRank
        } else {
            Accepted::Yes
        })
    }

    /// The product of the accumulated primes.
    pub fn modulus(&self) -> BigUint {
        self.primes.iter().fold(BigUint::one(), |m, (p, _)| m * *p)
    }

    fn reconstruct_with(&self, k: usize) -> Option<(Vec<BigInt>, BigUint)> {
        let ps = &self.primes[..k];
        let m = ps.iter().fold(BigUint::one(), |m, (p, _)| m * *p);
        // Wang bounds N = D = floor(sqrt((m - 1) / 2))
        let b = ((&m - 1u32) / 2u32).sqrt();
        let mut d = BigUint::one();
        let mut nums: Vec<BigInt> = Vec::with_capacity(self.len);
        for i in 0..self.len {
            let res: Vec<(u64, u64)> = ps.iter().map(|(p, v)| (*p, v[i])).collect();
            let (x, _) = crt(&res).ok()?;
            let y = (x * &d) % &m;
            let (n, e) = rational_reconstruct(&y, &m, &b, &b)?;
            if !e.is_one() {
                let eb = BigInt::from(e.clone());
                for v in nums.iter_mut() {
                    *v *= &eb;
                }
                d *= e;
                if d > b {
                    return None;
                }
            }
            nums.push(n);
        }
        Some((nums, d))
    }

    /// The rational vector `numerators / denom` if every entry reconstructs with one common denominator and the result
    /// is unchanged by the last `confirm` primes (a heuristic stop: verify the result exactly, for example with a
    /// `modp::cert` kernel certificate).
    pub fn try_reconstruct(&self, confirm: usize) -> Option<(Vec<BigInt>, BigUint)> {
        let k = self.primes.len();
        if k == 0 || confirm >= k {
            return None;
        }
        let all = self.reconstruct_with(k)?;
        if confirm > 0 {
            let fewer = self.reconstruct_with(k - confirm)?;
            if fewer != all {
                return None;
            }
        }
        Some(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PS: [u64; 4] = [
        2_147_483_647,
        2_305_843_009_213_693_951,
        1_000_000_007,
        998_244_353,
    ];

    fn lcg(s: &mut u64) -> u64 {
        *s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *s >> 11
    }

    #[test]
    fn crt_roundtrip_and_errors() {
        let mut s = 7u64;
        for _ in 0..200 {
            let x: BigUint = BigUint::from(lcg(&mut s))
                * BigUint::from(lcg(&mut s))
                * BigUint::from(lcg(&mut s) % 1000);
            let res: Vec<(u64, u64)> = PS.iter().map(|&p| (p, mod_u64(&x, p))).collect();
            let (y, m) = crt(&res).unwrap();
            assert_eq!(m, PS.iter().fold(BigUint::one(), |m, &p| m * p));
            assert_eq!(y, &x % &m);
        }
        assert_eq!(crt(&[(7, 3), (7, 3)]), Err(CrtError::RepeatedPrime(7)));
        assert_eq!(crt(&[(7, 7)]), Err(CrtError::NotReduced { p: 7, x: 7 }));
        assert_eq!(crt(&[]).unwrap(), (BigUint::zero(), BigUint::one()));
    }

    #[test]
    fn lift() {
        let m = BigUint::from(10u32);
        assert_eq!(symmetric_lift(&BigUint::from(5u32), &m), BigInt::from(5));
        assert_eq!(symmetric_lift(&BigUint::from(6u32), &m), BigInt::from(-4));
        let m = BigUint::from(7u32);
        assert_eq!(symmetric_lift(&BigUint::from(3u32), &m), BigInt::from(3));
        assert_eq!(symmetric_lift(&BigUint::from(4u32), &m), BigInt::from(-3));
    }

    fn to_mod(n: i64, d: u64, m: &BigUint) -> BigUint {
        let nm = BigInt::from(n)
            .mod_floor(&BigInt::from(m.clone()))
            .to_biguint()
            .unwrap();
        let dinv = BigInt::from(d)
            .extended_gcd(&BigInt::from(m.clone()))
            .x
            .mod_floor(&BigInt::from(m.clone()));
        (nm * dinv.to_biguint().unwrap()) % m
    }

    #[test]
    fn rational_wang_and_mqrr() {
        let m = PS.iter().fold(BigUint::one(), |m, &p| m * p);
        let b = ((&m - 1u32) / 2u32).sqrt();
        let mut s = 11u64;
        let mut mq_ok = 0;
        for _ in 0..300 {
            let n = (lcg(&mut s) % 2_000_000_000) as i64 - 1_000_000_000;
            let d = lcg(&mut s) % 1_000_000 + 1;
            let g = (n.unsigned_abs()).gcd(&d);
            let (n, d) = (n / g as i64, d / g);
            let x = to_mod(n, d, &m);
            assert_eq!(
                rational_reconstruct(&x, &m, &b, &b),
                Some((BigInt::from(n), BigUint::from(d)))
            );
            if let Some(r) = rational_reconstruct_mqrr(&x, &m, 20) {
                assert_eq!(r, (BigInt::from(n), BigUint::from(d)));
                mq_ok += 1;
            }
        }
        assert!(mq_ok > 290, "MQRR succeeded {mq_ok}/300");
        // failure when the bounds are too small: 1/3 with denominator bound 2
        let x = to_mod(1, 3, &m);
        assert_eq!(
            rational_reconstruct(&x, &m, &BigUint::from(10u32), &BigUint::from(2u32)),
            None
        );
        assert_eq!(
            rational_reconstruct(&BigUint::zero(), &m, &b, &b),
            Some((BigInt::zero(), BigUint::one()))
        );
    }

    #[test]
    fn vector_crt_pivot_rule() {
        // the vector (1/2, -3, 5/4) -> common denominator 4: (2, -12, 5) / 4
        let v: [(i64, u64); 3] = [(1, 2), (-3, 1), (5, 4)];
        let mut c = VectorCrt::new(3);
        let res = |p: u64| -> Vec<u64> {
            let m = BigUint::from(p);
            v.iter()
                .map(|&(n, d)| mod_u64(&to_mod(n, d, &m), p))
                .collect()
        };
        let p0 = 1_000_000_007u64;
        assert_eq!(
            c.add_prime(p0, 5, &[0, 1, 2], &res(p0)).unwrap(),
            Accepted::Yes
        );
        // lower rank rejected; later pivots rejected; earlier pivots restart; higher rank restarts
        assert_eq!(
            c.add_prime(998_244_353, 4, &[0, 1], &res(998_244_353))
                .unwrap(),
            Accepted::RejectedLowerRank
        );
        assert_eq!(
            c.add_prime(998_244_353, 5, &[0, 1, 3], &res(998_244_353))
                .unwrap(),
            Accepted::RejectedPivots
        );
        assert_eq!(
            c.add_prime(PS[0], 5, &[0, 1, 2], &res(PS[0])).unwrap(),
            Accepted::Yes
        );
        assert_eq!(
            c.add_prime(PS[1], 5, &[0, 1, 2], &res(PS[1])).unwrap(),
            Accepted::Yes
        );
        let (nums, d) = c.try_reconstruct(1).unwrap();
        assert_eq!(d, BigUint::from(4u32));
        assert_eq!(
            nums,
            vec![BigInt::from(2), BigInt::from(-12), BigInt::from(5)]
        );
        assert_eq!(
            c.add_prime(PS[3], 6, &[0, 1, 2, 3], &res(PS[3])).unwrap(),
            Accepted::RestartedAtHigherRank
        );
        assert_eq!(c.modulus(), BigUint::from(PS[3]));
        assert_eq!(
            c.add_prime(PS[3], 6, &[0, 1, 2, 3], &res(PS[3])),
            Err(CrtError::RepeatedPrime(PS[3]))
        );
        assert_eq!(
            c.add_prime(5, 6, &[0], &[1, 2]),
            Err(CrtError::LengthMismatch)
        );
    }
}
