//! Certificates and their verification: rank lower bounds from pivots, kernel vectors mod p and over Z,
//! composition-zero checks, partition-independent matrix digests, and the [`RankRecord`] text record.
//!
//! # What is proven (corrected statements, review M5)
//!
//! - [`Certificate::RankLowerBound`]: the `r x r` submatrix is nonsingular mod p, so `rank_p(A) >= r` and hence
//!   `rank_Q(A) >= r`. Verified by an elimination independent of the one that produced it.
//! - [`Certificate::KernelModp`]: `k` vectors in `ker(A)` mod p, independent on the `free` coordinates:
//!   `rank_p(A) <= ncols - k`.
//! - [`Certificate::KernelZ`]: `k` integer vectors with `A x = 0` over Z. The verifier computes the `k x k` minor `m`
//!   of the vectors on `free` and requires `m != 0`. Then `rank_Q(A) <= ncols - k`, and `rank_p(A) <= ncols - k` for
//!   every prime `p` that does **not divide** `m` (M5a). [`Verified::upper_p_all_except`] carries `(|m|, bound)`.
//! - [`CompositionEvidence::ExactInteger`]: every entry of the integer product is zero: proven over Z.
//! - [`CompositionEvidence::Random`]: proves "`D_k D_{k+1} = 0` mod p" for each listed prime with false-pass
//!   probability at most `p^-trials` (M5b). Over Z only with the recorded entry bound `E < M/2`, `M` the product of
//!   the primes; without it, only the mod-p statement is reported.
//!
//! The word "proven" is reserved for these verified certificates and their combination; a Wiedemann rank is
//! reported as "lower bound, k seeds, primes {...}" ([`RankStatus::LowerBound`]), and an early-terminated one as
//! heuristic ([`Termination::EarlyHeuristic`]), never as a bound.

#![forbid(unsafe_code)]

use super::elim::{DenseMat, DenseRank, OwnDense};
use super::field::{Mont64, PrimeField};
use crate::sparse::CsrMatrix;
use num_bigint::{BigInt, BigUint};
use num_traits::{One, Signed, Zero};
use sha2::{Digest, Sha256};
use std::fmt;

/// Errors of certificate verification and records.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CertError {
    /// The certificate is about another matrix (`MatrixId` differs).
    WrongMatrix,
    /// The certificate does not verify: what failed.
    Invalid(&'static str),
    /// Malformed input (indices out of range, lengths).
    Malformed(&'static str),
    /// A record could not be parsed.
    Parse(String),
    /// The operation needs inputs this function does not take.
    Unsupported(&'static str),
    /// A collective failed on this or another PE.
    Remote,
}

impl fmt::Display for CertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CertError::WrongMatrix => write!(f, "the certificate is about another matrix"),
            CertError::Invalid(s) => write!(f, "certificate does not verify: {s}"),
            CertError::Malformed(s) => write!(f, "malformed certificate: {s}"),
            CertError::Parse(s) => write!(f, "record parse error: {s}"),
            CertError::Unsupported(s) => write!(f, "unsupported: {s}"),
            CertError::Remote => write!(f, "error on another PE"),
        }
    }
}

impl std::error::Error for CertError {}

/// Identity of the matrix a certificate is about: shape, nnz, and a partition-independent SHA-256 digest:
/// `SHA-256("lamellar-solvers/matrix-id/v1" || nrows || ncols || nnz || H)` (u64 LE), where `H` is the sum over
/// rows `i` of `SHA-256(i || the row's sorted (col u64, val i64) pairs)` (LE), as 256-bit integers mod 2^256. Each
/// row is hashed with its global index and the rows are combined commutatively, so every PE count and layout gives
/// the same digest. Detects use against the wrong matrix; it is not a commitment against an adversary choosing rows
/// ([`serial_digest`] is).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MatrixId {
    /// rows
    pub nrows: u64,
    /// columns
    pub ncols: u64,
    /// stored entries
    pub nnz: u64,
    /// the digest
    pub digest: [u8; 32],
}

/// The hash of one row (global index `i`), as a 256-bit little-endian integer.
pub(crate) fn row_hash(i: u64, cols: impl Iterator<Item = (u64, i64)>) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(i.to_le_bytes());
    for (c, v) in cols {
        h.update(c.to_le_bytes());
        h.update(v.to_le_bytes());
    }
    h.finalize().into()
}

/// `acc += x` mod 2^256 (little endian).
pub(crate) fn add256(acc: &mut [u8; 32], x: &[u8; 32]) {
    let mut carry = 0u16;
    for k in 0..32 {
        let s = acc[k] as u16 + x[k] as u16 + carry;
        acc[k] = s as u8;
        carry = s >> 8;
    }
}

pub(crate) fn finish_id(nrows: u64, ncols: u64, nnz: u64, h: &[u8; 32]) -> MatrixId {
    let mut d = Sha256::new();
    d.update(b"lamellar-solvers/matrix-id/v1");
    d.update(nrows.to_le_bytes());
    d.update(ncols.to_le_bytes());
    d.update(nnz.to_le_bytes());
    d.update(h);
    MatrixId {
        nrows,
        ncols,
        nnz,
        digest: d.finalize().into(),
    }
}

/// The [`MatrixId`] of an integer matrix (rows sorted by column, as [`CsrMatrix::validate`] requires).
pub fn matrix_id(a: &CsrMatrix<i64>) -> MatrixId {
    let mut h = [0u8; 32];
    for i in 0..a.nrows {
        let (c, v) = a.row(i);
        let rh = row_hash(i as u64, c.iter().zip(v).map(|(&c, &v)| (c as u64, v)));
        add256(&mut h, &rh);
    }
    finish_id(a.nrows as u64, a.ncols as u64, a.nnz(), &h)
}

/// One PE's part of a [`MatrixId`]: the sum mod `2^256` of the row hashes of its rows and its `nnz`. Rows are
/// `(global row index, sorted (global col, value) pairs)`.
pub(crate) fn partial_id<I, R>(rows: I) -> ([u8; 32], u64)
where
    I: IntoIterator<Item = (u64, R)>,
    R: IntoIterator<Item = (u64, i64)>,
{
    let mut h = [0u8; 32];
    let mut nnz = 0u64;
    for (i, row) in rows {
        let mut e: Vec<(u64, i64)> = row.into_iter().collect();
        e.sort_unstable_by_key(|x| x.0);
        nnz += e.len() as u64;
        add256(&mut h, &row_hash(i, e.into_iter()));
    }
    (h, nnz)
}

