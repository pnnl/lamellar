//! Errors of the crate: the collective [`PdeError<E>`] (`SolverError<E, PdeFailure>`) and the local
//! [`PdeLocalError`].

use lamellar_solvers::SolverError;
use lamellar_solvers::linear::LinearFailure;
use lamellar_solvers::time::TimeFailure;

/// The error of the collective entry points of the crate (`E`: the operator's error, `Infallible` for the grid
/// operators).
pub type PdeError<E> = SolverError<E, PdeFailure>;

/// The crate's own failures (under `SolverError::Method`).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum PdeFailure {
    /// The decomposition does not fit the grid or the team.
    Decomp(&'static str),
    /// The halo could not be built.
    Halo(&'static str),
    /// A linear solve failed.
    Linear(LinearFailure),
    /// A time integration failed.
    Time(TimeFailure),
}

impl std::fmt::Display for PdeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PdeFailure::Decomp(s) => write!(f, "decomposition: {s}"),
            PdeFailure::Halo(s) => write!(f, "halo: {s}"),
            PdeFailure::Linear(e) => write!(f, "linear solve: {e}"),
            PdeFailure::Time(e) => write!(f, "time integration: {e}"),
        }
    }
}

impl std::error::Error for PdeFailure {}

/// Errors of the local (non-communicating) functions.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum PdeLocalError {
    /// A size mismatch.
    Shape {
        /// the argument
        what: &'static str,
        /// the expected size
        expected: u64,
        /// the given size
        got: u64,
    },
    /// Inconsistent parameters.
    Invalid(&'static str),
}

impl std::fmt::Display for PdeLocalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PdeLocalError::Shape {
                what,
                expected,
                got,
            } => write!(f, "{what}: size {got}, expected {expected}"),
            PdeLocalError::Invalid(s) => write!(f, "invalid: {s}"),
        }
    }
}

impl std::error::Error for PdeLocalError {}

impl<E> From<PdeLocalError> for PdeError<E> {
    fn from(e: PdeLocalError) -> Self {
        match e {
            PdeLocalError::Shape {
                what,
                expected,
                got,
            } => SolverError::Shape {
                what,
                expected,
                got,
            },
            PdeLocalError::Invalid(s) => SolverError::InvalidInput(s),
        }
    }
}

/// Abort the process after a transport failure inside an `Infallible` grid operator (the team cannot continue; any
/// Lamellar failure aborts the team the same way).
#[cfg(feature = "lamellar")]
pub(crate) fn fatal(what: &str) -> ! {
    eprintln!("lamellar-pde: fatal: {what}");
    std::process::abort()
}
