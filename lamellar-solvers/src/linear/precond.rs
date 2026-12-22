//! Preconditioners: the [`Preconditioner`] trait, [`Identity`] and [`Jacobi`].

use super::{LinearFailure, LinearOperator};
use crate::error::SolverError;
use crate::kernels::{Host, Kernels};
use crate::layout::DistOperator;
use crate::scalar::Scalar;
use std::convert::Infallible;
use std::ops::Range;

/// `z = M^{-1} r`. **Collective** (a multigrid preconditioner communicates). Named `apply_inv` so that one type can
/// be both an operator and a preconditioner without UFCS.
pub trait Preconditioner<S: Scalar>: DistOperator {
    /// The preconditioner's error ([`Infallible`] skips the per-call agreement).
    type Error: std::error::Error + Send + Sync + 'static;
    /// `z = M^{-1} r` on this PE's block; `z` fully overwritten; all-or-none on error.
    fn apply_inv(&mut self, r: &[S], z: &mut [S]) -> Result<(), Self::Error>;
    /// `Z = M^{-1} R` for `b` columns, row-major `local_len x b` (`r[i * b + j]`). **Collective.** Provided: the column
    /// loop over [`apply_inv`](Self::apply_inv). An override must give the same bits and make the same collective
    /// calls on every PE for the same `b` (the rule of [`LinearOperator::apply_block`]).
    fn apply_inv_block(&mut self, b: usize, r: &[S], z: &mut [S]) -> Result<(), Self::Error> {
        let n = self.local_len();
        crate::layout::column_loop(n, b, S::zero(), r, z, |rc, zc| self.apply_inv(rc, zc))
    }
    /// `M = I` exactly, so that a method may use `r` in place of `z = M^{-1} r` and save a vector (default `false`;
    /// [`Identity`] says `true`).
    fn is_identity(&self) -> bool {
        false
    }
    /// The same linear map at every call (GMRES needs it; only a flexible method accepts `false`).
    fn is_fixed(&self) -> bool {
        true
    }
    /// Hermitian positive definite (PCG needs it).
    fn is_hpd(&self) -> bool {
        false
    }
    /// Complex symmetric (`M^T = M`, COCG needs it). Default: [`Self::is_hpd`] for a real preconditioner is not
    /// known here, so `false`.
    fn is_symmetric(&self) -> bool {
        false
    }
}

impl<S: Scalar, M: Preconditioner<S> + ?Sized> Preconditioner<S> for &mut M {
    type Error = M::Error;
    fn apply_inv(&mut self, r: &[S], z: &mut [S]) -> Result<(), Self::Error> {
        (**self).apply_inv(r, z)
    }
    fn apply_inv_block(&mut self, b: usize, r: &[S], z: &mut [S]) -> Result<(), Self::Error> {
        (**self).apply_inv_block(b, r, z)
    }
    fn is_identity(&self) -> bool {
        (**self).is_identity()
    }
    fn is_fixed(&self) -> bool {
        (**self).is_fixed()
    }
    fn is_hpd(&self) -> bool {
        (**self).is_hpd()
    }
    fn is_symmetric(&self) -> bool {
        (**self).is_symmetric()
    }
}

/// `M = I`. It carries the operator's layout (the solvers check that `M` and `A` have the same rows).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    n: u64,
    range: Range<u64>,
}

impl Identity {
    /// The identity on `op`'s rows.
    pub fn new<O: DistOperator + ?Sized>(op: &O) -> Self {
        Self {
            n: op.global_len(),
            range: op.local_range(),
        }
    }
}

impl DistOperator for Identity {
    fn global_len(&self) -> u64 {
        self.n
    }
    fn local_range(&self) -> Range<u64> {
        self.range.clone()
    }
}

impl<S: Scalar> Preconditioner<S> for Identity {
    type Error = Infallible;
    fn apply_inv(&mut self, r: &[S], z: &mut [S]) -> Result<(), Infallible> {
        z.copy_from_slice(r);
        Ok(())
    }
    fn apply_inv_block(&mut self, _b: usize, r: &[S], z: &mut [S]) -> Result<(), Infallible> {
        z.copy_from_slice(r);
        Ok(())
    }
    fn is_identity(&self) -> bool {
        true
    }
    fn is_hpd(&self) -> bool {
        true
    }
    fn is_symmetric(&self) -> bool {
        true
    }
}

