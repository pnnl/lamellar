//! Block Wiedemann over a team: the sequence `S_i = U^T B^i V` (kept on the root PE only), the matrix
//! Berlekamp-Massey step, and the reading rules for rank and minimal polynomial.
//!
//! # The rank operator (design §5.2)
//!
//! For an `m x n` matrix `A` with `m <= n` (otherwise `A^T`), [`RankOperator`] is
//!
//! ```text
//! Diagonal (default):  B = D1 A D2 A^T            (m x m, no padding)
//! Butterfly (option):  B = D1 Bf A D2 A^T Bf^T     (Bf: the generalised butterfly of CEKSTV 2002 Thm 6.2, any m)
//! ```
//!
//! with `D1`, `D2` diagonal, every entry (and every switch) uniform from `S = F_p \ {0}`, drawn by the seeded
//! [`Sampler`] from its global index. The statements relied on, from Chen, Eberly, Kaltofen, Saunders, Turner and
//! Villard 2002 (CEKSTV, "Efficient matrix preconditioners for black box linear algebra") and Kaltofen and Villard
//! 2004 ("On the complexity of computing determinants"):
//!
//! 1. `rank (A D2 A^T) = rank A` with probability `>= 1 - r/|S|` (Cauchy-Binet; `D2` repairs isotropy: `[1 2]` over
//!    F_5 has `A A^T = 0`).
//! 2. CEKSTV 2002 Thm 4.5: for symmetric `M` and `S ⊆ F \ {0}`, `D1 M` has a nilpotent block of size > 1 with
//!    probability `<= (m - rank M)/|S|`.
//! 3. CEKSTV 2002 Thm 4.2: `D1 M` is cyclic up to nilpotent blocks with probability `>= 1 - m(m-1)/|S|`.
//! 4. Kaltofen-Villard 2004 §4: for `U`, `V` uniform from `S`, `det F` is the product of the first `min(b, phi)`
//!    invariant factors of `xI - B` except with probability `<= 2 nu/|S|`, `nu <= m`.
//!
//! Together: one seed fails with probability at most `(m^2 + 2m)/(p - 1)` (about `4.3e-5` at `m = 1e7`,
//! `p = 2^61 - 1`; useless for 31-bit primes above `m` of about `4.6e4`: use the 61-bit primes). `Diagonal` does
//! not give generic rank profile; rank does not need it. `Butterfly` gives it (Thm 6.3: the first `r` rows of
//! `Bf A` are independent with probability `>= 1 - r ceil(log2 m)/|S|`) at a cost of two butterflies per
//! application, for callers that need leading-minor certificates.
//!
//! # The reading rules (design §5.3)
//!
//! - **Rank:** `r = deg det F - v_x(det F)`. After a full-length run this is a lower bound on `rank B <= rank A` for
//!   every `U`, `V` and every preconditioner (Kaltofen-Villard 2004 Thm 2.12; Lean `block_wiedemann_rank_le`).
//! - **Minimal polynomial:** the largest invariant factor of `F` (`det F / gcd` of its `(b-1)`-minors): it divides
//!   `minpoly(B)` and equals it with high probability.
//!
//! # Early termination (design §5.5)
//!
//! Off by default (`stable_steps = 0`): the sequence runs to `ceil(N/b_u) + ceil(N/b_v) + 2` terms. With
//! `stable_steps > 0` the root runs the Berlekamp-Massey step online and stops once the candidate generator has not
//! changed (nominal degrees unchanged, discrepancies zero) for `stable_steps` consecutive terms; the flag travels in
//! the next step's all-reduce, so every PE stops after the same step (one extra operator application). **Such a
//! rank is heuristic, NOT a lower bound: a premature reading can exceed the true rank by up to `b`.** Record it with
//! [`Termination::EarlyHeuristic`](crate::modp::cert::Termination).
//!
//! # Cost and memory (design §5.4, §9)
//!
//! About `2N/b` steps, each one application of `B` (`2 nnz(A) b` multiply-adds plus the diagonals; at most `b N
//! ceil(log2 N)` switch multiplications more with `Butterfly`), a local `b_u x N` by `N x b_v` projection and one
//! all-reduce of `2 b_u b_v + 2` words. Berlekamp-Massey on the root: about `4 b N^2` field operations with
//! [`BmMethod::Iterative`], or `O(b^(w-1) N log^2(N/b))` with [`BmMethod::DivideAndConquer`] (`w` about 3 for `b <=
//! 32`; 16 to 18 times faster than `Iterative` at `N = 10^4`). Memory per PE: the local rows of `A`, about `(2 + c) b`
//! vectors of the operator size, the `n x b` intermediate block of the larger dimension with its halo and scatter
//! slots; on the root, the sequence (`2 b N` residues) and the BM state (with `DivideAndConquer`, a few times the
//! sequence for the basis products; BM design note §8).

#![forbid(unsafe_code)]

/// A phase mark for the bench's memory trace (test builds only; nothing otherwise).
macro_rules! trace_mark {
    ($bytes:expr, $($fmt:tt)*) => {
        #[cfg(test)]
        $crate::modp::wiedemann::trace::mark($bytes, || format!($($fmt)*));
    };
}

/// The value of an expression, its wall time added to a phase of the bench's breakdown (test builds only).
macro_rules! timed {
    ($phase:expr, $e:expr) => {{
        #[cfg(test)]
        let t0 = std::time::Instant::now();
        let r = $e;
        #[cfg(test)]
        $crate::modp::wiedemann::trace::add_time($phase, t0);
        r
    }};
}

mod bm;
mod ckpt;
mod ntt;
pub(crate) mod operator;
mod pmat;
mod pmbasis;
mod poly;
#[cfg(test)]
mod trace;

pub use ckpt::WiedemannCheckpoint;
pub use operator::{OperatorError, RankOperator, RankOperatorOpts, butterfly_switch_count};

use super::field::{PrimeField, Sampler};
use super::{ModpError, ModpFailure};
use crate::CallbackError;
use crate::comm::{Comm, ReduceOp, any_failed};
pub use crate::layout::{DistOperator, check_layout};
pub use crate::outcome::{Outcome, Start};
use std::ops::Range;
use std::time::Instant;

pub(crate) const STREAM_U: u64 = 0x5501;
pub(crate) const STREAM_V: u64 = 0x5602;
pub(crate) const STREAM_D1: u64 = 0xD101;
pub(crate) const STREAM_D2: u64 = 0xD202;
pub(crate) const STREAM_BF: u64 = 0xBF03;

