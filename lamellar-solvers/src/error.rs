//! The error type of every collective entry point of both families: [`SolverError<E, K>`], with the family aliases
//! [`KrylovError<E>`](crate::krylov::KrylovError) (`K = `[`KrylovFailure`](crate::krylov::KrylovFailure)) and
//! `ModpError<E>` (`K = ModpFailure`, feature `modp`).
//!
//! - `E` is the operator's error type ([`std::convert::Infallible`] for the operator-free collectives:
//!   constructors, [`check_layout`](crate::layout::check_layout), checkpoint set-up). [`SolverError::widen`] turns
//!   such an error into one for any `E`.
//! - `K` holds the family's own failures (non-convergence, a step-size underflow, a field error), under
//!   [`SolverError::Method`].
//!
//! The common variants are named through the alias in both families: `KrylovError::Remote`,
//! `ModpError::Shape { .. }`, `KrylovError::Method(KrylovFailure::StepUnderflow { .. })`. Both levels are
//! `#[non_exhaustive]`: a `match` needs a wildcard arm on each.
//!
//! Local functions (no communication) return their own leaf errors (`ElimError`, `CertError`, `CrtError`,
//! `FieldError`, `SparseError`, `TridiagError`, `CkptError`), whose size errors use the same
//! `Shape { what, expected: u64, got: u64 }` shape.

use crate::CallbackError;
use crate::checkpoint::CkptError;
use crate::comm::{Comm, CommError};
use crate::layout::LayoutError;
use std::convert::Infallible;
use std::fmt;