/// **Collective.** Combine the PEs' [`partial_id`]s into the [`MatrixId`]: the 256-bit sums travel as eight 32-bit
/// limbs in the u64 all-reduce (exact for up to `2^32` PEs), the carries are propagated afterwards (addition mod
/// `2^256`), and `nnz` is summed alongside. Equal on every PE, and equal to [`matrix_id`] of the whole matrix.
pub(crate) fn combine_id<C: crate::comm::Comm + ?Sized>(
    comm: &mut C,
    nrows: u64,
    ncols: u64,
    part: ([u8; 32], u64),
) -> Result<MatrixId, crate::comm::CommError> {
    let (h, nnz) = part;
    let mut buf = [0u64; 9];
    for (k, b) in buf.iter_mut().take(8).enumerate() {
        *b = u32::from_le_bytes([h[4 * k], h[4 * k + 1], h[4 * k + 2], h[4 * k + 3]]) as u64;
    }
    buf[8] = nnz;
    comm.allreduce_u64(&mut buf, crate::comm::ReduceOp::Sum)?;
    let mut out = [0u8; 32];
    let mut carry = 0u64;
    for k in 0..8 {
        let v = buf[k] + carry; // < 2^32 * 2^32 + carry: fits
        out[4 * k..4 * k + 4].copy_from_slice(&(v as u32).to_le_bytes());
        carry = v >> 32;
    }
    Ok(finish_id(nrows, ncols, buf[8], &out))
}

/// **Collective.** The [`MatrixId`] of a row-distributed integer matrix: the same value as [`matrix_id`] of the
/// whole matrix, on every PE, for every PE count and layout (each PE hashes its rows with their global indices and
/// global, sorted columns; the hashes are added mod `2^256`, design §4.8). All PEs or none.
#[cfg(feature = "lamellar")]
pub fn matrix_id_dist<C, V>(
    comm: &mut C,
    a: &crate::sparse::dist::DistCsr<V>,
) -> Result<MatrixId, CertError>
where
    C: crate::comm::Comm + ?Sized,
    V: crate::sparse::SparseValue + crate::dist::HaloElem + Into<i64>,
{
    let part = dist_partial_id(a, |v: V| v.into());
    let (m, n) = a.shape();
    combine_id(comm, m, n, part).map_err(|_| CertError::Remote)
}

/// This PE's part of the identity of a distributed matrix, with `val` mapping a stored value to its integer.
#[cfg(feature = "lamellar")]
pub(crate) fn dist_partial_id<V: crate::sparse::SparseValue + crate::dist::HaloElem>(
    a: &crate::sparse::dist::DistCsr<V>,
    val: impl Fn(V) -> i64,
) -> ([u8; 32], u64) {
    let r0 = a.rows().range(a.me()).start;
    let l = a.local();
    partial_id((0..l.nrows).map(|i| {
        let (c, v) = l.row(i);
        let e: Vec<(u64, i64)> = c
            .iter()
            .zip(v)
            .map(|(&c, &v)| (a.global_col(c), val(v)))
            .collect();
        (r0 + i as u64, e)
    }))
}

/// SHA-256 over the canonical CSR in row order ("lamellar-solvers/serial-digest/v1", shape, then per row its length
/// and (col, val) pairs, u64/i64 LE): a commitment, for verifiers that need one (one node).
pub fn serial_digest(a: &CsrMatrix<i64>) -> [u8; 32] {
    let mut d = Sha256::new();
    d.update(b"lamellar-solvers/serial-digest/v1");
    d.update((a.nrows as u64).to_le_bytes());
    d.update((a.ncols as u64).to_le_bytes());
    d.update(a.nnz().to_le_bytes());
    for i in 0..a.nrows {
        let (c, v) = a.row(i);
        d.update((c.len() as u64).to_le_bytes());
        for (&c, &v) in c.iter().zip(v) {
            d.update((c as u64).to_le_bytes());
            d.update(v.to_le_bytes());
        }
    }
    d.finalize().into()
}

/// A sparse vector of canonical residues mod p.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SparseVecModp {
    /// coordinates (increasing)
    pub idx: Vec<u64>,
    /// residues in `0..p`
    pub vals: Vec<u64>,
}

/// A sparse integer vector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SparseVecZ {
    /// coordinates (increasing)
    pub idx: Vec<u64>,
    /// values
    pub vals: Vec<BigInt>,
}

/// A certificate about one matrix (or a pair, for compositions).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Certificate {
    /// `rows x cols` (`|rows| = |cols| = r`) is nonsingular mod `p`: `rank_p(A) >= r`, hence `rank_Q(A) >= r`.
    RankLowerBound {
        /// the matrix
        id: MatrixId,
        /// the prime
        p: u64,
        /// the rows (sorted)
        rows: Vec<u64>,
        /// the columns (sorted)
        cols: Vec<u64>,
    },
    /// `k` vectors in `ker(A)` mod `p`, independent on the `free` coordinates: `rank_p(A) <= ncols - k`.
    KernelModp {
        /// the matrix
        id: MatrixId,
        /// the prime
        p: u64,
        /// the free coordinates (one per vector)
        free: Vec<u64>,
        /// the vectors
        vectors: Vec<SparseVecModp>,
    },
    /// `k` integer vectors with `A x = 0` over Z (see the [module documentation](self) for what this proves).
    KernelZ {
        /// the matrix
        id: MatrixId,
        /// the coordinates of the minor
        free: Vec<u64>,
        /// the vectors
        vectors: Vec<SparseVecZ>,
    },
    /// `D_k D_{k+1} = 0` for a pair of boundary matrices.
    CompositionZero {
        /// `D_k`
        left: MatrixId,
        /// `D_{k+1}`
        right: MatrixId,
        /// the evidence
        evidence: CompositionEvidence,
    },
}

/// The evidence of a [`Certificate::CompositionZero`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CompositionEvidence {
    /// Every entry of the sparse product computed exactly and found zero: proves zero over Z.
    ExactInteger,
    /// For each listed prime, `trials` seeded random vectors with `D_k (D_{k+1} x) = 0` mod p: proves zero mod p, with
    /// false-pass probability `<= p^-trials` per prime. Over Z only with `entry_bound` (`E < M/2`).
    Random {
        /// the primes
        primes: Vec<u64>,
        /// trials per prime
        trials: u32,
        /// the seed of the vectors
        seed: u64,
        /// `E = max_ij sum_l |D_k[i,l]| |D_{k+1}[l,j]|`, if computed
        entry_bound: Option<u128>,
    },
}

