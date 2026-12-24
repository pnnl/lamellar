//! Linear operators on distributed vectors of `f64` or [`c64`], their adaptors, preconditioners, and
//! the Krylov linear solvers CG / PCG (classic and single-reduction), COCG, GMRES(m), FGMRES(m) and BiCGSTAB.
//!
//! # Operators
//!
//! [`LinearOperator<S>`] is the `y = A x` analogue of [`krylov::HermitianOperator`](crate::krylov::HermitianOperator)
//! for any [`Scalar`] `S`, with the same conventions: collective `apply`, provided `apply_block` (the column loop;
//! an override must give the same bits), supertrait [`DistOperator`], all-or-none errors. It adds the declared
//! [`OpProps`] (Hermitian, positive definite, complex symmetric, real) and an optional local [`diagonal`](LinearOperator::diagonal)
//! (Jacobi).
//!
//! Adaptors are newtypes that never allocate a local-length vector: [`Shifted`] (`alpha A + sigma I`),
//! [`AsHermitian`] (a Hermitian `LinearOperator<c64>` as a `HermitianOperator`), [`AsLinear`] (the reverse).
//!
//! # Solvers
//!
//! [`cg`], [`cocg`], [`gmres`], [`fgmres`] and [`bicgstab`] (or a reusable [`LinearSolver`] workspace) solve `A x = b` from the initial guess
//! in `x`, with a [`Preconditioner`] `M` ([`Identity`], [`Jacobi`], [`BlockIlu0`], [`mg::Multigrid`]). They stop when `||r|| <= max(rtol ||b||, atol)`
//! (`r` the recurrence residual; GMRES: the Arnoldi estimate, confirmed by the true residual at a restart).
//!
//! | Method | Needs | Vectors held (local length, besides `b` and `x`) | Reductions per iteration |
//! |---|---|---|---|
//! | [`cg`] (PCG classic) | `A` Hermitian positive definite, `M` HPD | 4 (`r, p, q, z`) | 2 |
//! | [`cocg`] | `A` complex symmetric (`A^T = A`), `M` complex symmetric | 4 | 2 |
//! | [`cg`] / [`cocg`] with [`CgVariant::SingleReduction`] | as above | 5 (`r, u, w, p, s`) | 1 |
//! | [`gmres`] (right-preconditioned, restarted) | any nonsingular `A`, fixed `M` | `m + 2` | 3 (CGS2) or `j + 2` (MGS) |
//! | [`fgmres`] (flexible) | any nonsingular `A`, any `M` (may vary) | `2 m + 1` | as GMRES |
//! | [`bicgstab`] (right-preconditioned) | any nonsingular `A`, fixed `M` | 7 | 3 |
//!
//! # Determinism
//!
//! Every local reduction sums [`VCHUNK`](crate::VCHUNK)-element chunks in chunk order and every global one goes
//! through [`Comm::allreduce_sum`](crate::comm::Comm::allreduce_sum): tier 1 (bitwise at a fixed configuration, across thread counts and, with
//! `comm::TeamComm`, across backends). Iteration counts at `rtol` depend on reduction bits, so across PE counts the
//! solution agrees to about `kappa(A) * rtol` (tier 2 with the solver's qualification).
//!
//! # Errors
//!
//! [`LinearError<A, M>`] = `SolverError<ApplyError<A, M>, LinearFailure>`. Argument, length and property checks are
//! agreed in one all-reduce before the first operator call. Operator and preconditioner errors are agreed after
//! each call unless the error type is `Infallible`.

#![forbid(unsafe_code)]

mod ilu;
mod methods;
pub mod mg;
mod precond;
mod solve;

pub use crate::outcome::KernelVariant;
pub use ilu::BlockIlu0;
pub use precond::{Identity, Jacobi, Preconditioner};
pub use solve::{
    CgVariant, Converged, LinearCounts, LinearOpts, LinearSolver, LinearStats, LinearTimings,
    Method, Orth, bicgstab, cg, cocg, fgmres, gmres,
};

