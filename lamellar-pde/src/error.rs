//! Errors of the crate: the collective [`PdeError<E>`] (`SolverError<E, PdeFailure>`) and the local
//! [`PdeLocalError`].

use lamellar_solvers::SolverError;
use lamellar_solvers::linear::{ApplyError, LinearFailure};
use lamellar_solvers::nonlinear::NewtonFailure;
use lamellar_solvers::time::TimeFailure;
use std::convert::Infallible;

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
    /// A Newton-Krylov solve failed.
    Newton(NewtonFailure),
}

impl From<LinearFailure> for PdeFailure {
    fn from(e: LinearFailure) -> Self {
        PdeFailure::Linear(e)
    }
}

impl From<TimeFailure> for PdeFailure {
    fn from(e: TimeFailure) -> Self {
        PdeFailure::Time(e)
    }
}

impl From<NewtonFailure> for PdeFailure {
    fn from(e: NewtonFailure) -> Self {
        PdeFailure::Newton(e)
    }
}

/// An operator error type that cannot occur: `Infallible`, and the solvers' `ApplyError` of an infallible
/// operator and preconditioner (the error of a solve or integration on the grid operators).
pub trait NoOperatorError {
    /// Convert the (impossible) value to any type.
    fn absurd<T>(self) -> T;
}

impl NoOperatorError for Infallible {
    fn absurd<T>(self) -> T {
        match self {}
    }
}

impl NoOperatorError for ApplyError<Infallible, Infallible> {
    fn absurd<T>(self) -> T {
        ApplyError::absurd(self)
    }
}

/// A solvers error of the grid operators as the crate's: every variant is kept, and the family failure
/// (`LinearFailure`, `TimeFailure`, `NewtonFailure`) goes under [`PdeFailure`]. For `.map_err(pde_error)`. (A
/// `From` impl between the two `SolverError` types cannot be written in this crate: both are the solvers crate's
/// type, so the orphan rule forbids it.)
pub fn pde_error<E: NoOperatorError, K: Into<PdeFailure>>(
    e: SolverError<E, K>,
) -> PdeError<Infallible> {
    e.map_method(Into::into)
        .map_operator(NoOperatorError::absurd)
}

impl std::fmt::Display for PdeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PdeFailure::Decomp(s) => write!(f, "decomposition: {s}"),
            PdeFailure::Halo(s) => write!(f, "halo: {s}"),
            PdeFailure::Linear(e) => write!(f, "linear solve: {e}"),
            PdeFailure::Time(e) => write!(f, "time integration: {e}"),
            PdeFailure::Newton(e) => write!(f, "Newton-Krylov: {e}"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pde_error_keeps_every_variant() {
        let lin: SolverError<Infallible, LinearFailure> =
            SolverError::Method(LinearFailure::Indefinite { iter: 3 });
        assert!(matches!(
            pde_error(lin),
            SolverError::Method(PdeFailure::Linear(LinearFailure::Indefinite { iter: 3 }))
        ));
        let t: SolverError<ApplyError<Infallible, Infallible>, TimeFailure> = SolverError::Remote;
        assert!(matches!(pde_error(t), SolverError::Remote));
        let s: SolverError<Infallible, NewtonFailure> = SolverError::Shape {
            what: "u",
            expected: 3,
            got: 2,
        };
        assert!(matches!(
            pde_error(s),
            SolverError::Shape {
                what: "u",
                expected: 3,
                got: 2
            }
        ));
    }
}