/// Errors of every collective entry point. `E`: the operator's error. `K`: the family's own failures
/// ([`KrylovFailure`](crate::krylov::KrylovFailure), `ModpFailure`).
///
/// Collective errors are **agreed**: the PE that found the problem returns its own variant, every other PE returns
/// [`SolverError::Remote`], and every PE returns after the same collective calls (the all-or-none rule of the crate
/// documentation).
#[derive(Debug)]
#[non_exhaustive]
pub enum SolverError<E, K> {
    /// The options are invalid (`Opts::validate`). On the PE that found it; `Remote` elsewhere.
    InvalidOpts(&'static str),
    /// An argument other than the options is invalid: the output times, a start cursor, a sequence over another
    /// prime, a malformed sequence. Lengths and sizes are [`SolverError::Shape`].
    InvalidInput(&'static str),
    /// A size mismatch. `what` names the argument (`"psi"`, `"cursor iterate"`, `"layout"`, ...).
    Shape {
        /// the argument
        what: &'static str,
        /// the expected size (or, for `"layout"`, the expected first row or global length)
        expected: u64,
        /// the given size
        got: u64,
    },
    /// The operator failed on this PE.
    Operator(E),
    /// A callback failed on this PE.
    Callback(CallbackError),
    /// A checkpoint operation of the library failed on this PE (a library-managed run, or its set-up).
    Checkpoint(CkptError),
    /// The communicator failed.
    Comm(CommError),
    /// A distributed-data operation of the library failed (halo, repartition, distributed product).
    #[cfg(feature = "lamellar")]
    Dist(crate::dist::DistError),
    /// Not provided by this version or by this operator / communicator; refused on every PE before any collective
    /// call (for example [`Comm::allreduce_u64`] not implemented, an operator without an identity).
    Unsupported(&'static str),
    /// The operator, a callback or an argument check failed on another PE (errors are agreed collectively).
    Remote,
    /// A failure of the family's method.
    Method(K),
}

impl<K> SolverError<Infallible, K> {
    /// Widen an operator-free error (constructors, [`check_layout`](crate::layout::check_layout), checkpoint
    /// set-up) to any operator error type. (`From` cannot be written: it would overlap the reflexive impl for
    /// `E = Infallible`.)
    pub fn widen<E>(self) -> SolverError<E, K> {
        match self {
            SolverError::InvalidOpts(s) => SolverError::InvalidOpts(s),
            SolverError::InvalidInput(s) => SolverError::InvalidInput(s),
            SolverError::Shape {
                what,
                expected,
                got,
            } => SolverError::Shape {
                what,
                expected,
                got,
            },
            SolverError::Operator(e) => match e {},
            SolverError::Callback(e) => SolverError::Callback(e),
            SolverError::Checkpoint(e) => SolverError::Checkpoint(e),
            SolverError::Comm(e) => SolverError::Comm(e),
            #[cfg(feature = "lamellar")]
            SolverError::Dist(e) => SolverError::Dist(e),
            SolverError::Unsupported(s) => SolverError::Unsupported(s),
            SolverError::Remote => SolverError::Remote,
            SolverError::Method(k) => SolverError::Method(k),
        }
    }
}

impl<E, K> SolverError<E, K> {
    /// True for [`SolverError::Remote`] (the failure was on another PE).
    pub fn is_remote(&self) -> bool {
        matches!(self, SolverError::Remote)
    }

    /// Map the family failure (`Method(k)` becomes `Method(f(k))`); every other variant is kept.
    pub(crate) fn map_method<K2>(self, f: impl FnOnce(K) -> K2) -> SolverError<E, K2> {
        match self {
            SolverError::InvalidOpts(s) => SolverError::InvalidOpts(s),
            SolverError::InvalidInput(s) => SolverError::InvalidInput(s),
            SolverError::Shape {
                what,
                expected,
                got,
            } => SolverError::Shape {
                what,
                expected,
                got,
            },
            SolverError::Operator(e) => SolverError::Operator(e),
            SolverError::Callback(e) => SolverError::Callback(e),
            SolverError::Checkpoint(e) => SolverError::Checkpoint(e),
            SolverError::Comm(e) => SolverError::Comm(e),
            #[cfg(feature = "lamellar")]
            SolverError::Dist(e) => SolverError::Dist(e),
            SolverError::Unsupported(s) => SolverError::Unsupported(s),
            SolverError::Remote => SolverError::Remote,
            SolverError::Method(k) => SolverError::Method(f(k)),
        }
    }

    /// Map the operator error (`Operator(e)` becomes `Operator(f(e))`); every other variant is kept.
    pub(crate) fn map_operator<E2>(self, f: impl FnOnce(E) -> E2) -> SolverError<E2, K> {
        match self {
            SolverError::InvalidOpts(s) => SolverError::InvalidOpts(s),
            SolverError::InvalidInput(s) => SolverError::InvalidInput(s),
            SolverError::Shape {
                what,
                expected,
                got,
            } => SolverError::Shape {
                what,
                expected,
                got,
            },
            SolverError::Operator(e) => SolverError::Operator(f(e)),
            SolverError::Callback(e) => SolverError::Callback(e),
            SolverError::Checkpoint(e) => SolverError::Checkpoint(e),
            SolverError::Comm(e) => SolverError::Comm(e),
            #[cfg(feature = "lamellar")]
            SolverError::Dist(e) => SolverError::Dist(e),
            SolverError::Unsupported(s) => SolverError::Unsupported(s),
            SolverError::Remote => SolverError::Remote,
            SolverError::Method(k) => SolverError::Method(k),
        }
    }

    /// One meaning per word: a wrapped "another PE" or communicator error becomes `Remote` / `Comm` itself.
    pub(crate) fn normalize(self) -> Self {
        match self {
            SolverError::Checkpoint(CkptError::Remote) => SolverError::Remote,
            SolverError::Checkpoint(CkptError::Comm(e)) => SolverError::from(e),
            #[cfg(feature = "lamellar")]
            SolverError::Dist(crate::dist::DistError::Remote) => SolverError::Remote,
            e => e,
        }
    }
}

impl<E: fmt::Display, K: fmt::Display> fmt::Display for SolverError<E, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SolverError::InvalidOpts(s) => write!(f, "invalid options: {s}"),
            SolverError::InvalidInput(s) => write!(f, "invalid input: {s}"),
            SolverError::Shape {
                what,
                expected,
                got,
            } => write!(f, "{what}: size {got}, expected {expected}"),
            SolverError::Operator(e) => write!(f, "operator: {e}"),
            SolverError::Callback(e) => write!(f, "callback: {e}"),
            SolverError::Checkpoint(e) => write!(f, "checkpoint: {e}"),
            SolverError::Comm(e) => write!(f, "communicator: {e}"),
            #[cfg(feature = "lamellar")]
            SolverError::Dist(e) => write!(f, "distributed data: {e}"),
            SolverError::Unsupported(s) => write!(f, "not supported: {s}"),
            SolverError::Remote => write!(f, "another PE failed"),
            SolverError::Method(k) => write!(f, "{k}"),
        }
    }
}