/// A square black-box operator `B` (`N x N`) over `F`, distributed by rows (one contiguous block per PE).
///
/// `field` and `apply` are required; `apply_block` (the column loop over `apply`) and `ident` are provided: the
/// same pair as krylov's [`HermitianOperator`](crate::krylov::HermitianOperator). Elements are in the field's
/// internal form `F::Elem` (see the element rule in the [`modp`](crate::modp) documentation).
///
/// The layout (`global_len` = `N`, `local_range` = this PE's rows, used to draw layout-independent projections)
/// comes from the supertrait [`DistOperator`].
pub trait ModpOperator<F: PrimeField>: DistOperator {
    /// The operator's error.
    type Error: std::error::Error + Send + Sync + 'static;
    /// The field.
    fn field(&self) -> &F;
    /// `y = B x` on this PE's rows. **Collective.** `x.len() == y.len() == local_len`; `y` fully overwritten. All
    /// PEs or none: either every collective call inside completes on this PE, or none is made before returning
    /// `Err`. Required; an operator whose kernel is a fixed-width block can write it with [`apply_via_block`].
    fn apply(&mut self, x: &[F::Elem], y: &mut [F::Elem]) -> Result<(), Self::Error>;
    /// `Y = B X` for a block of `b` vectors, row-major `local_len x b` (`x[i * b + j]`). **Collective.**
    ///
    /// Provided: the column loop over [`apply`](Self::apply), `b` sets of `apply`'s collective calls in column
    /// order, every column applied even after one fails, the first error returned (all or none); two scratch
    /// vectors of `local_len` elements per call. With lengths other than `local_len * b` the result in `y` is
    /// unspecified (the default pads and truncates so that the collective calls still match; debug builds assert);
    /// the library checks the lengths before it calls. Every PE passes the same `b`.
    ///
    /// An override (one halo exchange of width `b`) must give the same result as the column loop; with exact
    /// arithmetic every correct override does. [`check_apply_block`] tests it. The Wiedemann sequence calls
    /// `apply_block` with `b = ` the number of columns.
    fn apply_block(
        &mut self,
        b: usize,
        x: &[F::Elem],
        y: &mut [F::Elem],
    ) -> Result<(), Self::Error> {
        let n = self.local_len();
        let zero = self.field().zero();
        crate::layout::column_loop(n, b, zero, x, y, |xc, yc| self.apply(xc, yc))
    }
    /// **Collective** when it returns `Some` (every PE of the operator calls it). The operator's identity for
    /// checkpoints (§19 item 7 of the design): [`RankOperator`] returns the [`MatrixId`](crate::modp::cert::MatrixId)
    /// of its matrix and its parameters. The default returns `Ok(None)` without communicating; such an operator
    /// cannot be checkpointed by [`block_wiedemann_checkpointed`] (implement this method, for example with
    /// [`cert::matrix_id_dist`](crate::modp::cert) of the operator's matrix).
    fn ident(&self, comm: &mut dyn Comm) -> Result<Option<OperatorIdent>, crate::comm::CommError> {
        let _ = comm;
        Ok(None)
    }
}

impl<F: PrimeField, O: ModpOperator<F> + ?Sized> ModpOperator<F> for &mut O {
    type Error = O::Error;
    fn field(&self) -> &F {
        (**self).field()
    }
    fn apply(&mut self, x: &[F::Elem], y: &mut [F::Elem]) -> Result<(), Self::Error> {
        (**self).apply(x, y)
    }
    fn apply_block(
        &mut self,
        b: usize,
        x: &[F::Elem],
        y: &mut [F::Elem],
    ) -> Result<(), Self::Error> {
        (**self).apply_block(b, x, y)
    }
    fn ident(&self, comm: &mut dyn Comm) -> Result<Option<OperatorIdent>, crate::comm::CommError> {
        (**self).ident(comm)
    }
}

/// `y = B x` through `op.apply_block(w, ..)`: `x` as column 0 of an otherwise zero `local_len x w` block (the cost
/// of one width-`w` product, `w` single products). For an operator whose natural kernel is a fixed-width block:
/// write `apply` with this and override `apply_block` (the default `apply_block` calls `apply`, so calling this
/// from `apply` without the override recurses). Exact for a linear operator. **Collective**, like `apply_block`.
pub fn apply_via_block<F: PrimeField, Op: ModpOperator<F> + ?Sized>(
    op: &mut Op,
    w: usize,
    x: &[F::Elem],
    y: &mut [F::Elem],
) -> Result<(), Op::Error> {
    let zero = op.field().zero();
    crate::layout::embed_column(w, zero, x, y, |w, xb, yb| op.apply_block(w, xb, yb))
}

/// **Collective.** Whether `op.apply_block(b, x, ..)` equals the column loop over `op.apply` (the definition of
/// `apply_block`), on every PE: `Ok(true)` on every PE if so. `x` is this PE's row-major `local_len x b` block in
/// the field's internal form (`Shape` otherwise, agreed). For an application's test suite.
#[must_use = "`Ok(false)` means apply_block disagrees with the column loop over apply"]
pub fn check_apply_block<F: PrimeField, Op: ModpOperator<F>, C: Comm + ?Sized>(
    op: &mut Op,
    comm: &mut C,
    b: usize,
    x: &[F::Elem],
) -> Result<bool, ModpError<Op::Error>> {
    let n = op.local_len();
    let zero = op.field().zero();
    let shape = if x.len() == n * b {
        Ok(())
    } else {
        Err(ModpError::Shape {
            what: "x block",
            expected: (n * b) as u64,
            got: x.len() as u64,
        })
    };
    crate::error::agree(comm, shape, false)?;
    let mut y1 = vec![zero; n * b];
    let r = op.apply_block(b, x, &mut y1);
    crate::error::agree(comm, r.map_err(ModpError::Operator), false)?;
    let mut y2 = vec![zero; n * b];
    let r = crate::layout::column_loop(n, b, zero, x, &mut y2, |xc, yc| op.apply(xc, yc));
    crate::error::agree(comm, r.map_err(ModpError::Operator), false)?;
    Ok(!any_failed(comm, y1 != y2)?)
}

/// The identity of an operator, recorded in Wiedemann checkpoints ([`WiedemannCheckpoint::new`]): the
/// partition-independent [`MatrixId`](crate::modp::cert::MatrixId) of its matrix and a description of the other
/// parameters (preconditioner, side, `precond_seed`). A resume against another operator is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct OperatorIdent {
    /// the matrix
    pub matrix: crate::modp::cert::MatrixId,
    /// the other parameters, one line
    pub params: String,
}

impl OperatorIdent {
    /// An identity from a matrix id and a parameter description (newlines are replaced by spaces).
    pub fn new(matrix: crate::modp::cert::MatrixId, params: impl Into<String>) -> Self {
        Self {
            matrix,
            params: params.into().replace(['\n', '\r'], " "),
        }
    }
}