/// What a composition check proves.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum CompositionStatement {
    /// Zero over Z (exact).
    ZeroOverZ,
    /// Zero over Z unless the random checks all passed by chance.
    ZeroOverZWithProbability {
        /// the false-pass bound
        fail_le: f64,
    },
    /// Zero mod each prime (no entry bound recorded).
    ZeroModP {
        /// the primes
        primes: Vec<u64>,
    },
}

/// The outcome of verification: what is proven, over which ring.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Verified {
    /// proven `rank_Q >= `
    pub lower_q: Option<u64>,
    /// proven `rank_Q <= `
    pub upper_q: Option<u64>,
    /// proven `rank_p >= bound`, as `(p, bound)`
    pub lower_p: Vec<(u64, u64)>,
    /// proven `rank_p <= bound`, as `(p, bound)`
    pub upper_p: Vec<(u64, u64)>,
    /// for `KernelZ`: `rank_p <= bound` for every prime `p` not dividing `m`, as `(m, bound)`
    pub upper_p_all_except: Option<(BigUint, u64)>,
    /// for compositions
    pub composition: Option<CompositionStatement>,
}

impl Verified {
    /// The rank over Q, when the bounds meet (proven).
    pub fn rank_q(&self) -> Option<u64> {
        match (self.lower_q, self.upper_q) {
            (Some(l), Some(u)) if l == u => Some(l),
            _ => None,
        }
    }

    /// The rank mod `p`, when the bounds meet (proven).
    pub fn rank_p(&self, p: u64) -> Option<u64> {
        let lo = self.lower_p.iter().filter(|x| x.0 == p).map(|x| x.1).max();
        let mut hi = self.upper_p.iter().filter(|x| x.0 == p).map(|x| x.1).min();
        if let Some((m, b)) = &self.upper_p_all_except
            && !(m % BigUint::from(p)).is_zero()
        {
            hi = Some(hi.map_or(*b, |h| h.min(*b)));
        }
        match (lo, hi) {
            (Some(l), Some(u)) if l == u => Some(l),
            _ => None,
        }
    }
}

/// `A x` over Z for an integer vector given sparsely.
fn int_product(a: &CsrMatrix<i64>, x: &[(u64, BigInt)]) -> Vec<BigInt> {
    let mut dense = vec![BigInt::zero(); a.ncols];
    for (j, v) in x {
        dense[*j as usize] = v.clone();
    }
    (0..a.nrows)
        .map(|i| {
            let (c, v) = a.row(i);
            let mut s = BigInt::zero();
            for (&c, &v) in c.iter().zip(v) {
                if !dense[c as usize].is_zero() {
                    s += &dense[c as usize] * BigInt::from(v);
                }
            }
            s
        })
        .collect()
}

/// Rank mod p of a dense integer matrix, by our dense elimination (a different code path from structured
/// elimination and from the incremental echelon).
fn dense_rank_p(rows: &[Vec<i64>], p: u64) -> Result<usize, CertError> {
    let f = Mont64::new(p).map_err(|_| CertError::Malformed("p is not an odd prime below 2^63"))?;
    let r = rows.len();
    let c = rows.first().map_or(0, |x| x.len());
    let mut m = DenseMat::zeros(f, r, c);
    for (i, row) in rows.iter().enumerate() {
        for (j, &v) in row.iter().enumerate() {
            m.row_mut(i)[j] = f.from_i64(v);
        }
    }
    OwnDense {
        panel: 64,
        par: false,
    }
    .rank(m)
    .map(|o| o.rank)
    .map_err(|_| CertError::Malformed("dense elimination failed"))
}

/// Determinant of a square integer matrix (Bareiss, exact).
pub(crate) fn bareiss_det(mut m: Vec<Vec<BigInt>>) -> BigInt {
    let n = m.len();
    if n == 0 {
        return BigInt::one();
    }
    let mut sign = BigInt::one();
    let mut prev = BigInt::one();
    for k in 0..n {
        if m[k][k].is_zero() {
            let Some(s) = (k + 1..n).find(|&i| !m[i][k].is_zero()) else {
                return BigInt::zero();
            };
            m.swap(k, s);
            sign = -sign;
        }
        for i in k + 1..n {
            for j in k + 1..n {
                let t = &m[i][j] * &m[k][k] - &m[i][k] * &m[k][j];
                m[i][j] = t / &prev;
            }
        }
        prev = m[k][k].clone();
    }
    sign * m[n - 1][n - 1].clone()
}

fn check_id(a: &CsrMatrix<i64>, id: &MatrixId) -> Result<(), CertError> {
    if matrix_id(a) == *id {
        Ok(())
    } else {
        Err(CertError::WrongMatrix)
    }
}