use crate::c64;
use crate::error::SolverError;
use crate::kernels::{Host, Kernels};
use crate::krylov::HermitianOperator;
pub use crate::layout::DistOperator;
use crate::scalar::Scalar;
use std::convert::Infallible;
use std::ops::Range;

/// `y = A x` on a vector distributed by contiguous rows ([`DistOperator`]).
pub trait LinearOperator<S: Scalar>: DistOperator {
    /// The operator's error. [`Infallible`] lets the solvers skip the per-apply error agreement.
    type Error: std::error::Error + Send + Sync + 'static;
    /// `y = A x` on this PE's block. **Collective.** `x.len() == y.len() == local_len()`; `y` fully overwritten;
    /// deterministic; all-or-none on error (crate documentation).
    fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Self::Error>;
    /// `Y = A X` for `b` columns, row-major `local_len x b` (`x[i * b + j]`). **Collective.** Provided: the column
    /// loop over [`apply`](Self::apply). An override must give the same bits and make the same collective calls on
    /// every PE for the same `b`.
    fn apply_block(&mut self, b: usize, x: &[S], y: &mut [S]) -> Result<(), Self::Error> {
        let n = self.local_len();
        crate::layout::column_loop(n, b, S::zero(), x, y, |xc, yc| self.apply(xc, yc))
    }
    /// The declared properties (not checked by the library; tests should check them). Default: none.
    fn properties(&self) -> OpProps {
        OpProps::GENERAL
    }
    /// This PE's diagonal into `d` (`d.len() == local_len()`), if it is cheap to form: `Some(())` if written.
    /// Local. Default `None`.
    fn diagonal(&self, d: &mut [S]) -> Option<()> {
        let _ = d;
        None
    }
    /// Crate-internal (its argument type cannot be named outside the crate, so it cannot be called or overridden
    /// there): `y = A x` (`b` columns; `b == 0` means [`Self::apply`]) followed by the point-wise chain
    /// `y_i <- a y_i + s x_i` for each `(a, s)` of `chain` in order, in one parallel pass. [`Shifted`] overrides it
    /// to add its own pair and forward, so nested shifts cost one pass instead of one serial pass each.
    #[doc(hidden)]
    fn apply_affine_chain(
        &mut self,
        chain: sealed::Chain<'_, S>,
        b: usize,
        x: &[S],
        y: &mut [S],
    ) -> Result<(), Self::Error> {
        if b == 0 {
            self.apply(x, y)?;
        } else {
            self.apply_block(b, x, y)?;
        }
        Host.affine_chain(chain.0, x, y, true);
        Ok(())
    }
}

/// The argument type of the crate-internal [`LinearOperator::apply_affine_chain`] (unnameable outside the crate).
pub(crate) mod sealed {
    /// The point-wise chain `y <- a y + s x`, innermost first.
    #[derive(Clone, Copy, Debug)]
    pub struct Chain<'a, S>(pub(crate) &'a [(S, S)]);
}

impl<S: Scalar, O: LinearOperator<S> + ?Sized> LinearOperator<S> for &mut O {
    type Error = O::Error;
    fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Self::Error> {
        (**self).apply(x, y)
    }
    fn apply_block(&mut self, b: usize, x: &[S], y: &mut [S]) -> Result<(), Self::Error> {
        (**self).apply_block(b, x, y)
    }
    fn apply_affine_chain(
        &mut self,
        chain: sealed::Chain<'_, S>,
        b: usize,
        x: &[S],
        y: &mut [S],
    ) -> Result<(), Self::Error> {
        (**self).apply_affine_chain(chain, b, x, y)
    }
    fn properties(&self) -> OpProps {
        (**self).properties()
    }
    fn diagonal(&self, d: &mut [S]) -> Option<()> {
        (**self).diagonal(d)
    }
}