/// The preconditioner of [`RankOperator`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Preconditioner {
    /// `D1 A D2 A^T` (decision, 20 Dec 2026). Rank and minimal polynomial with failure probability at most
    /// `(m^2 + 2m)/|S|`. No butterfly, no padding. Does not give generic rank profile, which rank does not need.
    #[default]
    Diagonal,
    /// `D1 Bf A D2 A^T Bf^T`, with the generalised (non-power-of-two) butterfly of CEKSTV 2002 Thm 6.2. No padding.
    /// Opt-in, for callers that need generic rank profile. Same rank bound as `Diagonal`.
    Butterfly,
}

/// What [`block_wiedemann`] reads from the generator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Target {
    /// The minimal polynomial of the operator.
    MinPoly,
    /// The rank of the operator (of `A` for a [`RankOperator`]).
    Rank,
}

/// The matrix Berlekamp-Massey method. Both give the **same generator, bitwise**; the default is
/// `DivideAndConquer { ntt_from: 0 }`, faster at every measured size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BmMethod {
    /// Iterative (an online order basis, Coppersmith / Thomé), about `4 b N^2` field operations. Kept for
    /// comparison and for the online early-termination test.
    Iterative,
    /// Divide and conquer (PM-basis: Giorgi-Jeannerod-Villard 2003; Beckermann-Labahn 1994; Thomé 2002), quasi-linear
    /// in the sequence length: polynomial-matrix products by schoolbook, Karatsuba, then an exact NTT (three primes
    /// below `2^62` and CRT, or one transform when `p` is NTT-friendly). Returns the **same generator, bitwise**, as
    /// `Iterative` (same pivot rule; the transitivity lemma). Runs on the root after the sequence; with early
    /// termination the stop is still decided by the online iterative step. The default.
    DivideAndConquer {
        /// Shorter-input length (coefficients) at and above which products use the NTT; Karatsuba below it.
        /// `0` = the measured default.
        ntt_from: usize,
    },
}

impl Default for BmMethod {
    /// `DivideAndConquer { ntt_from: 0 }`.
    fn default() -> Self {
        BmMethod::DivideAndConquer { ntt_from: 0 }
    }
}

/// The left projection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Projection {
    /// `U` dense, uniform from `S` (default).
    #[default]
    DenseSeeded,
    /// One 1 per row of `U`, in a seeded column (cheap projection; the projection bound of KV 2004 §4 does not
    /// apply as stated).
    UnitSeeded,
}

/// Options of the Wiedemann routines. Build with [`WiedemannOpts::new`] and the `with_` methods (one per field);
/// passed by reference (`&opts`), checked by [`WiedemannOpts::validate`] inside every entry point (agreed: the error
/// is `InvalidOpts` on the failing PE, `Remote` elsewhere).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[must_use]
pub struct WiedemannOpts {
    /// What to read.
    pub target: Target,
    /// `b_u` (rows of `U^T`, >= 1).
    pub block_left: usize,
    /// `b_v` (columns of `V`, >= 1).
    pub block_right: usize,
    /// Seed of the projections (results depend on it, never on the layout).
    pub seed: u64,
    /// Early termination, opt-in and heuristic; 0 (default) runs the full length. See the
    /// [module documentation](self).
    pub stable_steps: usize,
    /// An upper bound on the terms (`NotConverged` if reached first; >= 1 if set).
    pub max_steps: Option<u64>,
    /// The Berlekamp-Massey method (default [`BmMethod::DivideAndConquer`]).
    pub bm: BmMethod,
    /// Memory budget in bytes of [`BmMethod::DivideAndConquer`] on the root: the series matrix, the bases, the
    /// product outputs and their temporaries (not the sequence, which the root holds already). The products split
    /// their columns into blocks to stay within it. `0` (default): three quarters of the root's available memory
    /// when the step starts (Linux `MemAvailable`; no limit where that is unknown). If even the narrowest block does
    /// not fit, the step fails with [`ModpError::Shape`] on the root (`Remote` on the other PEs) instead of running
    /// out of memory. Results never depend on it.
    pub bm_memory: u64,
    /// The left projection.
    pub projection: Projection,
    /// Use rayon in the local kernels and the D&C products. A no-op without the `rayon` feature; never changes
    /// results. Off by default; enable inside `pool.install` (see `TsqrOpts::par`).
    pub par: bool,
}

impl WiedemannOpts {
    /// Defaults: `b_u = b_v = 8`, seed 0, full length, divide-and-conquer BM, dense projection, `par = false`.
    pub fn new(target: Target) -> Self {
        Self {
            target,
            block_left: 8,
            block_right: 8,
            seed: 0,
            stable_steps: 0,
            max_steps: None,
            bm: BmMethod::default(),
            bm_memory: 0,
            projection: Projection::DenseSeeded,
            par: false,
        }
    }

    /// Set [`Self::target`].
    pub fn with_target(mut self, t: Target) -> Self {
        self.target = t;
        self
    }

    /// Set both block sizes.
    pub fn with_blocks(mut self, b_u: usize, b_v: usize) -> Self {
        self.block_left = b_u;
        self.block_right = b_v;
        self
    }

    /// Set [`Self::block_left`].
    pub fn with_block_left(mut self, b_u: usize) -> Self {
        self.block_left = b_u;
        self
    }

    /// Set [`Self::block_right`].
    pub fn with_block_right(mut self, b_v: usize) -> Self {
        self.block_right = b_v;
        self
    }

    /// Set [`Self::seed`].
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// Opt in to early termination after `k` stable terms (heuristic).
    pub fn with_stable_steps(mut self, k: usize) -> Self {
        self.stable_steps = k;
        self
    }

    /// Set [`Self::max_steps`].
    pub fn with_max_steps(mut self, max: Option<u64>) -> Self {
        self.max_steps = max;
        self
    }

    /// Set [`Self::bm`].
    pub fn with_bm(mut self, bm: BmMethod) -> Self {
        self.bm = bm;
        self
    }

    /// Set [`Self::projection`].
    pub fn with_projection(mut self, p: Projection) -> Self {
        self.projection = p;
        self
    }

    /// Set [`Self::par`].
    pub fn with_par(mut self, par: bool) -> Self {
        self.par = par;
        self
    }

    /// Set the memory budget of the divide-and-conquer BM step ([`Self::bm_memory`]; bytes, 0 = the default).
    pub fn with_bm_memory(mut self, bytes: u64) -> Self {
        self.bm_memory = bytes;
        self
    }