/// Serial verification against the integer matrix, by code paths independent of the ones that produce
/// certificates. `CompositionZero` needs both matrices: use [`verify_composition_exact`] (this returns
/// `Unsupported` for it).
pub fn verify(a: &CsrMatrix<i64>, c: &Certificate) -> Result<Verified, CertError> {
    a.validate().map_err(|_| CertError::Malformed("matrix"))?;
    let mut out = Verified::default();
    match c {
        Certificate::RankLowerBound { id, p, rows, cols } => {
            check_id(a, id)?;
            if rows.len() != cols.len()
                || rows.iter().any(|&r| r >= a.nrows as u64)
                || cols.iter().any(|&c| c >= a.ncols as u64)
                || rows.windows(2).any(|w| w[0] >= w[1])
                || cols.windows(2).any(|w| w[0] >= w[1])
            {
                return Err(CertError::Malformed("rows / cols"));
            }
            let d = a.to_dense(0);
            let sub: Vec<Vec<i64>> = rows
                .iter()
                .map(|&r| cols.iter().map(|&c| d[r as usize][c as usize]).collect())
                .collect();
            let r = rows.len();
            if dense_rank_p(&sub, *p)? != r {
                return Err(CertError::Invalid("the submatrix is singular mod p"));
            }
            out.lower_q = Some(r as u64);
            out.lower_p.push((*p, r as u64));
        }
        Certificate::KernelModp {
            id,
            p,
            free,
            vectors,
        } => {
            check_id(a, id)?;
            let f = Mont64::new(*p).map_err(|_| CertError::Malformed("p"))?;
            if free.len() != vectors.len() || free.iter().any(|&j| j >= a.ncols as u64) {
                return Err(CertError::Malformed("free"));
            }
            let mut on_free = vec![vec![0i64; free.len()]; vectors.len()];
            for (k, v) in vectors.iter().enumerate() {
                if v.idx.len() != v.vals.len()
                    || v.idx.iter().any(|&j| j >= a.ncols as u64)
                    || v.vals.iter().any(|&x| x >= *p)
                {
                    return Err(CertError::Malformed("vector"));
                }
                let mut x = vec![f.zero(); a.ncols];
                for (&j, &val) in v.idx.iter().zip(&v.vals) {
                    x[j as usize] = f.from_u64(val);
                }
                for i in 0..a.nrows {
                    let (cs, vs) = a.row(i);
                    let mut s = f.zero();
                    for (&c, &val) in cs.iter().zip(vs) {
                        s = f.add(s, f.mul(f.from_i64(val), x[c as usize]));
                    }
                    if !f.is_zero(s) {
                        return Err(CertError::Invalid("A x != 0 mod p"));
                    }
                }
                for (t, &j) in free.iter().enumerate() {
                    on_free[k][t] = f.to_canonical(x[j as usize]) as i64;
                }
            }
            if dense_rank_p(&on_free, *p)? != vectors.len() {
                return Err(CertError::Invalid(
                    "the vectors are dependent on the free coordinates",
                ));
            }
            out.upper_p
                .push((*p, a.ncols as u64 - vectors.len() as u64));
        }
        Certificate::KernelZ { id, free, vectors } => {
            check_id(a, id)?;
            if free.len() != vectors.len() || free.iter().any(|&j| j >= a.ncols as u64) {
                return Err(CertError::Malformed("free"));
            }
            let mut minor = vec![vec![BigInt::zero(); free.len()]; vectors.len()];
            for (k, v) in vectors.iter().enumerate() {
                if v.idx.len() != v.vals.len() || v.idx.iter().any(|&j| j >= a.ncols as u64) {
                    return Err(CertError::Malformed("vector"));
                }
                let x: Vec<(u64, BigInt)> =
                    v.idx.iter().copied().zip(v.vals.iter().cloned()).collect();
                if int_product(a, &x).iter().any(|s| !s.is_zero()) {
                    return Err(CertError::Invalid("A x != 0 over Z"));
                }
                for (t, &j) in free.iter().enumerate() {
                    if let Some(pos) = v.idx.iter().position(|&q| q == j) {
                        minor[k][t] = v.vals[pos].clone();
                    }
                }
            }
            let m = bareiss_det(minor);
            if m.is_zero() {
                return Err(CertError::Invalid(
                    "the minor on the free coordinates is zero",
                ));
            }
            let bound = a.ncols as u64 - vectors.len() as u64;
            out.upper_q = Some(bound);
            out.upper_p_all_except = Some((m.abs().to_biguint().unwrap_or_default(), bound));
        }
        Certificate::CompositionZero { .. } => {
            return Err(CertError::Unsupported(
                "CompositionZero needs both matrices (verify_composition_exact)",
            ));
        }
    }
    Ok(out)
}

/// Exact check that `D_k D_{k+1} = 0` over Z (entries in i128, overflow-checked; big integers on overflow).
///
/// Row by row (Gustavson): row `i` of the product is `sum_l D_k[i, l] * row_l(D_{k+1})`, accumulated in a sparse
/// accumulator of `ncols(D_{k+1})` entries that is reset only where it was touched. No transpose is formed; the work is
/// the number of multiplications of the product, plus `O(nrows + ncols)`.
pub fn verify_composition_exact(
    d_k: &CsrMatrix<i64>,
    d_k1: &CsrMatrix<i64>,
) -> Result<(), CertError> {
    if d_k.ncols != d_k1.nrows {
        return Err(CertError::Malformed("shapes"));
    }
    let n = d_k1.ncols;
    let mut acc: Vec<i128> = vec![0; n];
    let mut big: Vec<Option<BigInt>> = vec![None; n];
    let mut seen = vec![false; n];
    let mut touched: Vec<usize> = Vec::new();
    for i in 0..d_k.nrows {
        let (ls, avs) = d_k.row(i);
        for (&l, &a) in ls.iter().zip(avs) {
            let (js, bvs) = d_k1.row(l as usize);
            for (&j, &b) in js.iter().zip(bvs) {
                let ju = j as usize;
                if ju >= n {
                    // outside the matrix: not an entry of the product
                    continue;
                }
                if !seen[ju] {
                    seen[ju] = true;
                    touched.push(ju);
                }
                match (a as i128)
                    .checked_mul(b as i128)
                    .and_then(|t| acc[ju].checked_add(t))
                {
                    Some(s) if big[ju].is_none() => acc[ju] = s,
                    _ => {
                        let cur = big[ju].take().unwrap_or_else(|| BigInt::from(acc[ju]));
                        big[ju] = Some(cur + BigInt::from(a) * BigInt::from(b));
                    }
                }
            }
        }
        let mut nonzero = false;
        for &j in &touched {
            nonzero |= match &big[j] {
                Some(b) => !b.is_zero(),
                None => acc[j] != 0,
            };
            acc[j] = 0;
            big[j] = None;
            seen[j] = false;
        }
        touched.clear();
        if nonzero {
            return Err(CertError::Invalid("D_k D_{k+1} has a nonzero entry"));
        }
    }
    Ok(())
}

/// What a composition evidence proves (no recomputation; for `Random` the caller ran the checks, for example with
/// `check_composition_random`).
pub fn composition_statement(e: &CompositionEvidence) -> CompositionStatement {
    match e {
        CompositionEvidence::ExactInteger => CompositionStatement::ZeroOverZ,
        CompositionEvidence::Random {
            primes,
            trials,
            entry_bound,
            ..
        } => {
            let m: BigUint = primes
                .iter()
                .fold(BigUint::one(), |m, &p| m * BigUint::from(p));
            let fail: f64 = primes
                .iter()
                .map(|&p| (p as f64).powi(-(*trials as i32)))
                .sum();
            match entry_bound {
                Some(e) if BigUint::from(*e) * 2u32 < m => {
                    CompositionStatement::ZeroOverZWithProbability { fail_le: fail }
                }
                _ => CompositionStatement::ZeroModP {
                    primes: primes.clone(),
                },
            }
        }
    }
}