/// The declared structure of an operator. `#[non_exhaustive]`: build it from [`OpProps::GENERAL`] with the
/// `with_*` builders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpProps {
    /// `A^H = A`
    pub hermitian: bool,
    /// `<x, A x> > 0` for `x != 0` (with `hermitian`)
    pub positive_definite: bool,
    /// `A^T = A` (unconjugated), for COCG
    pub complex_symmetric: bool,
    /// every entry is real
    pub real: bool,
}

impl OpProps {
    /// No declared structure.
    pub const GENERAL: Self = Self {
        hermitian: false,
        positive_definite: false,
        complex_symmetric: false,
        real: false,
    };
    /// Set [`Self::hermitian`].
    #[must_use]
    pub const fn with_hermitian(mut self, v: bool) -> Self {
        self.hermitian = v;
        self
    }
    /// Set [`Self::positive_definite`].
    #[must_use]
    pub const fn with_positive_definite(mut self, v: bool) -> Self {
        self.positive_definite = v;
        self
    }
    /// Set [`Self::complex_symmetric`].
    #[must_use]
    pub const fn with_complex_symmetric(mut self, v: bool) -> Self {
        self.complex_symmetric = v;
        self
    }
    /// Set [`Self::real`].
    #[must_use]
    pub const fn with_real(mut self, v: bool) -> Self {
        self.real = v;
        self
    }
    /// Real symmetric positive definite (Hermitian, positive definite, complex symmetric, real): a discrete
    /// Laplacian.
    pub const SPD: Self = Self {
        hermitian: true,
        positive_definite: true,
        complex_symmetric: true,
        real: true,
    };
    /// `A^T = A` as COCG needs it: declared complex symmetric, or real and Hermitian.
    pub const fn is_symmetric(&self) -> bool {
        self.complex_symmetric || (self.hermitian && self.real)
    }
}

/// Which call of a solver failed: the operator or the preconditioner.
#[derive(Debug)]
#[non_exhaustive]
pub enum ApplyError<A, M> {
    /// the operator (or the problem's residual, right-hand side, ...)
    Operator(A),
    /// the preconditioner
    Precond(M),
}

impl ApplyError<Infallible, Infallible> {
    /// An error of an infallible operator and preconditioner cannot exist: convert it to any type.
    pub fn absurd<T>(self) -> T {
        match self {
            ApplyError::Operator(e) | ApplyError::Precond(e) => match e {},
        }
    }
}

impl<A: std::fmt::Display, M: std::fmt::Display> std::fmt::Display for ApplyError<A, M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyError::Operator(e) => write!(f, "operator: {e}"),
            ApplyError::Precond(e) => write!(f, "preconditioner: {e}"),
        }
    }
}

impl<A, M> std::error::Error for ApplyError<A, M>
where
    A: std::error::Error + 'static,
    M: std::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ApplyError::Operator(e) => Some(e),
            ApplyError::Precond(e) => Some(e),
        }
    }
}

/// The error of the linear solvers: `A` the operator's error, `M` the preconditioner's.
pub type LinearError<A, M = Infallible> = SolverError<ApplyError<A, M>, LinearFailure>;

/// Numerical failures of the linear solvers.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum LinearFailure {
    /// `max_iters` reached; `rel_res = ||r|| / ||b||` at the end.
    NotConverged {
        /// iterations done
        iters: u64,
        /// the last relative residual
        rel_res: f64,
    },
    /// A division by (nearly) zero in the recurrence (COCG: `p^T A p = 0` or `r^T z = 0`).
    Breakdown {
        /// which quantity vanished
        what: &'static str,
        /// at which iteration
        iter: u64,
    },
    /// CG met `<p, A p> <= 0`: the operator or the preconditioner is not positive definite.
    Indefinite {
        /// at which iteration
        iter: u64,
    },
    /// A NaN or infinity in a reduced quantity.
    NonFinite {
        /// at which iteration
        iter: u64,
    },
}

