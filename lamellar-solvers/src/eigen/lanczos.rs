//! (in progress)

#![forbid(unsafe_code)]

use super::{EigCounts, EigCursor, EigOpts, EigResult, EigStep, Err, Problem, Run};
use crate::CallbackError;
use crate::comm::Comm;
use crate::error::SolverError;
use crate::linear::{LinearOperator, Preconditioner};
use crate::outcome::Start;
use crate::scalar::Scalar;

pub(crate) fn run<S, A, B, T, C, F>(
    _run: &mut Run<'_, C>,
    _p: &mut Problem<'_, S, A, B, T>,
    _opts: &EigOpts,
    _start: Option<Start<EigCursor<S>, EigCounts>>,
    _ckpt: &mut F,
) -> Result<EigResult<S>, Err<S, A, B, T>>
where
    S: Scalar,
    A: LinearOperator<S>,
    B: LinearOperator<S>,
    T: Preconditioner<S>,
    C: Comm + ?Sized,
    F: FnMut(&mut Problem<'_, S, A, B, T>, &mut C, EigStep<'_, S>) -> Result<(), CallbackError>,
{
    Err(SolverError::Unsupported("lanczos: in progress"))
}
