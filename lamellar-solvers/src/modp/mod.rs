//! Exact linear algebra over word-size prime fields `F_p` (feature `modp`): ranks, minimal polynomials and kernels of
//! large sparse integer matrices, with certificates and CRT lifting to Z and Q.
//!
//! - [`field`]: [`field::Barrett31`], [`field::Mont64`], [`field::Mersenne61`]; lazy accumulators; primality;
//!   the layout-independent [`field::Sampler`].
//! - [`spmm`]: block SpMM and SpMM^T over `F_p` for [`crate::sparse::CsrMatrix`] of field values or small integers.
//! - [`elim`]: dense elimination, the reference incremental echelon, structured elimination, certificates of rank
//!   and kernels.
//! - [`wiedemann`]: block Wiedemann with the diagonal (default) or butterfly preconditioned rank operator, the matrix
//!   Berlekamp-Massey step (iterative or divide and conquer, bitwise the same generator), the column Popov form of
//!   the generator, the reading rules and resumable runs.
//! - [`crt`]: CRT, symmetric lift, rational reconstruction (Wang and MQRR), vector CRT with a common denominator.
//! - [`cert`]: certificates, verification, partition-independent digests, [`cert::RankRecord`].
//! - `dist` (feature `lamellar`): the distributed product `dist::DistSpmv`.
//!
//! The calling conventions (errors, [`Outcome`](crate::Outcome), options, operators, layout, collectives) are the
//! crate's, shared with [`krylov`](crate::krylov): see the [crate root](crate#conventions).
//!
//! # Quick start (serial)
//!
//! The rank of a small integer matrix mod `p` by block Wiedemann (a lower bound after a full-length run, equal to
//! the rank with high probability; [`elim`] gives a proven rank for matrices small enough to eliminate):
//!
//! ```
//! use lamellar_solvers::comm::SerialComm;
//! use lamellar_solvers::modp::field::Barrett31;
//! use lamellar_solvers::modp::wiedemann::{
//!     MinPolyOrRank, RankOperator, RankOperatorOpts, Target, WiedemannOpts, block_wiedemann,
//! };
//! use lamellar_solvers::sparse::CsrMatrix;
//!
//! // 4 x 5, rank 3: the last row is the sum of the first two.
//! let rows: Vec<Vec<i32>> = vec![
//!     vec![1, 2, 0, 0, 1],
//!     vec![0, 1, 3, 0, 0],
//!     vec![0, 0, 0, 4, 1],
//!     vec![1, 3, 3, 0, 1],
//! ];
//! let f = Barrett31::new(998_244_353)?;
//! let mut op = RankOperator::serial(CsrMatrix::from_dense(&rows, 5), f, RankOperatorOpts::default())?;
//! let opts = WiedemannOpts::new(Target::Rank).with_seed(7);
//! let out = block_wiedemann(&mut op, &mut SerialComm, &opts)?;
//! let MinPolyOrRank::Rank { rank, .. } = out.result else { unreachable!() };
//! assert_eq!(rank, 3);
//! assert!(out.stats.counts.steps > 0); // deterministic counts; `out.stats.timings` are this PE's seconds
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! The distributed form builds a `dist::DistSpmv` over a `sparse::dist::DistCsr`, wraps it in
//! `wiedemann::RankOperator::new`, and passes a `comm::TeamComm`; see the README and the `dist-tests` package.
//!
//! # Exactness and determinism contract (design §6)
//!
//! Mod-p results are exact. They are **bitwise identical** across rayon thread counts and `par`, PE counts and
//! layouts (every random choice is drawn by [`field::Sampler`] from global indices; elimination ties are broken by
//! global index), Lamellar backends (integer all-reduce of 32-bit limbs on the crate-owned path), machines and
//! compilers (no inexact arithmetic in any value or decision), and kill / resume. Seeds, block sizes, the
//! preconditioner and the prime change results only in the Monte Carlo sense.
//!
//! # Element representation
//!
//! `F::Elem` ([`field::PrimeField::Elem`]) is implementation-defined: a canonical residue for `Barrett31` and
//! `Mersenne61`, the Montgomery form `a R mod p` for `Mont64`. It is used inside operator calls
//! ([`wiedemann::ModpOperator::apply`] / `apply_block`, a halo inside one operator) and in containers typed by the
//! field ([`elim::DenseMat`], [`spmm`] blocks); [`field::Sampler::nonzero_elem`] and `DenseMat::row` / `get` are
//! field-typed producers. It is **never persisted, hashed, reduced by limbs, or compared across fields**. At every
//! API boundary (results, cursors, checkpoints, certificates, [`elim::kernel_basis`], [`wiedemann::MatrixGenerator`])
//! values are canonical `u64` residues in `0..p`, carried with their prime or tied to a field. Convert with
//! [`field::PrimeField::to_canonical_slice`] and [`field::PrimeField::from_canonical_slice`].
//!
//! # Monte Carlo and Las Vegas (design §7)
//!
//! A Wiedemann rank after a **full-length** run is a lower bound on `rank_p(A)` for every seed (Kaltofen-Villard
//! 2004, Thm 2.12; machine-checked in Lean as `block_wiedemann_rank_le`), and equals it with probability at least
//! `1 - (m^2 + 2m)/(p - 1)` per seed for the default operator. It is reported as "lower bound, k seeds, primes
//! {...}". With early termination (opt-in) it is heuristic and can exceed the true rank by up to `b`. "Proven" is
//! reserved for verified elimination and kernel certificates ([`cert`]).
//!
//! # The collective rule (design §4.9)
//!
//! Every collective here (`sparse::dist::DistCsr::from_local_rows`, `from_global`, `repartition`, `balanced_layout`,
//! `redistribute_block`, `dist::DistSpmv` `new` / `apply` / `apply_t`, `wiedemann::RankOperator::new`,
//! [`wiedemann::ModpOperator::apply_block`], [`wiedemann::sequence`], [`wiedemann::block_wiedemann`] and
//! `block_wiedemann_checkpointed`, and every checkpoint callback) follows **all PEs or none**: it either completes every
//! collective call it makes on this PE, or makes none before returning `Err`. Argument checks are agreed (one
//! all-reduce of an error flag) before the first communicating call; an argument error on one PE becomes
//! `InvalidOpts`/`Shape` there and [`ModpError::Remote`] elsewhere. The flag agreement also runs after each
//! fallible operator call (inside the step's all-reduce), after each callback and after each checkpoint phase.