impl<E, K> std::error::Error for SolverError<E, K>
where
    E: std::error::Error + 'static,
    K: std::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SolverError::Operator(e) => Some(e),
            SolverError::Callback(e) => Some(e.as_ref()),
            SolverError::Checkpoint(e) => Some(e),
            SolverError::Comm(e) => Some(e),
            #[cfg(feature = "lamellar")]
            SolverError::Dist(e) => Some(e),
            SolverError::Method(k) => k.source(),
            _ => None,
        }
    }
}

impl<E, K> From<CommError> for SolverError<E, K> {
    /// [`CommError::Unsupported`] becomes [`SolverError::Unsupported`]; every other communicator error `Comm`.
    fn from(e: CommError) -> Self {
        match e {
            CommError::Unsupported(s) => SolverError::Unsupported(s),
            e => SolverError::Comm(e),
        }
    }
}

impl<E, K> From<CkptError> for SolverError<E, K> {
    fn from(e: CkptError) -> Self {
        SolverError::Checkpoint(e).normalize()
    }
}

#[cfg(feature = "lamellar")]
impl<E, K> From<crate::dist::DistError> for SolverError<E, K> {
    fn from(e: crate::dist::DistError) -> Self {
        SolverError::Dist(e).normalize()
    }
}

impl<E, K> From<LayoutError> for SolverError<E, K> {
    /// `Invalid` becomes `Shape { what: "layout", expected: 0, got: 0 }` (the layout error carries no sizes);
    /// `Comm` the communicator error.
    fn from(e: LayoutError) -> Self {
        match e {
            LayoutError::Invalid(_) => SolverError::Shape {
                what: "layout",
                expected: 0,
                got: 0,
            },
            LayoutError::Comm(e) => SolverError::from(e),
        }
    }
}

/// **Collective** error agreement (rule S3 of the crate documentation), one implementation for both families: one
/// all-reduce of an error flag; the PE that failed returns its error, the others `Remote`. `skip` (for an operator
/// whose error type is `Infallible`, where every PE succeeds) returns the local result without communicating.
pub(crate) fn agree<T, E, K, C: Comm + ?Sized>(
    comm: &mut C,
    res: Result<T, SolverError<E, K>>,
    skip: bool,
) -> Result<T, SolverError<E, K>> {
    if skip {
        return res.map_err(SolverError::normalize);
    }
    let any = crate::comm::any_failed(comm, res.is_err())?;
    match res {
        Err(e) => Err(e.normalize()),
        Ok(_) if any => Err(SolverError::Remote),
        Ok(v) => Ok(v),
    }
}

/// **Collective** (every PE calls it with its own local result): agree on a PE-local result before a collective
/// call, so that no PE goes on into a collective operation while another returns. One all-reduce of an error flag;
/// the PE that failed gets its error back, every other PE [`SolverError::Remote`]. Use it on local constructors and
/// checks (for example [`Jacobi::new`](crate::linear::Jacobi::new), or an application's own input checks) whose
/// outcome can differ between PEs:
///
/// ```
/// use lamellar_solvers::comm::SerialComm;
/// use lamellar_solvers::error::{SolverError, agree_result};
/// use lamellar_solvers::linear::LinearFailure;
/// let local: Result<u32, SolverError<std::convert::Infallible, LinearFailure>> =
///     Err(SolverError::InvalidInput("bad"));
/// assert!(matches!(agree_result(&mut SerialComm, local), Err(SolverError::InvalidInput(_))));
/// ```
pub fn agree_result<T, E, K, C: Comm + ?Sized>(
    comm: &mut C,
    res: Result<T, SolverError<E, K>>,
) -> Result<T, SolverError<E, K>> {
    agree(comm, res, false)
}

/// Whether `E` can fail (`Infallible` cannot): the per-product agreement is skipped otherwise.
pub(crate) fn fallible<E: 'static>() -> bool {
    std::any::TypeId::of::<E>() != std::any::TypeId::of::<Infallible>()
}
