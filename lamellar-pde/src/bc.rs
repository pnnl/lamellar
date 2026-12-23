//! Dirichlet boundary data `g(x, t)`, evaluated at boundary points ([`BoundaryData`]): [`Homogeneous`] (zero) and
//! [`FnData`] (a function).
//!
//! A [`StencilOperator`](crate::stencil::StencilOperator) splits an affine stencil into its linear part `A u`
//! (boundary values taken as zero; this is `LinearOperator::apply`, so the Krylov solvers see a linear operator)
//! and its boundary contribution `b_g` ([`StencilOperator::affine`](crate::stencil::StencilOperator::affine)),
//! which a residual or `SemiDiscrete::implicit_affine` adds.
//!
//! A stencil wider than one point reads past the boundary point at a vertex-centred Dirichlet edge; those values
//! are the odd reflection about the boundary point, `u(x_b - s) = 2 g(x_b) - u(x_b + s)`, which keeps a symmetric
//! stencil symmetric (and is exact for the sine modes of the homogeneous problem).

#![forbid(unsafe_code)]

use lamellar_solvers::Scalar;

/// Dirichlet data `g(x, t)` at the boundary points.
pub trait BoundaryData<S: Scalar, const D: usize>: Sync {
    /// `g(x, t)`.
    fn value(&self, x: [f64; D], t: f64) -> S;
    /// `g` is identically zero (the affine part vanishes). Default `false`.
    fn is_zero(&self) -> bool {
        false
    }
}

/// `g = 0`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Homogeneous;

impl<S: Scalar, const D: usize> BoundaryData<S, D> for Homogeneous {
    fn value(&self, _x: [f64; D], _t: f64) -> S {
        S::zero()
    }
    fn is_zero(&self) -> bool {
        true
    }
}

/// `g(x, t) = f(x, t)`.
#[derive(Clone, Copy, Debug)]
pub struct FnData<F>(pub F);

impl<S: Scalar, const D: usize, F: Fn([f64; D], f64) -> S + Sync> BoundaryData<S, D> for FnData<F> {
    fn value(&self, x: [f64; D], t: f64) -> S {
        (self.0)(x, t)
    }
}
