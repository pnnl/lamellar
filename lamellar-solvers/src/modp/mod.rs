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
//! - [`dist`] (feature `lamellar`): the distributed product [`dist::DistSpmv`].
//!
//! # Exactness and determinism contract (design §6)
//!
//! Mod-p results are exact. They are **bitwise identical** across rayon thread counts and `par`, PE counts and
//! layouts (every random choice is drawn by [`field::Sampler`] from global indices; elimination ties are broken by
//! global index), Lamellar backends (integer all-reduce of 32-bit limbs on the crate-owned path), machines and
//! compilers (no inexact arithmetic in any value or decision), and kill / resume. Seeds, block sizes, the
//! preconditioner and the prime change results only in the Monte Carlo sense.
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
//! `redistribute_block`, [`dist::DistSpmv`] `new` / `apply` / `apply_t`, [`wiedemann::RankOperator::new`],
//! [`wiedemann::ModpOperator::apply_block`], [`wiedemann::sequence`], [`wiedemann::block_wiedemann`] and
//! `block_wiedemann_resumable`, and every checkpoint callback) follows **all PEs or none**: it either completes every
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

use crate::checkpoint::CkptError;
use crate::comm::CommError;
use field::FieldError;
use std::fmt;

/// Errors of the `modp` collectives and of the Wiedemann routines. `E` is the operator's error type.
#[derive(Debug)]
#[non_exhaustive]
pub enum ModpError<E> {
    /// Invalid options (on the PE that found them; `Remote` elsewhere).
    InvalidOpts(&'static str),
    /// A field error.
    Field(FieldError),
    /// A size mismatch.
    Shape {
        /// what
        what: &'static str,
        /// expected
        expected: u64,
        /// given
        got: u64,
    },
    /// `max_steps` reached before the generator stabilised, or the generator is singular (no result; raise
    /// `max_steps` or the block sizes).
    NotConverged {
        /// terms computed
        steps: u64,
    },
    /// The communicator failed.
    Comm(CommError),
    /// A distributed-data error.
    #[cfg(feature = "lamellar")]
    Dist(crate::dist::DistError),
    /// A checkpoint error.
    Ckpt(CkptError),
    /// The operator failed on this PE.
    Operator(E),
    /// A callback (checkpoint, progress) failed on this PE.
    Callback(Box<dyn std::error::Error + Send + Sync>),
    /// Another PE failed (collective error agreement).
    Remote,
}

impl<E: fmt::Display> fmt::Display for ModpError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ModpError::InvalidOpts(s) => write!(f, "invalid options: {s}"),
            ModpError::Field(e) => write!(f, "field: {e}"),
            ModpError::Shape {
                what,
                expected,
                got,
            } => write!(f, "{what}: size {got}, expected {expected}"),
            ModpError::NotConverged { steps } => {
                write!(
                    f,
                    "no generator after {steps} terms (raise max_steps or the block sizes)"
                )
            }
            ModpError::Comm(e) => write!(f, "communicator: {e}"),
            #[cfg(feature = "lamellar")]
            ModpError::Dist(e) => write!(f, "distributed data: {e}"),
            ModpError::Ckpt(e) => write!(f, "checkpoint: {e}"),
            ModpError::Operator(e) => write!(f, "operator: {e}"),
            ModpError::Callback(e) => write!(f, "callback: {e}"),
            ModpError::Remote => write!(f, "error on another PE"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for ModpError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ModpError::Field(e) => Some(e),
            ModpError::Comm(e) => Some(e),
            ModpError::Ckpt(e) => Some(e),
            ModpError::Operator(e) => Some(e),
            ModpError::Callback(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

impl<E> From<CommError> for ModpError<E> {
    fn from(e: CommError) -> Self {
        ModpError::Comm(e)
    }
}

impl<E> From<CkptError> for ModpError<E> {
    fn from(e: CkptError) -> Self {
        ModpError::Ckpt(e)
    }
}

impl<E> From<FieldError> for ModpError<E> {
    fn from(e: FieldError) -> Self {
        ModpError::Field(e)
    }
}
