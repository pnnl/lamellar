//! Small collectives on any `lamellar_solvers::comm::Comm` (exact, the same bits on every PE): thin wrappers of the
//! solvers' f32 min / max all-reduce and variable-length all-gather, per-PE gathers of u64 / f64 values, u64 sums.

use crate::error::LsedaError;
use lamellar_solvers::comm::{Comm, ReduceOp};

/// **Collective.** Element-wise maximum over the PEs (IEEE totalOrder; `Comm::allreduce_max_f32`).
pub fn max_f32<C: Comm + ?Sized>(comm: &mut C, v: &mut [f32]) -> Result<(), LsedaError> {
    comm.allreduce_max_f32(v)?;
    Ok(())
}

/// **Collective.** Element-wise minimum over the PEs (IEEE totalOrder; `Comm::allreduce_min_f32`).
pub fn min_f32<C: Comm + ?Sized>(comm: &mut C, v: &mut [f32]) -> Result<(), LsedaError> {
    comm.allreduce_min_f32(v)?;
    Ok(())
}

/// **Collective.** This PE's `x` at slot `rank` of a vector of `size` values, on every PE
/// (`Comm::allgatherv_u64` of one word).
pub fn gather_u64<C: Comm + ?Sized>(comm: &mut C, x: u64) -> Result<Vec<u64>, LsedaError> {
    Ok(comm.allgatherv_u64(&[x])?.data)
}

/// **Collective.** This PE's `x` (any f64) at slot `rank`, on every PE (bit patterns travel as u64).
pub fn gather_f64<C: Comm + ?Sized>(comm: &mut C, x: f64) -> Result<Vec<f64>, LsedaError> {
    Ok(gather_u64(comm, x.to_bits())?
        .into_iter()
        .map(f64::from_bits)
        .collect())
}

/// **Collective.** Sum over the PEs of u64 values.
pub fn sum_u64<C: Comm + ?Sized>(comm: &mut C, v: &mut [u64]) -> Result<(), LsedaError> {
    comm.allreduce_u64(v, ReduceOp::Sum)?;
    Ok(())
}