impl std::fmt::Display for LinearFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LinearFailure::NotConverged { iters, rel_res } => {
                write!(
                    f,
                    "not converged after {iters} iterations (relative residual {rel_res:e})"
                )
            }
            LinearFailure::Breakdown { what, iter } => {
                write!(f, "breakdown at iteration {iter}: {what}")
            }
            LinearFailure::Indefinite { iter } => {
                write!(
                    f,
                    "not positive definite (<p, A p> <= 0 at iteration {iter})"
                )
            }
            LinearFailure::NonFinite { iter } => write!(f, "non-finite value at iteration {iter}"),
        }
    }
}

impl std::error::Error for LinearFailure {}

impl<E> From<LinearFailure> for SolverError<E, LinearFailure> {
    fn from(k: LinearFailure) -> Self {
        SolverError::Method(k)
    }
}

/// `alpha A + sigma I` without copying `A`. By value; pass `&mut op` (the forwarding impl) to keep the operator.
///
/// Properties: Hermitian iff `A` is Hermitian and `alpha`, `sigma` are real; positive definite if moreover
/// `alpha > 0` and `sigma >= 0`; complex symmetric iff `A` is ([`OpProps::is_symmetric`]); real iff `A` is real and
/// `alpha`, `sigma` are real. `apply` computes `y = A x`, then `y_i = alpha y_i + sigma x_i` (in that order).
#[derive(Clone, Debug)]
pub struct Shifted<S, Op> {
    /// the operator `A`
    pub op: Op,
    /// the factor of `A`
    pub alpha: S,
    /// the shift
    pub sigma: S,
}

impl<S: Scalar, Op> Shifted<S, Op> {
    /// `alpha op + sigma I`.
    pub fn new(op: Op, alpha: S, sigma: S) -> Self {
        Self { op, alpha, sigma }
    }
}

impl<S: Scalar, Op: DistOperator> DistOperator for Shifted<S, Op> {
    fn global_len(&self) -> u64 {
        self.op.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.op.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.op.identity_entries()
    }
    fn local_len(&self) -> usize {
        self.op.local_len()
    }
}

impl<S: Scalar, Op: LinearOperator<S>> LinearOperator<S> for Shifted<S, Op> {
    type Error = Op::Error;
    /// `y = alpha A x + sigma x`, per element `alpha (A x)_i + sigma x_i`; nested shifts are applied in one
    /// parallel pass after the innermost operator (the same per-element expressions, innermost first).
    fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Self::Error> {
        self.apply_affine_chain(sealed::Chain(&[]), 0, x, y)
    }
    fn apply_block(&mut self, b: usize, x: &[S], y: &mut [S]) -> Result<(), Self::Error> {
        if b == 0 {
            return Ok(());
        }
        self.apply_affine_chain(sealed::Chain(&[]), b, x, y)
    }
    fn apply_affine_chain(
        &mut self,
        chain: sealed::Chain<'_, S>,
        b: usize,
        x: &[S],
        y: &mut [S],
    ) -> Result<(), Self::Error> {
        // this shift applies before the outer ones
        let mut c = Vec::with_capacity(chain.0.len() + 1);
        c.push((self.alpha, self.sigma));
        c.extend_from_slice(chain.0);
        self.op.apply_affine_chain(sealed::Chain(&c), b, x, y)
    }
    fn properties(&self) -> OpProps {
        let p = self.op.properties();
        let real_coefs = self.alpha.im() == 0.0 && self.sigma.im() == 0.0;
        let herm = p.hermitian && real_coefs;
        OpProps::GENERAL
            .with_hermitian(herm)
            .with_positive_definite(
                herm && p.positive_definite && self.alpha.re() > 0.0 && self.sigma.re() >= 0.0,
            )
            .with_complex_symmetric(p.is_symmetric())
            .with_real(p.real && real_coefs)
    }
    fn diagonal(&self, d: &mut [S]) -> Option<()> {
        self.op.diagonal(d)?;
        for di in d.iter_mut() {
            *di = self.alpha * *di + self.sigma;
        }
        Some(())
    }
}

/// A Hermitian [`LinearOperator<c64>`] as a krylov [`HermitianOperator`]. A newtype (no blanket impl): build it with
/// [`AsHermitian::new`], which refuses an operator whose `properties().hermitian` is false.
#[derive(Debug)]
pub struct AsHermitian<Op>(Op);