    /// Check the options (the same answer on every PE): block sizes `>= 1`, `max_steps >= 1` if set.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.block_left == 0 || self.block_right == 0 {
            return Err("block sizes must be >= 1");
        }
        if self.max_steps == Some(0) {
            return Err("max_steps must be >= 1 if set");
        }
        Ok(())
    }

    /// The full sequence length for an operator of size `n`: `ceil(n/b_u) + ceil(n/b_v) + 2`.
    pub fn full_length(&self, n: u64) -> u64 {
        n.div_ceil(self.block_left.max(1) as u64) + n.div_ceil(self.block_right.max(1) as u64) + 2
    }
}

/// The sequence `S_i = U^T B^i V[:, columns]`, `i = 0..len`, each `b_u x b_v` (here `b_v` = the number of columns
/// computed), canonical residues, row-major, step-major. Held on the root PE only (M6). Append-only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockSequence {
    /// the prime
    pub p: u64,
    /// rows of each term
    pub b_u: usize,
    /// columns of each term
    pub b_v: usize,
    /// the terms
    pub terms: Vec<u64>,
}

impl BlockSequence {
    /// Number of terms.
    pub fn len(&self) -> usize {
        self.terms
            .len()
            .checked_div(self.b_u * self.b_v)
            .unwrap_or(0)
    }

    /// No terms.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Concatenate column groups computed in independent jobs (same `p`, `b_u` and length), in column order.
    pub fn concat_columns(groups: &[BlockSequence]) -> Option<BlockSequence> {
        let first = groups.first()?;
        let len = first.len();
        if groups
            .iter()
            .any(|g| g.p != first.p || g.b_u != first.b_u || g.len() != len)
        {
            return None;
        }
        let bv: usize = groups.iter().map(|g| g.b_v).sum();
        let mut terms = Vec::with_capacity(len * first.b_u * bv);
        for t in 0..len {
            for i in 0..first.b_u {
                for g in groups {
                    let o = t * g.b_u * g.b_v + i * g.b_v;
                    terms.extend_from_slice(&g.terms[o..o + g.b_v]);
                }
            }
        }
        Some(BlockSequence {
            p: first.p,
            b_u: first.b_u,
            b_v: bv,
            terms,
        })
    }
}

/// A minimal right matrix generator `F(x)` (`b x b`, canonical residues): `coeffs[k * b * b + i * b + j]` is the
/// coefficient of `x^k` of entry `(i, j)`, `k = 0..=degree`. The methods that take a field (`det`, `popov`, ...)
/// need one over the generator's prime `p` (checked in debug builds); their results are canonical too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatrixGenerator {
    /// the prime
    pub p: u64,
    /// the size
    pub b: usize,
    /// the largest entry degree
    pub degree: usize,
    /// the coefficients
    pub coeffs: Vec<u64>,
}

impl MatrixGenerator {
    fn to_polymat<F: PrimeField>(&self, f: &F) -> poly::PolyMat<F::Elem> {
        debug_assert_eq!(
            f.modulus(),
            self.p,
            "MatrixGenerator: a field over another prime"
        );
        let b = self.b;
        (0..b)
            .map(|j| {
                (0..b)
                    .map(|i| {
                        let mut p: Vec<F::Elem> = (0..=self.degree)
                            .map(|k| f.from_u64(self.coeffs[k * b * b + i * b + j]))
                            .collect();
                        poly::trim(f, &mut p);
                        p
                    })
                    .collect()
            })
            .collect()
    }

    fn from_polymat<F: PrimeField>(f: &F, m: &poly::PolyMat<F::Elem>) -> Self {
        let b = m.len();
        let degree = m
            .iter()
            .flat_map(|c| c.iter().map(|p| p.len().saturating_sub(1)))
            .max()
            .unwrap_or(0);
        let mut coeffs = vec![0u64; (degree + 1) * b * b];
        for (j, col) in m.iter().enumerate() {
            for (i, p) in col.iter().enumerate() {
                for (k, &c) in p.iter().enumerate() {
                    coeffs[k * b * b + i * b + j] = f.to_canonical(c);
                }
            }
        }
        Self {
            p: f.modulus(),
            b,
            degree,
            coeffs,
        }
    }

    /// `det F`, monic, low degree first (empty if `det F = 0`; `F` must be over `f`'s prime).
    pub fn det<F: PrimeField>(&self, f: &F) -> Vec<u64> {
        let d = poly::monic(f, &poly::det(f, &self.to_polymat(f)));
        d.iter().map(|&c| f.to_canonical(c)).collect()
    }

    /// `(deg det F, v_x(det F))` by column reduction (`None` if `det F = 0`).
    pub fn det_degree_valuation<F: PrimeField>(&self, f: &F) -> Option<(u64, u64)> {
        let m = self.to_polymat(f);
        Some((
            poly::det_degree(f, &m)? as u64,
            poly::det_valuation(f, &m)? as u64,
        ))
    }

    /// The largest invariant factor of `F` (Smith form over `F_p[x]`), monic (empty if `det F = 0`).
    pub fn largest_invariant_factor<F: PrimeField>(&self, f: &F) -> Vec<u64> {
        poly::largest_invariant_factor(f, &self.to_polymat(f))
            .map(|p| p.iter().map(|&c| f.to_canonical(c)).collect())
            .unwrap_or_default()
    }

    /// The column Popov form of `F` (`None` if `det F = 0`): pivots (the last row of maximal degree in each column)
    /// on the diagonal and monic, every other entry of a pivot's row of smaller degree. Unique for the module the
    /// columns span (Neiger 2016, Def. 1.2, transposed), so generators from different methods, or before and after a
    /// resume, are compared in this form (design §5.3). `deg det F` is the sum of its diagonal degrees. Cost
    /// `O(b^3 d^2)`: a comparison and test tool, not on the default path.
    pub fn popov<F: PrimeField>(&self, f: &F) -> Option<MatrixGenerator> {
        poly::popov(f, &self.to_polymat(f)).map(|m| Self::from_polymat(f, &m))
    }

    /// Does `F` generate the sequence (`sum_k S_{i+k} F[:, j]_k = 0` for every `i` with `i + deg_j < len`)?
    pub fn generates<F: PrimeField>(&self, f: &F, seq: &BlockSequence) -> bool {
        let b = self.b;
        if seq.b_v != b {
            return false;
        }
        let m = self.to_polymat(f);
        let bu = seq.b_u;
        let len = seq.len();
        for col in m.iter() {
            let dj = col
                .iter()
                .map(|p| p.len().saturating_sub(1))
                .max()
                .unwrap_or(0);
            for i in 0..len.saturating_sub(dj) {
                for r in 0..bu {
                    let mut s = f.zero();
                    for (l, p) in col.iter().enumerate() {
                        for (k, &c) in p.iter().enumerate() {
                            let t = f.from_u64(seq.terms[(i + k) * bu * b + r * b + l]);
                            s = f.add(s, f.mul(t, c));
                        }
                    }
                    if !f.is_zero(s) {
                        return false;
                    }
                }
            }
        }
        true
    }
}