/// Combine verified bounds for one matrix: the strongest lower and upper bounds of each kind.
pub fn combine(results: &[Verified]) -> Verified {
    let mut out = Verified::default();
    for r in results {
        out.lower_q = out.lower_q.max(r.lower_q);
        out.upper_q = match (out.upper_q, r.upper_q) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        out.lower_p.extend(r.lower_p.iter().copied());
        out.upper_p.extend(r.upper_p.iter().copied());
        if let Some(x) = &r.upper_p_all_except {
            out.upper_p_all_except = match out.upper_p_all_except.take() {
                Some(y) if y.1 <= x.1 => Some(y),
                _ => Some(x.clone()),
            };
        }
        if out.composition.is_none() {
            out.composition = r.composition.clone();
        }
    }
    // rank_Q >= rank_p, so a lower bound mod p is a lower bound over Q (an upper bound mod p bounds nothing over Q)
    for &(_, l) in &out.lower_p {
        out.lower_q = out.lower_q.max(Some(l));
    }
    out.lower_p.sort_unstable();
    out.lower_p.dedup();
    out.upper_p.sort_unstable();
    out.upper_p.dedup();
    out
}

/// Betti numbers over one field from the dimensions `dims[k]` (number of k-cells) and the ranks `ranks[k]` of
/// `d_{k+1}: C_{k+1} -> C_k` (`ranks.len() == dims.len() - 1`): `b_k = dims[k] - rank d_k - rank d_{k+1}`.
pub fn betti(dims: &[u64], ranks: &[u64]) -> Result<Vec<u64>, CertError> {
    if ranks.len() + 1 != dims.len() {
        return Err(CertError::Malformed("ranks.len() must be dims.len() - 1"));
    }
    (0..dims.len())
        .map(|k| {
            let below = if k == 0 { 0 } else { ranks[k - 1] };
            let above = ranks.get(k).copied().unwrap_or(0);
            dims[k]
                .checked_sub(below + above)
                .ok_or(CertError::Invalid("ranks exceed the dimensions"))
        })
        .collect()
}

// ------------------------------------------------------------------------------------------------ RankRecord

/// How a Wiedemann sequence ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Termination {
    /// The full `N/b_u + N/b_v + c` terms: the reading is a lower bound for every seed.
    Full,
    /// Early termination (opt-in): heuristic, never a lower bound; can exceed the true rank by up to `b`.
    EarlyHeuristic {
        /// the threshold
        stable_steps: u64,
        /// the step it stopped at
        step: u64,
    },
}

/// The status of a reported rank.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RankStatus {
    /// Lower and upper certificates met over Q.
    ProvenOverQ,
    /// Lower and upper certificates met mod p.
    ProvenModP,
    /// A Wiedemann reading after full-length runs: "lower bound, k seeds, primes {...}".
    LowerBound,
    /// An early-terminated reading: not a bound.
    Heuristic,
}

/// A text record of one reported rank (key = value lines, format-versioned): matrix id, primes, seeds, method, the
/// bound and its status, library version, `Sampler::VERSION`, termination.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RankRecord {
    /// the matrix
    pub id: MatrixId,
    /// the rank value
    pub rank: u64,
    /// its status
    pub status: RankStatus,
    /// the primes used
    pub primes: Vec<u64>,
    /// the seeds used
    pub seeds: Vec<u64>,
    /// e.g. "wiedemann/diagonal", "structured", "kernel-dense"
    pub method: String,
    /// termination of the Wiedemann runs (`Full` for elimination)
    pub termination: Termination,
    /// block sizes (b_u, b_v), 0 for elimination
    pub blocks: (u64, u64),
    /// sequence steps
    pub steps: u64,
    /// `Sampler::VERSION`
    pub sampler_version: u32,
    /// the library version
    pub library: String,
}

/// The format version of [`RankRecord::to_text`].
pub const RANK_RECORD_FORMAT: u32 = 1;

fn hex(d: &[u8; 32]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut d = [0u8; 32];
    for (k, b) in d.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * k..2 * k + 2)?, 16).ok()?;
    }
    Some(d)
}