#![forbid(unsafe_code)]

pub mod cert;
pub mod crt;
#[cfg(feature = "lamellar")]
pub mod dist;
pub mod elim;
pub mod field;
pub mod spmm;
pub mod wiedemann;

pub use crate::error::SolverError;
use field::FieldError;
use std::fmt;

/// Errors of the `modp` collectives and of the Wiedemann routines: the shared [`SolverError`] with the mod-p
/// failures. `E` is the operator's error type. Common variants through the alias (`ModpError::Remote`,
/// `ModpError::Shape { .. }`); the method's failures nest one level
/// (`ModpError::Method(ModpFailure::NotConverged { .. })`).
pub type ModpError<E> = SolverError<E, ModpFailure>;

/// The failures of the mod-p methods ([`SolverError::Method`]).
#[derive(Debug)]
#[non_exhaustive]
pub enum ModpFailure {
    /// A field error (a modulus that is not a supported prime, ...).
    Field(FieldError),
    /// `max_steps` reached before the generator stabilised, or the generator is singular (no result; raise
    /// `max_steps` or the block sizes).
    NotConverged {
        /// terms computed
        steps: u64,
    },
}

impl fmt::Display for ModpFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ModpFailure::Field(e) => write!(f, "field: {e}"),
            ModpFailure::NotConverged { steps } => {
                write!(
                    f,
                    "no generator after {steps} terms (raise max_steps or the block sizes)"
                )
            }
        }
    }
}

impl std::error::Error for ModpFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ModpFailure::Field(e) => Some(e),
            ModpFailure::NotConverged { .. } => None,
        }
    }
}

impl<E> From<ModpFailure> for ModpError<E> {
    fn from(k: ModpFailure) -> Self {
        SolverError::Method(k)
    }
}

impl<E> From<FieldError> for ModpError<E> {
    /// `Method(ModpFailure::Field(e))` (a concrete impl for the mod-p family; it does not overlap the generic ones).
    fn from(e: FieldError) -> Self {
        SolverError::Method(ModpFailure::Field(e))
    }
}