/// The result of [`block_wiedemann`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MinPolyOrRank {
    /// The largest invariant factor of the generator: a divisor of the minimal polynomial of `B`, equal to it with
    /// high probability. Monic, canonical coefficients, low degree first.
    MinPoly {
        /// the prime
        p: u64,
        /// the coefficients
        coeffs: Vec<u64>,
    },
    /// `r = deg det F - v_x(det F)`. After a full-length run a lower bound for every `U`, `V` and preconditioner,
    /// equal to `rank_p(A)` with probability `>= 1 - (m^2 + 2m)/|S|`. After early termination: heuristic.
    Rank {
        /// the prime
        p: u64,
        /// the rank reading
        rank: u64,
        /// terms of the sequence
        steps: u64,
    },
}

/// Statistics of one run: the deterministic [`WiedemannCounts`] and this PE's [`WiedemannTimings`].
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct WiedemannStats {
    /// deterministic: identical on every PE, checkpointed and restored exactly
    pub counts: WiedemannCounts,
    /// seconds on this PE (informational)
    pub timings: WiedemannTimings,
}

/// The deterministic counters of a run: identical on every PE, bitwise reproducible, restored exactly on resume
/// (a resumed run ends with the counts of an uninterrupted one).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct WiedemannCounts {
    /// terms computed
    pub steps: u64,
    /// operator applications (`apply_block` calls)
    pub applies: u64,
    /// the run stopped early (heuristic)
    pub early: bool,
}

impl WiedemannCounts {
    /// Whether every field is equal (`==` here, as every field is an integer; kept for symmetry with
    /// [`KrylovCounts::bitwise_eq`](crate::krylov::KrylovCounts::bitwise_eq)).
    pub fn bitwise_eq(&self, other: &Self) -> bool {
        self == other
    }
}

/// Seconds on this PE; informational, never compared, and restarted at zero on resume.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct WiedemannTimings {
    /// operator applications (`apply_block`; a [`RankOperator`] reports its butterflies separately,
    /// [`RankOperator::butterfly_seconds`])
    pub apply: f64,
    /// the projections
    pub project: f64,
    /// the all-reduces
    pub allreduce: f64,
    /// Berlekamp-Massey and the reading (root)
    pub bm: f64,
    /// checkpoint callbacks
    pub ckpt: f64,
}

/// Where a sequence stands, for resume: the next term to compute is `step`, from the iterate `x = X_{step - 1}`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SequenceCursor {
    /// terms already computed (`S_0 .. S_{step-1}`)
    pub step: u64,
    /// the index of the iterate `x` (`X_{x_step}`); `x_step = step - 1`
    pub x_step: u64,
    /// this PE's rows of the iterate, canonical residues, row-major `local_len x columns`
    pub x: Vec<u64>,
    /// the terms so far (root; empty elsewhere)
    pub terms: Vec<u64>,
}

impl SequenceCursor {
    /// From the number of terms computed (`step >= 1`), this PE's rows of the iterate `X_{step - 1}` (canonical,
    /// row-major `local_len x columns`) and the root's terms (`S_0 .. S_{step-1}`; empty on the other PEs), as
    /// [`SequenceStep`] hands them to the checkpoint callback. [`sequence`] checks the cursor collectively.
    #[must_use]
    pub fn new(step: u64, x: Vec<u64>, terms: Vec<u64>) -> Self {
        Self {
            step,
            x_step: step.saturating_sub(1),
            x,
            terms,
        }
    }
}

/// One step of [`sequence`], passed to the checkpoint callback after `S_step` has been computed, all-reduced and
/// stored (M10).
pub struct SequenceStep<'a> {
    /// the index of the term just stored
    pub step: u64,
    /// the terms so far (root only; `None` elsewhere)
    pub terms: Option<&'a [u64]>,
    counts: &'a WiedemannCounts,
    iterate: &'a dyn Fn() -> Vec<u64>,
}

impl SequenceStep<'_> {
    /// This PE's rows of `X_step` as canonical residues (computed on demand).
    pub fn iterate(&self) -> Vec<u64> {
        (self.iterate)()
    }
    /// The deterministic counters so far (`steps = step + 1`).
    pub fn counts(&self) -> &WiedemannCounts {
        self.counts
    }
    /// The cursor that resumes after this step: `SequenceCursor::new(step + 1, iterate(), terms)` (the terms are
    /// copied on the root).
    pub fn cursor(&self) -> SequenceCursor {
        SequenceCursor::new(
            self.step + 1,
            self.iterate(),
            self.terms.map(<[u64]>::to_vec).unwrap_or_default(),
        )
    }
}

/// Mod-p sum over the PEs of canonical residues, by 32-bit limbs on the u64 all-reduce (exact for up to 2^32 PEs),
/// with `extra` words summed alongside.
fn allreduce_modp<C: Comm + ?Sized>(
    comm: &mut C,
    p: u64,
    vals: &mut [u64],
    extra: &mut [u64],
) -> Result<(), crate::comm::CommError> {
    let n = vals.len();
    let mut buf = Vec::with_capacity(2 * n + extra.len());
    buf.extend(vals.iter().map(|&v| v & 0xffff_ffff));
    buf.extend(vals.iter().map(|&v| v >> 32));
    buf.extend_from_slice(extra);
    comm.allreduce_u64(&mut buf, ReduceOp::Sum)?;
    for k in 0..n {
        let t = ((buf[n + k] as u128) << 32) + buf[k] as u128;
        vals[k] = (t % p as u128) as u64;
    }
    extra.copy_from_slice(&buf[2 * n..]);
    Ok(())
}

/// `U^T X` (b_u x w, canonical) for this PE's rows.
#[allow(clippy::too_many_arguments)]
fn project<F: PrimeField>(
    f: &F,
    u: &[F::Elem],
    x: &[F::Elem],
    nloc: usize,
    bu: usize,
    w: usize,
    left: Projection,
    ucol: &[usize],
) -> Vec<u64> {
    let mut s = vec![f.zero(); bu * w];
    match left {
        Projection::DenseSeeded => {
            let lazy = f.lazy_terms().max(1) as usize;
            let mut acc = vec![f.acc_zero(); bu * w];
            let mut r0 = 0;
            while r0 < nloc {
                let r1 = (r0 + lazy).min(nloc);
                acc.fill(f.acc_zero());
                for r in r0..r1 {
                    for i in 0..bu {
                        let ui = u[r * bu + i];
                        for k in 0..w {
                            acc[i * w + k] = f.acc_mul_add(acc[i * w + k], ui, x[r * w + k]);
                        }
                    }
                }
                for (sv, a) in s.iter_mut().zip(&acc) {
                    *sv = f.add(*sv, f.acc_reduce(*a));
                }
                r0 = r1;
            }
        }
        Projection::UnitSeeded => {
            for r in 0..nloc {
                let i = ucol[r];
                for k in 0..w {
                    s[i * w + k] = f.add(s[i * w + k], x[r * w + k]);
                }
            }
        }
    }
    s.iter().map(|&v| f.to_canonical(v)).collect()
}