/// Damped Jacobi: `z = omega D^{-1} r` with `D` the operator's diagonal ([`LinearOperator::diagonal`]). Owned (it
/// copies the inverse diagonal).
#[derive(Clone, Debug)]
pub struct Jacobi<S> {
    n: u64,
    range: Range<u64>,
    inv: Vec<S>,
    hpd: bool,
    par: bool,
}

impl<S: Scalar> Jacobi<S> {
    /// From `op.diagonal()`, with `omega = 1`. Local (no communication). `Unsupported` if the operator does not
    /// provide its diagonal; `InvalidInput` for a zero or non-finite diagonal entry on this PE (the solvers agree
    /// on it at their entry; called alone, the caller agrees: [`Self::new_agreed`], or
    /// [`agree_result`](crate::error::agree_result) on a result built otherwise).
    pub fn new<Op: LinearOperator<S> + ?Sized>(
        op: &Op,
    ) -> Result<Self, SolverError<Infallible, LinearFailure>> {
        Self::with_omega(op, 1.0)
    }

    /// From `op.diagonal()`, damped: `z = omega D^{-1} r` (`omega` finite and positive).
    pub fn with_omega<Op: LinearOperator<S> + ?Sized>(
        op: &Op,
        omega: f64,
    ) -> Result<Self, SolverError<Infallible, LinearFailure>> {
        if !(omega.is_finite() && omega > 0.0) {
            return Err(SolverError::InvalidInput(
                "Jacobi: omega must be finite and positive",
            ));
        }
        let mut d = Host.alloc(op.local_len());
        op.diagonal(&mut d).ok_or(SolverError::Unsupported(
            "the operator provides no diagonal",
        ))?;
        let mut hpd = true;
        for v in d.iter_mut() {
            if !(v.is_finite() && v.abs2() > 0.0) {
                return Err(SolverError::InvalidInput(
                    "Jacobi: a zero or non-finite diagonal entry",
                ));
            }
            hpd &= v.im() == 0.0 && v.re() > 0.0;
            *v = S::one().mul_real(omega) / *v;
        }
        Ok(Self {
            n: op.global_len(),
            range: op.local_range(),
            inv: d,
            hpd,
            par: false,
        })
    }

    /// **Collective**: [`Self::new`] agreed over `comm` (one all-reduce): every PE gets `Ok`, or the PE whose
    /// diagonal failed its error and every other PE [`SolverError::Remote`]. Use it before a collective solve, where
    /// a PE that returned early from the local [`Self::new`] would leave the others waiting.
    pub fn new_agreed<Op: LinearOperator<S> + ?Sized, C: crate::comm::Comm + ?Sized>(
        comm: &mut C,
        op: &Op,
    ) -> Result<Self, SolverError<Infallible, LinearFailure>> {
        crate::error::agree_result(comm, Self::new(op))
    }

    /// Use the rayon pool for `apply_inv` (it never changes results). Off by default; enable inside `pool.install` (see `TsqrOpts::par`).
    #[must_use]
    pub fn with_par(mut self, par: bool) -> Self {
        self.par = par;
        self
    }

    /// This PE's `omega / d_i`.
    pub fn inverse_diagonal(&self) -> &[S] {
        &self.inv
    }
}

impl<S: Scalar> DistOperator for Jacobi<S> {
    fn global_len(&self) -> u64 {
        self.n
    }
    fn local_range(&self) -> Range<u64> {
        self.range.clone()
    }
}

impl<S: Scalar> Preconditioner<S> for Jacobi<S> {
    type Error = Infallible;
    fn apply_inv(&mut self, r: &[S], z: &mut [S]) -> Result<(), Infallible> {
        Host.mul_into(&self.inv, r, z, self.par);
        Ok(())
    }
    /// Row by row: `z[i b + j] = inv[i] r[i b + j]`, the product of the column loop.
    fn apply_inv_block(&mut self, b: usize, r: &[S], z: &mut [S]) -> Result<(), Infallible> {
        if b == 0 {
            return Ok(());
        }
        for ((zr, rr), d) in z.chunks_mut(b).zip(r.chunks(b)).zip(&self.inv) {
            for (zo, ri) in zr.iter_mut().zip(rr) {
                *zo = *d * *ri;
            }
        }
        Ok(())
    }
    /// Real positive diagonal on this PE (the solvers agree on it across PEs).
    fn is_hpd(&self) -> bool {
        self.hpd
    }
    fn is_symmetric(&self) -> bool {
        true
    }
}