impl<Op: LinearOperator<c64>> AsHermitian<Op> {
    /// Wrap `op`; `InvalidInput` if it does not declare itself Hermitian. Local (no communication); every PE
    /// decides the same for an operator whose properties are the same on every PE.
    pub fn new(op: Op) -> Result<Self, SolverError<Infallible, LinearFailure>> {
        if op.properties().hermitian {
            Ok(Self(op))
        } else {
            Err(SolverError::InvalidInput(
                "AsHermitian: the operator does not declare itself Hermitian",
            ))
        }
    }
    /// The wrapped operator.
    pub fn inner(&self) -> &Op {
        &self.0
    }
    /// The wrapped operator, mutably.
    pub fn inner_mut(&mut self) -> &mut Op {
        &mut self.0
    }
    /// Unwrap.
    pub fn into_inner(self) -> Op {
        self.0
    }
}

impl<Op: DistOperator> DistOperator for AsHermitian<Op> {
    fn global_len(&self) -> u64 {
        self.0.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.0.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.0.identity_entries()
    }
    fn local_len(&self) -> usize {
        self.0.local_len()
    }
}

impl<Op: LinearOperator<c64>> HermitianOperator for AsHermitian<Op> {
    type Error = Op::Error;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        self.0.apply(x, y)
    }
    fn apply_block(&mut self, b: usize, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        self.0.apply_block(b, x, y)
    }
}

/// A krylov [`HermitianOperator`] as a [`LinearOperator<c64>`] (properties: Hermitian), so that an existing operator
/// can be used by the linear solvers.
#[derive(Debug)]
pub struct AsLinear<Op>(pub Op);

impl<Op: DistOperator> DistOperator for AsLinear<Op> {
    fn global_len(&self) -> u64 {
        self.0.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.0.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.0.identity_entries()
    }
    fn local_len(&self) -> usize {
        self.0.local_len()
    }
}

impl<Op: HermitianOperator> LinearOperator<c64> for AsLinear<Op> {
    type Error = Op::Error;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        self.0.apply(x, y)
    }
    fn apply_block(&mut self, b: usize, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        self.0.apply_block(b, x, y)
    }
    fn properties(&self) -> OpProps {
        OpProps::GENERAL.with_hermitian(true)
    }
}

/// **Collective.** Whether `op.apply_block(b, x, ..)` gives the same bits as the column loop over `op.apply`, on
/// every PE (`Ok(true)` everywhere if so). `x` is this PE's row-major `local_len x b` block.
#[must_use = "`Ok(false)` means apply_block disagrees with the column loop over apply"]
pub fn check_apply_block<S: Scalar, Op: LinearOperator<S>, C: crate::comm::Comm + ?Sized>(
    op: &mut Op,
    comm: &mut C,
    b: usize,
    x: &[S],
) -> Result<bool, LinearError<Op::Error>> {
    use crate::error::{agree, fallible};
    let n = op.local_len();
    let shape = if x.len() == n * b {
        Ok(())
    } else {
        Err(SolverError::Shape {
            what: "x block",
            expected: (n * b) as u64,
            got: x.len() as u64,
        })
    };
    agree(comm, shape, false)?;
    let skip = !fallible::<Op::Error>();
    let mut y1 = vec![S::zero(); n * b];
    let r = op.apply_block(b, x, &mut y1);
    agree(
        comm,
        r.map_err(|e| SolverError::Operator(ApplyError::Operator(e))),
        skip,
    )?;
    let mut y2 = vec![S::zero(); n * b];
    let r = crate::layout::column_loop(n, b, S::zero(), x, &mut y2, |xc, yc| op.apply(xc, yc));
    agree(
        comm,
        r.map_err(|e| SolverError::Operator(ApplyError::Operator(e))),
        skip,
    )?;
    let same = crate::scalar::slices_bits_eq(&y1, &y2);
    Ok(!crate::comm::any_failed(comm, !same)?)
}