/// **Collective.** The sequence `S_i = U^T B^i V[:, columns]` for `i = 0..len` (`len` the full length, or fewer with
/// early termination). Returns `Some(sequence)` on the root PE (rank 0), `None` elsewhere (M6). With
/// `stable_steps > 0` the root runs the iterative BM online and puts its termination flag into the next step's
/// all-reduce, so every PE stops after the same step (one extra operator application). `start` resumes from a
/// cursor and the counts at that point (see [`SequenceCursor`]; the final counts then equal an uninterrupted run's).
/// `ckpt(op, comm, step)` is called on every PE after each term is stored; its error is agreed. All PEs or none.
///
/// The low, caller-driven resume level (as krylov's `evolve_resumable`); [`block_wiedemann_checkpointed`] is the
/// library-managed one.
pub fn sequence<F, Op, C>(
    op: &mut Op,
    comm: &mut C,
    opts: &WiedemannOpts,
    columns: Range<usize>,
    start: Option<Start<SequenceCursor, WiedemannCounts>>,
    ckpt: impl FnMut(&mut Op, &mut C, SequenceStep<'_>) -> Result<(), CallbackError>,
) -> Result<Outcome<Option<BlockSequence>, WiedemannStats>, ModpError<Op::Error>>
where
    F: PrimeField,
    Op: ModpOperator<F>,
    C: Comm,
{
    let resumed = start.is_some();
    let mut stats = WiedemannStats::default();
    let seq = sequence_stats(op, comm, opts, columns, start, ckpt, &mut stats)?;
    Ok(Outcome::new(seq, stats, resumed))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn sequence_stats<F, Op, C>(
    op: &mut Op,
    comm: &mut C,
    opts: &WiedemannOpts,
    columns: Range<usize>,
    start: Option<Start<SequenceCursor, WiedemannCounts>>,
    mut ckpt: impl FnMut(&mut Op, &mut C, SequenceStep<'_>) -> Result<(), CallbackError>,
    stats: &mut WiedemannStats,
) -> Result<Option<BlockSequence>, ModpError<Op::Error>>
where
    F: PrimeField,
    Op: ModpOperator<F>,
    C: Comm,
{
    let f = *op.field();
    let p = f.modulus();
    let root = comm.rank() == 0;
    let n = op.global_len();
    let lr = op.local_range();
    // saturating: an inverted range is reported by the agreed check below, not by a panic on one PE
    let nloc = lr.end.saturating_sub(lr.start) as usize;
    let (bu, bv) = (opts.block_left, opts.block_right);
    let w = columns.end.saturating_sub(columns.start);
    let len = opts.full_length(n);
    // local argument checks, agreed before the first communicating call
    let local: Result<(), ModpError<Op::Error>> = (|| {
        opts.validate().map_err(ModpError::InvalidOpts)?;
        if w == 0 || columns.end > bv {
            return Err(ModpError::InvalidOpts(
                "columns must be a nonempty range within 0..block_right",
            ));
        }
        if let Some(Start { cursor: c, .. }) = &start {
            if c.x.len() != nloc * w {
                return Err(ModpError::Shape {
                    what: "cursor iterate",
                    expected: (nloc * w) as u64,
                    got: c.x.len() as u64,
                });
            }
            if c.x_step + 1 != c.step || (root && c.terms.len() as u64 != c.step * (bu * w) as u64)
            {
                return Err(ModpError::InvalidInput("inconsistent cursor"));
            }
        }
        Ok(())
    })();
    // the agreement also checks the operator's layout (an inverted or misplaced range is a Shape error on that PE)
    let _ = crate::layout::agree_entry(comm, local, &*op)?;
    let smp = Sampler::new(opts.seed);
    // U (local rows x b_u) and, unless resuming, X_0 = V[:, columns]
    let u: Vec<F::Elem> = match opts.projection {
        Projection::DenseSeeded => (0..nloc)
            .flat_map(|r| (0..bu).map(move |i| (r, i)))
            .map(|(r, i)| smp.nonzero_elem(&f, STREAM_U, lr.start + r as u64, i as u64))
            .collect(),
        Projection::UnitSeeded => Vec::new(),
    };
    let ucol: Vec<usize> = match opts.projection {
        Projection::UnitSeeded => (0..nloc)
            .map(|r| (smp.raw(STREAM_U, lr.start + r as u64, 0) % bu as u64) as usize)
            .collect(),
        Projection::DenseSeeded => Vec::new(),
    };
    let (mut x, first, mut terms) = match start {
        None => {
            let x: Vec<F::Elem> = (0..nloc)
                .flat_map(|r| columns.clone().map(move |j| (r, j)))
                .map(|(r, j)| smp.nonzero_elem(&f, STREAM_V, lr.start + r as u64, j as u64))
                .collect();
            (x, 0u64, Vec::new())
        }
        Some(Start { cursor: c, counts }) => {
            stats.counts = counts;
            let x: Vec<F::Elem> = c.x.iter().map(|&v| f.from_u64(v)).collect();
            (x, c.step, c.terms)
        }
    };
    let mut y = vec![f.zero(); nloc * w];
    // resume: U^T X_{step-1} must reproduce the stored S_{step-1} (a wrong seed, operator or file is caught here)
    if first > 0 {
        let mut s = project(&f, &u, &x, nloc, bu, w, opts.projection, &ucol);
        allreduce_modp(comm, p, &mut s, &mut [])?;
        let off = (first as usize - 1) * bu * w;
        let ok = !root || terms.get(off..off + bu * w) == Some(s.as_slice());
        crate::error::agree(
            comm,
            if ok {
                Ok(())
            } else {
                Err(ModpError::InvalidInput(
                    "the checkpointed iterate does not reproduce the stored term",
                ))
            },
            false,
        )?;
    }
    let mut online = (opts.stable_steps > 0 && root).then(|| bm::MBasis::new(f, bu, w));
    if let Some(o) = online.as_mut() {
        for t in terms.chunks(bu * w) {
            o.push(t.iter().map(|&v| f.from_u64(v)).collect());
        }
    }
    let max_steps = opts.max_steps.unwrap_or(u64::MAX);
    let mut stop_next = false;
    let mut step = first;
    // the iterate for `step` must be X_step: on resume we hold X_{step-1}, so apply first
    let mut need_apply = first > 0;
    loop {
        if step >= len || step >= max_steps {
            break;
        }
        // X_step
        let mut op_err: Option<Op::Error> = None;
        if need_apply {
            let t0 = Instant::now();
            match op.apply_block(w, &x, &mut y) {
                Ok(()) => std::mem::swap(&mut x, &mut y),
                Err(e) => op_err = Some(e),
            }
            stats.counts.applies += 1;
            stats.timings.apply += t0.elapsed().as_secs_f64();
        }
        need_apply = true;
        let t0 = Instant::now();
        let mut s = if op_err.is_none() {
            project(&f, &u, &x, nloc, bu, w, opts.projection, &ucol)
        } else {
            vec![0u64; bu * w]
        };
        stats.timings.project += t0.elapsed().as_secs_f64();
        let t0 = Instant::now();
        let mut extra = [u64::from(root && stop_next), u64::from(op_err.is_some())];
        allreduce_modp(comm, p, &mut s, &mut extra)?;
        stats.timings.allreduce += t0.elapsed().as_secs_f64();
        if let Some(e) = op_err {
            return Err(ModpError::Operator(e));
        }
        if extra[1] > 0 {
            return Err(ModpError::Remote);
        }
        let stop_now = extra[0] > 0;
        if root {
            terms.extend_from_slice(&s);
        }
        if let Some(o) = online.as_mut() {
            o.push(s.iter().map(|&v| f.from_u64(v)).collect());
            stop_next = o.stable_steps() >= opts.stable_steps;
        }
        stats.counts.steps = step + 1;
        // the checkpoint callback, after S_step is stored (M10)
        let t0 = Instant::now();
        let conv = || x.iter().map(|&v| f.to_canonical(v)).collect::<Vec<u64>>();
        let counts = stats.counts.clone();
        let r = ckpt(
            op,
            comm,
            SequenceStep {
                step,
                terms: root.then_some(terms.as_slice()),
                counts: &counts,
                iterate: &conv,
            },
        );
        stats.timings.ckpt += t0.elapsed().as_secs_f64();
        let any = any_failed(comm, r.is_err())?;
        r.map_err(ModpError::Callback)?;
        if any {
            return Err(ModpError::Remote);
        }
        step += 1;
        if stop_now {
            stats.counts.early = true;
            break;
        }
    }
    if step < len && !stats.counts.early {
        return Err(ModpFailure::NotConverged { steps: step }.into());
    }
    Ok(root.then_some(BlockSequence {
        p,
        b_u: bu,
        b_v: w,
        terms,
    }))
}

/// Local (one PE): the matrix Berlekamp-Massey step. Returns a minimal right generator of the sequence (`b_v x b_v`).
///
/// With [`BmMethod::DivideAndConquer`] the memory budget is the default of [`WiedemannOpts::bm_memory`].
pub fn matrix_berlekamp_massey<F: PrimeField>(
    f: &F,
    seq: &BlockSequence,
    method: BmMethod,
    par: bool,
) -> Result<MatrixGenerator, ModpError<core::convert::Infallible>> {
    bm_on(f, SeqIn::Ref(seq), method, par, 0)
}

/// A sequence for the BM step: borrowed (the caller keeps it) or owned (freed once the series matrix is built).
enum SeqIn<'a> {
    Ref(&'a BlockSequence),
    Own(BlockSequence),
}

/// [`matrix_berlekamp_massey`] with a memory budget (`0` = the default) for `DivideAndConquer`.
fn bm_on<F: PrimeField>(
    f: &F,
    seq: SeqIn<'_>,
    method: BmMethod,
    par: bool,
    bm_memory: u64,
) -> Result<MatrixGenerator, ModpError<core::convert::Infallible>> {
    let sq: &BlockSequence = match &seq {
        SeqIn::Ref(s) => s,
        SeqIn::Own(s) => s,
    };
    if sq.p != f.modulus() {
        return Err(ModpError::InvalidInput(
            "the sequence is over another prime",
        ));
    }
    if sq.b_u == 0 || sq.b_v == 0 || !sq.terms.len().is_multiple_of(sq.b_u * sq.b_v) {
        return Err(ModpError::InvalidInput("malformed sequence"));
    }
    let (g, _) = match method {
        BmMethod::Iterative => {
            let mut mb = bm::MBasis::new(*f, sq.b_u, sq.b_v);
            for t in sq.terms.chunks(sq.b_u * sq.b_v) {
                mb.push(t.iter().map(|&v| f.from_u64(v)).collect());
            }
            mb.generator()
        }
        BmMethod::DivideAndConquer { ntt_from } => {
            let cfg = pmat::MulCfg::new(ntt_from, par).with_budget(pmbasis::budget(bm_memory));
            let (bu, bv, len) = (sq.b_u, sq.b_v, sq.len());
            let sm = seq_matrix(f, sq);
            // an owned sequence is freed here, before the basis
            drop(seq);
            dc_core(f, sm, (bu, bv, len), &cfg, 0).map_err(|e| ModpError::Shape {
                what: "memory of the divide-and-conquer BM step on the root, in bytes (expected: the budget, got: \
                       the smallest need); raise WiedemannOpts::bm_memory or use BmMethod::Iterative",
                expected: e.budget as u64,
                got: e.need as u64,
            })?
        }
    };
    Ok(MatrixGenerator::from_polymat(f, &g))
}

/// `S(x)` (`b_u x b_v`, entry-major) from the sequence terms.
fn seq_matrix<F: PrimeField>(f: &F, seq: &BlockSequence) -> pmat::PMat<F::Elem> {
    let (bu, bv) = (seq.b_u, seq.b_v);
    let len = seq.len();
    let mut sm = pmat::PMat::zeros(bu, bv, len.max(1), f.zero());
    for (t, term) in seq.terms.chunks(bu * bv).enumerate() {
        for i in 0..bu {
            for l in 0..bv {
                sm.entry_mut(i, l)[t] = f.from_u64(term[i * bv + l]);
            }
        }
    }
    sm
}

/// The PM-basis route: the order-`L` basis of `[S(x) | -I]` with shifts `(0^{b_v}, 1^{b_u})`, then the `b_v`
/// columns of smallest shifted degree (as [`bm::MBasis::generator`]). `leaf = 0`: the measured default.
#[cfg(test)]
fn divide_and_conquer<F: PrimeField>(
    f: &F,
    seq: &BlockSequence,
    cfg: &pmat::MulCfg,
    leaf: usize,
) -> Result<(poly::PolyMat<F::Elem>, Vec<usize>), pmat::OverBudget> {
    dc_core(
        f,
        seq_matrix(f, seq),
        (seq.b_u, seq.b_v, seq.len()),
        cfg,
        leaf,
    )
}

/// [`divide_and_conquer`] on `S(x)` (`sm`, consumed: freed once the top-level residual is formed). Only the
/// generator's part of the basis is formed: the `b_v` columns of smallest `(shifted degree, index)`, rows `0 .. b_v`
/// ([`pmbasis::Want::Top`]).
fn dc_core<F: PrimeField>(
    f: &F,
    sm: pmat::PMat<F::Elem>,
    (bu, bv, len): (usize, usize, usize),
    cfg: &pmat::MulCfg,
    leaf: usize,
) -> Result<(poly::PolyMat<F::Elem>, Vec<usize>), pmat::OverBudget> {
    let n = bu + bv;
    let mut s: Vec<usize> = (0..n).map(|j| usize::from(j >= bv)).collect();
    let leaf = if leaf == 0 {
        pmbasis::leaf_size(n)
    } else {
        leaf
    };
    let held = sm.bytes();
    trace_mark!(held, "dc S built L={len}");
    let top = pmbasis::pmbasis(
        f,
        pmbasis::GIn::seq(sm),
        len,
        &mut s,
        cfg,
        leaf,
        pmbasis::Want::Top(bv),
        held,
    )?;
    trace_mark!(top.bytes(), "dc basis done");
    // column t of `top` is basis column cols[t]; its p~ part reversed at its shifted degree (as `generator_from`)
    let cols = pmbasis::gen_cols(&s, bv);
    let mut out = Vec::with_capacity(bv);
    let mut degs = Vec::with_capacity(bv);
    for (t, &j) in cols.iter().enumerate() {
        let d = s[j];
        let col: Vec<poly::Poly<F::Elem>> = (0..bv)
            .map(|i| {
                let mut r = vec![f.zero(); d + 1];
                for (k, &c) in top.entry(i, t).iter().enumerate() {
                    if k <= d {
                        r[d - k] = c;
                    }
                }
                poly::trim(f, &mut r);
                r
            })
            .collect();
        out.push(col);
        degs.push(d);
    }
    Ok((out, degs))
}

/// The reading rules of §5.3 (a singular generator reads as rank 0 / an empty polynomial; [`block_wiedemann`]
/// reports it as `NotConverged`).
pub fn read_result<F: PrimeField>(f: &F, gn: &MatrixGenerator, target: Target) -> MinPolyOrRank {
    match target {
        Target::Rank => {
            let rank = gn.det_degree_valuation(f).map_or(0, |(d, v)| d - v);
            MinPolyOrRank::Rank {
                p: f.modulus(),
                rank,
                steps: 0,
            }
        }
        Target::MinPoly => MinPolyOrRank::MinPoly {
            p: f.modulus(),
            coeffs: gn.largest_invariant_factor(f),
        },
    }
}

/// BM and reading on the root, the result broadcast to every PE (zeros from the other PEs in the u64 all-reduce).
pub(crate) fn finish<F: PrimeField, C: Comm, E>(
    f: &F,
    comm: &mut C,
    opts: &WiedemannOpts,
    seq: Option<BlockSequence>,
    stats: &mut WiedemannStats,
) -> Result<MinPolyOrRank, ModpError<E>> {
    let t0 = Instant::now();
    let local: Option<Result<(MinPolyOrRank, u64), ModpError<E>>> = seq.map(|s| {
        let steps = s.len() as u64;
        // A6: an input error of BM (another prime, a malformed sequence) stays an input error
        let g =
            bm_on(f, SeqIn::Own(s), opts.bm, opts.par, opts.bm_memory).map_err(|e| match e {
                ModpError::InvalidOpts(m) => ModpError::InvalidOpts(m),
                ModpError::InvalidInput(m) => ModpError::InvalidInput(m),
                ModpError::Shape {
                    what,
                    expected,
                    got,
                } => ModpError::Shape {
                    what,
                    expected,
                    got,
                },
                _ => ModpFailure::NotConverged { steps }.into(),
            })?;
        if g.det_degree_valuation(f).is_none() {
            return Err(ModpFailure::NotConverged { steps }.into());
        }
        Ok((read_result(f, &g, opts.target), steps))
    });
    stats.timings.bm += t0.elapsed().as_secs_f64();
    // broadcast: [error, kind, steps, value / len, coeffs...]
    let (err, kind, steps, payload): (bool, u64, u64, Vec<u64>) = match &local {
        None => (false, 0, 0, vec![]),
        Some(Err(_)) => (true, 0, 0, vec![]),
        Some(Ok((MinPolyOrRank::Rank { rank, .. }, st))) => (false, 1, *st, vec![*rank]),
        Some(Ok((MinPolyOrRank::MinPoly { coeffs, .. }, st))) => (false, 2, *st, coeffs.clone()),
    };
    let mut head = [u64::from(err), kind, steps, payload.len() as u64];
    comm.allreduce_u64(&mut head, ReduceOp::Sum)?;
    if head[0] > 0 {
        return match local {
            Some(Err(e)) => Err(e),
            _ => Err(ModpError::Remote),
        };
    }
    let mut body = vec![0u64; head[3] as usize];
    if comm.rank() == 0 {
        body.copy_from_slice(&payload);
    }
    comm.allreduce_u64(&mut body, ReduceOp::Sum)?;
    match head[1] {
        1 => Ok(MinPolyOrRank::Rank {
            p: f.modulus(),
            rank: body.first().copied().unwrap_or(0),
            steps: head[2],
        }),
        _ => Ok(MinPolyOrRank::MinPoly {
            p: f.modulus(),
            coeffs: body,
        }),
    }
}

/// **Collective.** Runs the sequence and the Berlekamp-Massey step (on the root), returns the result on every PE
/// (`resumed` is false; see [`block_wiedemann_checkpointed`] for the checkpointed form).
pub fn block_wiedemann<F, Op, C>(
    op: &mut Op,
    comm: &mut C,
    opts: &WiedemannOpts,
) -> Result<Outcome<MinPolyOrRank, WiedemannStats>, ModpError<Op::Error>>
where
    F: PrimeField,
    Op: ModpOperator<F>,
    C: Comm,
{
    let f = *op.field();
    let mut stats = WiedemannStats::default();
    let seq = sequence_stats(
        op,
        comm,
        opts,
        0..opts.block_right,
        None,
        |_, _, _| Ok(()),
        &mut stats,
    )?;
    let r = finish(&f, comm, opts, seq, &mut stats)?;
    Ok(Outcome::new(r, stats, false))
}

pub use ckpt::block_wiedemann_checkpointed;

#[cfg(test)]
mod tests;
