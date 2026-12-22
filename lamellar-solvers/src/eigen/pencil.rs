//! (in progress)

#![forbid(unsafe_code)]

use super::{BKind, EigOpts, EigResult, EigStats, EigenFailure};
use crate::comm::Comm;
use crate::error::SolverError;
use crate::outcome::Outcome;
use crate::scalar::Scalar;
use crate::sparse::CsrOperator;
use std::convert::Infallible;

/// (in progress)
#[derive(Debug)]
pub struct BlockReduction<S> {
    _s: std::marker::PhantomData<S>,
}

/// (in progress)
#[derive(Debug)]
pub struct BlockJacobi<S> {
    _s: std::marker::PhantomData<S>,
}

#[allow(clippy::type_complexity)]
pub(crate) fn reduced_route<S: Scalar>(
    _a: &mut CsrOperator<S>,
    _b: &mut CsrOperator<S>,
    _kind: BKind,
    _comm: &mut dyn Comm,
    _opts: &EigOpts,
) -> Result<Option<Outcome<EigResult<S>, EigStats>>, SolverError<Infallible, EigenFailure>> {
    Ok(None)
}