fn list(v: &[u64]) -> String {
    v.iter()
        .map(|x| x.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

impl RankRecord {
    /// A record of a Wiedemann reading: [`RankStatus::LowerBound`] after full-length runs, [`RankStatus::Heuristic`]
    /// after early termination (which can then never be combined into a proven claim).
    #[allow(clippy::too_many_arguments)]
    pub fn wiedemann(
        id: MatrixId,
        rank: u64,
        primes: Vec<u64>,
        seeds: Vec<u64>,
        method: &str,
        termination: Termination,
        blocks: (u64, u64),
        steps: u64,
    ) -> Self {
        let status = match termination {
            Termination::Full => RankStatus::LowerBound,
            Termination::EarlyHeuristic { .. } => RankStatus::Heuristic,
        };
        Self {
            id,
            rank,
            status,
            primes,
            seeds,
            method: method.to_string(),
            termination,
            blocks,
            steps,
            sampler_version: super::field::Sampler::VERSION,
            library: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    /// A record of a proven rank from verified certificates that meet (`Err` unless they do).
    pub fn proven(
        id: MatrixId,
        v: &Verified,
        p: Option<u64>,
        method: &str,
    ) -> Result<Self, CertError> {
        let (rank, status, primes) = match p {
            None => (
                v.rank_q()
                    .ok_or(CertError::Invalid("bounds over Q do not meet"))?,
                RankStatus::ProvenOverQ,
                vec![],
            ),
            Some(p) => (
                v.rank_p(p)
                    .ok_or(CertError::Invalid("bounds mod p do not meet"))?,
                RankStatus::ProvenModP,
                vec![p],
            ),
        };
        Ok(Self {
            id,
            rank,
            status,
            primes,
            seeds: vec![],
            method: method.to_string(),
            termination: Termination::Full,
            blocks: (0, 0),
            steps: 0,
            sampler_version: super::field::Sampler::VERSION,
            library: env!("CARGO_PKG_VERSION").to_string(),
        })
    }

    /// Can this record serve as a lower bound in a certificate or a CRT / proven claim? Never for a heuristic one.
    pub fn is_bound(&self) -> bool {
        !matches!(self.status, RankStatus::Heuristic)
    }

    /// The human-readable statement: "proven over Q", "proven mod p", "lower bound, k seeds, primes {...}", or
    /// "heuristic (early termination), not a bound".
    pub fn statement(&self) -> String {
        match self.status {
            RankStatus::ProvenOverQ => "proven over Q".into(),
            RankStatus::ProvenModP => format!("proven mod {}", list(&self.primes)),
            RankStatus::LowerBound => format!(
                "lower bound, {} seeds, primes {{{}}}",
                self.seeds.len(),
                list(&self.primes)
            ),
            RankStatus::Heuristic => "heuristic (early termination), not a bound".into(),
        }
    }

    /// The record as `key = value` lines.
    pub fn to_text(&self) -> String {
        let status = match self.status {
            RankStatus::ProvenOverQ => "proven-q",
            RankStatus::ProvenModP => "proven-p",
            RankStatus::LowerBound => "lower-bound",
            RankStatus::Heuristic => "heuristic",
        };
        let term = match self.termination {
            Termination::Full => "full".to_string(),
            Termination::EarlyHeuristic { stable_steps, step } => {
                format!("early-heuristic:{stable_steps}:{step}")
            }
        };
        format!(
            "format = lamellar-solvers/rank-record/v{RANK_RECORD_FORMAT}\nnrows = {}\nncols = {}\nnnz = {}\ndigest = {}\n\
             rank = {}\nstatus = {status}\nstatement = {}\nprimes = {}\nseeds = {}\nmethod = {}\ntermination = {term}\n\
             blocks = {},{}\nsteps = {}\nsampler_version = {}\nlibrary = {}\n",
            self.id.nrows,
            self.id.ncols,
            self.id.nnz,
            hex(&self.id.digest),
            self.rank,
            self.statement(),
            list(&self.primes),
            list(&self.seeds),
            self.method,
            self.blocks.0,
            self.blocks.1,
            self.steps,
            self.sampler_version,
            self.library
        )
    }

    /// Parse [`Self::to_text`].
    pub fn parse(s: &str) -> Result<Self, CertError> {
        let kv: Vec<(&str, &str)> = s.lines().filter_map(|l| l.split_once(" = ")).collect();
        let get = |k: &str| {
            kv.iter()
                .find(|x| x.0 == k)
                .map(|x| x.1)
                .ok_or_else(|| CertError::Parse(format!("missing {k}")))
        };
        let num = |k: &str| -> Result<u64, CertError> {
            get(k)?
                .parse()
                .map_err(|_| CertError::Parse(format!("bad {k}")))
        };
        let nums = |k: &str| -> Result<Vec<u64>, CertError> {
            let v = get(k)?;
            if v.is_empty() {
                return Ok(vec![]);
            }
            v.split(',')
                .map(|x| x.parse().map_err(|_| CertError::Parse(format!("bad {k}"))))
                .collect()
        };
        if get("format")? != format!("lamellar-solvers/rank-record/v{RANK_RECORD_FORMAT}") {
            return Err(CertError::Parse("unknown format".into()));
        }
        let status = match get("status")? {
            "proven-q" => RankStatus::ProvenOverQ,
            "proven-p" => RankStatus::ProvenModP,
            "lower-bound" => RankStatus::LowerBound,
            "heuristic" => RankStatus::Heuristic,
            _ => return Err(CertError::Parse("bad status".into())),
        };
        let t = get("termination")?;
        let termination = if t == "full" {
            Termination::Full
        } else {
            let mut it = t
                .strip_prefix("early-heuristic:")
                .ok_or(CertError::Parse("bad termination".into()))?
                .split(':');
            let a = it.next().and_then(|x| x.parse().ok());
            let b = it.next().and_then(|x| x.parse().ok());
            match (a, b) {
                (Some(stable_steps), Some(step)) => {
                    Termination::EarlyHeuristic { stable_steps, step }
                }
                _ => return Err(CertError::Parse("bad termination".into())),
            }
        };
        if matches!(termination, Termination::EarlyHeuristic { .. })
            && status != RankStatus::Heuristic
        {
            return Err(CertError::Parse(
                "an early-terminated rank must be heuristic".into(),
            ));
        }
        let blocks = nums("blocks")?;
        Ok(Self {
            id: MatrixId {
                nrows: num("nrows")?,
                ncols: num("ncols")?,
                nnz: num("nnz")?,
                digest: unhex(get("digest")?).ok_or(CertError::Parse("bad digest".into()))?,
            },
            rank: num("rank")?,
            status,
            primes: nums("primes")?,
            seeds: nums("seeds")?,
            method: get("method")?.to_string(),
            termination,
            blocks: (
                blocks.first().copied().unwrap_or(0),
                blocks.get(1).copied().unwrap_or(0),
            ),
            steps: num("steps")?,
            sampler_version: num("sampler_version")? as u32,
            library: get("library")?.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modp::elim::tests::{boundary, planted, rp2, subsets};

    #[test]
    fn partial_ids_combine_to_the_serial_id() {
        let a = CsrMatrix::from_dense(
            &[vec![1, 0, -3], vec![0, 0, 0], vec![7, 2, 0], vec![0, -1, 5]],
            3,
        );
        let want = matrix_id(&a);
        let row = |i: usize| -> (u64, Vec<(u64, i64)>) {
            let (c, v) = a.row(i);
            // unsorted on purpose: partial_id sorts
            let mut e: Vec<(u64, i64)> = c.iter().zip(v).map(|(&c, &v)| (c as u64, v)).collect();
            e.reverse();
            (i as u64, e)
        };
        // split the rows into parts and add them up by hand, as the all-reduce does
        for split in 0..=4 {
            let p1 = partial_id((0..split).map(row));
            let p2 = partial_id((split..4).map(row));
            let mut h = p1.0;
            add256(&mut h, &p2.0);
            assert_eq!(finish_id(4, 3, p1.1 + p2.1, &h), want);
        }
        let all = partial_id((0..4).map(row));
        let id = combine_id(&mut crate::comm::SerialComm, 4, 3, all).unwrap();
        assert_eq!(id, want);
    }

    #[test]
    fn digest_is_layout_independent() {
        let a = planted(30, 20, 12, 3, &[], 30);
        let id = matrix_id(&a);
        // the same rows hashed in blocks and combined in any order give the same digest
        let mut h = [0u8; 32];
        for i in (0..30).rev() {
            let (c, v) = a.row(i);
            add256(
                &mut h,
                &row_hash(i as u64, c.iter().zip(v).map(|(&c, &v)| (c as u64, v))),
            );
        }
        assert_eq!(finish_id(30, 20, a.nnz(), &h), id);
        let mut b = a.clone();
        if let Some(v) = b.vals.first_mut() {
            *v += 1;
        }
        assert_ne!(matrix_id(&b), id);
        assert_ne!(serial_digest(&a), serial_digest(&b));
    }

    #[test]
    fn corrupted_certificates_fail() {
        let a = planted(20, 24, 9, 5, &[], 30);
        let f = Mont64::new(1_000_003).unwrap();
        let crate::modp::elim::KernelResult {
            rank_cert: lb,
            kernel_cert: k,
            ..
        } = crate::modp::elim::kernel_certificate(
            &a.to_small::<i32>().unwrap(),
            &f,
            crate::modp::elim::KernelRoute::DenseRref,
            false,
        )
        .unwrap();
        verify(&a, &lb).unwrap();
        verify(&a, &k).unwrap();
        // wrong matrix
        let other = planted(20, 24, 9, 6, &[], 30);
        assert_eq!(verify(&other, &k), Err(CertError::WrongMatrix));
        // one entry changed
        let Certificate::KernelModp {
            id,
            p,
            free,
            mut vectors,
        } = k.clone()
        else {
            panic!()
        };
        // change a pivot coordinate of a vector with one (scaling a unit vector would still be a kernel basis)
        let t = vectors.iter().position(|v| v.idx.len() >= 2).unwrap();
        vectors[t].vals[0] = (vectors[t].vals[0] + 1) % p;
        assert!(
            verify(
                &a,
                &Certificate::KernelModp {
                    id,
                    p,
                    free: free.clone(),
                    vectors: vectors.clone()
                }
            )
            .is_err()
        );
        // dependent vectors
        let Certificate::KernelModp { mut vectors, .. } = k.clone() else {
            panic!()
        };
        vectors[1] = vectors[0].clone();
        assert!(
            verify(
                &a,
                &Certificate::KernelModp {
                    id,
                    p,
                    free,
                    vectors
                }
            )
            .is_err()
        );
        // a singular "pivot" block
        let Certificate::RankLowerBound {
            id,
            p,
            rows,
            mut cols,
        } = lb
        else {
            panic!()
        };
        cols[0] = (0..24).find(|c| !cols.contains(c)).unwrap();
        cols.sort_unstable();
        let r = verify(&a, &Certificate::RankLowerBound { id, p, rows, cols });
        // a different column set may still be nonsingular; when it verifies, its bound must be true
        if let Ok(v) = r {
            assert!(v.lower_q.unwrap() <= 9);
        }
    }

    #[test]
    fn kernel_z_minor_and_bad_primes() {
        // A = [[2, 1]]: kernel over Z spanned by (1, -2); the minor on free = {0} is 1
        let a = CsrMatrix::from_dense(&[vec![2i64, 1]], 2);
        let id = matrix_id(&a);
        let v = SparseVecZ {
            idx: vec![0, 1],
            vals: vec![BigInt::from(1), BigInt::from(-2)],
        };
        let c = Certificate::KernelZ {
            id,
            free: vec![0],
            vectors: vec![v],
        };
        let r = verify(&a, &c).unwrap();
        assert_eq!(r.upper_q, Some(1));
        assert_eq!(r.rank_p(3), None); // no lower bound
        // with the free coordinate 1 the minor is -2: no rank_p bound at p = 2 (M5a)
        let v = SparseVecZ {
            idx: vec![0, 1],
            vals: vec![BigInt::from(1), BigInt::from(-2)],
        };
        let c = Certificate::KernelZ {
            id,
            free: vec![1],
            vectors: vec![v],
        };
        let r = verify(&a, &c).unwrap();
        let (m, b) = r.upper_p_all_except.clone().unwrap();
        assert_eq!((m, b), (BigUint::from(2u32), 1));
        let lb = Verified {
            lower_p: vec![(2, 1), (3, 1)],
            ..Default::default()
        };
        let all = combine(&[r, lb]);
        assert_eq!(all.rank_p(3), Some(1));
        assert_eq!(all.rank_p(2), None, "2 divides the minor: no bound at 2");
        // a non-kernel vector fails
        let bad = SparseVecZ {
            idx: vec![0],
            vals: vec![BigInt::from(1)],
        };
        assert!(
            verify(
                &a,
                &Certificate::KernelZ {
                    id,
                    free: vec![0],
                    vectors: vec![bad]
                }
            )
            .is_err()
        );
    }

    /// The column-by-column check with a stored transpose (the implementation before the row-wise one), as the
    /// reference for its verdict.
    fn composition_by_columns(
        d_k: &CsrMatrix<i64>,
        d_k1: &CsrMatrix<i64>,
    ) -> Result<(), CertError> {
        if d_k.ncols != d_k1.nrows {
            return Err(CertError::Malformed("shapes"));
        }
        let mut acc: Vec<i128> = vec![0; d_k.nrows];
        let mut big: Vec<Option<BigInt>> = vec![None; d_k.nrows];
        let dt = d_k.transpose();
        for j in 0..d_k1.ncols {
            acc.fill(0);
            big.iter_mut().for_each(|b| *b = None);
            let mut touched = Vec::new();
            for l in 0..d_k1.nrows {
                let (c, v) = d_k1.row(l);
                let Ok(pos) = c.binary_search(&(j as u32)) else {
                    continue;
                };
                let b = v[pos] as i128;
                let (ri, rv) = dt.row(l);
                for (&i, &a) in ri.iter().zip(rv) {
                    let iu = i as usize;
                    touched.push(iu);
                    match (a as i128)
                        .checked_mul(b)
                        .and_then(|t| acc[iu].checked_add(t))
                    {
                        Some(s) if big[iu].is_none() => acc[iu] = s,
                        _ => {
                            let cur = big[iu].take().unwrap_or_else(|| BigInt::from(acc[iu]));
                            big[iu] = Some(cur + BigInt::from(a) * BigInt::from(b as i64));
                        }
                    }
                }
            }
            for &i in &touched {
                let nz = match &big[i] {
                    Some(b) => !b.is_zero(),
                    None => acc[i] != 0,
                };
                if nz {
                    return Err(CertError::Invalid("D_k D_{k+1} has a nonzero entry"));
                }
            }
        }
        Ok(())
    }

    /// `[A A]` and `[C; -C]`: the product `A C - A C` is zero, with cancellation across different inner indices;
    /// entries up to `2^bits` in magnitude. With `bits = 62` the entries are positive, so with a few output columns
    /// the partial sums of the `A C` half overflow i128 (the big-integer path).
    fn cancelling_pair(
        r: usize,
        s: usize,
        t: usize,
        per_row: usize,
        bits: u32,
        seed: u64,
    ) -> (CsrMatrix<i64>, CsrMatrix<i64>) {
        let mut st = seed;
        let mut next = move || {
            st = st
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            st >> 1
        };
        let val = move |x: u64| {
            let m = 1i64 << bits;
            let v = if bits >= 62 {
                (x % m as u64) as i64
            } else {
                (x % (2 * m as u64)) as i64 - m
            };
            if v == 0 { 1 } else { v }
        };
        let mut ta = Vec::new();
        for i in 0..r {
            for _ in 0..per_row {
                let l = (next() % s as u64) as u32;
                let v = val(next());
                ta.push((i as u32, l, v));
                ta.push((i as u32, l + s as u32, v));
            }
        }
        let mut tc = Vec::new();
        for l in 0..s {
            for _ in 0..per_row {
                let j = (next() % t as u64) as u32;
                let v = val(next());
                tc.push((l as u32, j, v));
                tc.push(((l + s) as u32, j, -v));
            }
        }
        let a = CsrMatrix::from_triplets(r, 2 * s, ta, |a, _| a, |a| a == 0).unwrap();
        let c = CsrMatrix::from_triplets(2 * s, t, tc, |a, _| a, |a| a == 0).unwrap();
        (a, c)
    }

    /// The row-wise check gives the column-wise verdict: on the boundary cases, a full simplex, and large random
    /// cancelling pairs (small and 62-bit entries), each also with one entry changed.
    #[test]
    fn composition_rowwise_matches_columns() {
        let (v, e, t) = rp2();
        let mut cases = vec![(boundary(&v, &e), boundary(&e, &t))];
        let s1 = subsets(9, 1);
        let s2 = subsets(9, 2);
        let s3 = subsets(9, 3);
        let s4 = subsets(9, 4);
        cases.push((boundary(&s1, &s2), boundary(&s2, &s3)));
        cases.push((boundary(&s2, &s3), boundary(&s3, &s4)));
        cases.push(cancelling_pair(3000, 2500, 4000, 6, 20, 1));
        cases.push(cancelling_pair(400, 300, 500, 12, 62, 2));
        cases.push(cancelling_pair(200, 300, 4, 12, 62, 4));
        cases.push(cancelling_pair(50, 40, 60, 3, 62, 3));
        let mut errs = 0;
        for (k, (a, c)) in cases.into_iter().enumerate() {
            assert_eq!(
                verify_composition_exact(&a, &c),
                composition_by_columns(&a, &c),
                "case {k}"
            );
            assert_eq!(verify_composition_exact(&a, &c), Ok(()), "case {k}");
            // one entry of D_{k+1} changed (its first and its middle entry), and one of D_k
            for at in [0, c.vals.len() / 2] {
                let mut bad = c.clone();
                bad.vals[at] = if bad.vals[at] == -1 {
                    1
                } else {
                    bad.vals[at] + 1
                };
                let want = composition_by_columns(&a, &bad);
                assert_eq!(verify_composition_exact(&a, &bad), want, "case {k} at {at}");
                errs += want.is_err() as usize;
            }
            let mut bad = a.clone();
            let at = a.vals.len() / 3;
            bad.vals[at] = if bad.vals[at] == 1 { 2 } else { 1 };
            assert_eq!(
                verify_composition_exact(&bad, &c),
                composition_by_columns(&bad, &c),
                "case {k}, D_k changed"
            );
        }
        assert!(errs >= 8, "too few nonzero products: {errs}");
    }

    #[test]
    fn compositions() {
        let (v, e, t) = rp2();
        let d1 = boundary(&v, &e);
        let d2 = boundary(&e, &t);
        verify_composition_exact(&d1, &d2).unwrap();
        let mut bad = d2.clone();
        bad.vals[0] = -bad.vals[0];
        assert!(verify_composition_exact(&d1, &bad).is_err());
        let s = subsets(5, 3);
        let _ = s;
        assert_eq!(
            verify_composition_exact(&d1, &d1),
            Err(CertError::Malformed("shapes"))
        );
        // a random check without an entry bound proves only "zero mod p" (M5b)
        let ev = CompositionEvidence::Random {
            primes: vec![1_000_003],
            trials: 2,
            seed: 1,
            entry_bound: None,
        };
        assert_eq!(
            composition_statement(&ev),
            CompositionStatement::ZeroModP {
                primes: vec![1_000_003]
            }
        );
        let ev = CompositionEvidence::Random {
            primes: vec![1_000_003],
            trials: 2,
            seed: 1,
            entry_bound: Some(6),
        };
        assert!(matches!(
            composition_statement(&ev),
            CompositionStatement::ZeroOverZWithProbability { .. }
        ));
        assert_eq!(betti(&[6, 15, 10], &[5, 10]).unwrap(), vec![1, 0, 0]);
        assert_eq!(betti(&[6, 15, 10], &[5, 9]).unwrap(), vec![1, 1, 1]);
    }

    #[test]
    fn rank_record_round_trip() {
        let a = planted(10, 10, 4, 1, &[], 5);
        let r = RankRecord::wiedemann(
            matrix_id(&a),
            4,
            vec![(1 << 61) - 1],
            vec![1, 2],
            "wiedemann/diagonal",
            Termination::Full,
            (4, 4),
            7,
        );
        assert_eq!(RankRecord::parse(&r.to_text()).unwrap(), r);
        assert_eq!(
            r.statement(),
            "lower bound, 2 seeds, primes {2305843009213693951}"
        );
        let e = RankRecord::wiedemann(
            matrix_id(&a),
            4,
            vec![5],
            vec![1],
            "wiedemann/diagonal",
            Termination::EarlyHeuristic {
                stable_steps: 3,
                step: 9,
            },
            (4, 4),
            9,
        );
        assert!(!e.is_bound());
        assert_eq!(RankRecord::parse(&e.to_text()).unwrap(), e);
        // a forged record claiming a bound after early termination is refused
        let forged = e
            .to_text()
            .replace("status = heuristic", "status = lower-bound");
        assert!(RankRecord::parse(&forged).is_err());
    }
}
