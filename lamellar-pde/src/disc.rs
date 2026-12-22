//! Discretizations built on [`StencilOperator`]: [`Schrodinger`], `H = -1/2 Δ_h + V`, and the 2-D Monge-Ampère
//! problem: the central [`MongeAmpere9`] and the monotone wide stencil [`MongeAmpereWide`] ([`monge_ampere`]).

#![forbid(unsafe_code)]

pub mod monge_ampere;

pub use monge_ampere::{FnRhs, MaRhs, MongeAmpere9, MongeAmpereWide};

use crate::bc::Homogeneous;
use crate::error::PdeLocalError;
use crate::grid::field::fill;
use crate::grid::{Grid, GridLayout};
use crate::stencil::{FdOrder, Laplacian, StencilOperator};
use lamellar_solvers::krylov::HermitianOperator;
use lamellar_solvers::layout::DistOperator;
use lamellar_solvers::linear::{LinearOperator, OpProps};
use lamellar_solvers::{VCHUNK, c64};
use std::convert::Infallible;
use std::ops::Range;

/// `H = -1/2 Δ_h + V(x)` on a periodic or homogeneous-Dirichlet grid: real symmetric. Implements both
/// [`HermitianOperator`] (the Lanczos propagator, with a row-wise `local_energy` that reuses one scratch vector)
/// and [`LinearOperator<c64>`] (the Crank-Nicolson systems); both `apply`s are the same code, so they give the same
/// bits.
///
/// At each point: `y = (Δ_h x).mul_real(-1/2) + x.mul_real(V)`, in that order.
pub struct Schrodinger<const D: usize> {
    lap: StencilOperator<c64, Laplacian<D>, Homogeneous, D>,
    v: Vec<f64>,
    scratch: Vec<c64>,
}

impl<const D: usize> Schrodinger<D> {
    fn from_parts(
        lap: StencilOperator<c64, Laplacian<D>, Homogeneous, D>,
        v: impl Fn([f64; D]) -> f64,
    ) -> Result<Self, PdeLocalError> {
        let mut pot = vec![0.0f64; lap.layout().local_len()];
        fill(lap.layout(), &mut pot, v)?;
        if !pot.iter().all(|x| x.is_finite()) {
            return Err(PdeLocalError::Invalid(
                "Schrodinger: a non-finite potential value",
            ));
        }
        Ok(Self {
            lap,
            v: pot,
            scratch: Vec::new(),
        })
    }

    /// The serial operator (`InvalidInput`-like [`PdeLocalError::Invalid`] for a non-finite potential value).
    pub fn serial(
        grid: Grid<D>,
        order: FdOrder,
        v: impl Fn([f64; D]) -> f64,
    ) -> Result<Self, PdeLocalError> {
        let lap = StencilOperator::serial(grid.clone(), Laplacian::new(&grid, order), Homogeneous)?;
        Self::from_parts(lap, v)
    }

    /// **Collective**: the distributed operator on `decomp` (one box per PE of `team`). The potential must be
    /// finite at every point; the check is agreed over the team (one all-reduce), so every PE gets the same
    /// outcome: `InvalidInput` on a PE with a non-finite value, `Remote` on the others.
    #[cfg(feature = "lamellar")]
    pub fn new(
        team: &std::sync::Arc<lamellar::LamellarTeam>,
        grid: Grid<D>,
        decomp: crate::grid::BoxDecomp<D>,
        order: FdOrder,
        v: impl Fn([f64; D]) -> f64,
        opts: crate::halo::GridHaloOpts,
    ) -> Result<Self, crate::error::PdeError<Infallible>> {
        let lap = StencilOperator::new(
            team,
            grid.clone(),
            decomp,
            Laplacian::new(&grid, order),
            Homogeneous,
            opts,
        )?;
        let local = Self::from_parts(lap, v).map_err(crate::error::PdeError::<Infallible>::from);
        let mut comm = lamellar_solvers::comm::TeamComm::new(team)
            .map_err(lamellar_solvers::SolverError::from)?;
        lamellar_solvers::error::agree_result(&mut comm, local)
    }

    /// Use the rayon pool for the stencil interior (never changes results). Off by default; enable inside `pool.install` (see `TsqrOpts::par`).
    #[must_use]
    pub fn with_par(mut self, par: bool) -> Self {
        self.lap = self.lap.with_par(par);
        self
    }

    /// The layout.
    pub fn layout(&self) -> &GridLayout<D> {
        self.lap.layout()
    }

    /// This PE's potential values.
    pub fn potential(&self) -> &[f64] {
        &self.v
    }

    /// The Laplacian operator.
    pub fn laplacian(&self) -> &StencilOperator<c64, Laplacian<D>, Homogeneous, D> {
        &self.lap
    }

    /// The halo counters of the one-column halo (distributed operators).
    #[cfg(feature = "lamellar")]
    pub fn halo_stats(&self) -> Option<&crate::halo::HaloStats> {
        self.lap.halo_stats(1)
    }

    /// `y = -1/2 Δ_h x + V x` for `b` columns: the potential term is applied at the stencil's store (one pass over
    /// `y`, on the rayon pool with the interior), with the same per-element expression as the separate loop it
    /// replaces, `(Δ_h x).mul_real(-1/2) + x.mul_real(V)` component by component.
    fn h(&mut self, b: usize, x: &[c64], y: &mut [c64]) {
        let v = &self.v;
        let post = |k: usize, yk: c64, xk: c64| {
            let vi = v.get(k).copied().unwrap_or(0.0);
            c64::new(yk.re * -0.5, yk.im * -0.5) + c64::new(xk.re * vi, xk.im * vi)
        };
        self.lap.apply_cols_post(b, x, y, &post);
    }
}

impl<const D: usize> DistOperator for Schrodinger<D> {
    fn global_len(&self) -> u64 {
        self.lap.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.lap.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.lap.identity_entries()
    }
}

impl<const D: usize> HermitianOperator for Schrodinger<D> {
    type Error = Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
        self.h(1, x, y);
        Ok(())
    }
    fn apply_block(&mut self, b: usize, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
        if b > 0 {
            self.h(b, x, y);
        }
        Ok(())
    }
    /// `Re <x, H x>` on this PE, summed in `VCHUNK` chunks (the default's order), with one reused scratch vector.
    fn local_energy(&mut self, x: &[c64]) -> Result<f64, Infallible> {
        let mut y = std::mem::take(&mut self.scratch);
        y.resize(x.len(), c64::new(0.0, 0.0));
        self.h(1, x, &mut y);
        let parts: Vec<f64> = x
            .chunks(VCHUNK)
            .zip(y.chunks(VCHUNK))
            .map(|(a, b)| a.iter().zip(b).map(|(p, q)| (p.conj() * q).re).sum::<f64>())
            .collect();
        self.scratch = y;
        Ok(parts.iter().sum())
    }
}

impl<const D: usize> LinearOperator<c64> for Schrodinger<D> {
    type Error = Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
        self.h(1, x, y);
        Ok(())
    }
    fn apply_block(&mut self, b: usize, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
        if b > 0 {
            self.h(b, x, y);
        }
        Ok(())
    }
    fn properties(&self) -> OpProps {
        OpProps::GENERAL
            .with_hermitian(true)
            .with_real(true)
            .with_complex_symmetric(true)
    }
    fn diagonal(&self, d: &mut [c64]) -> Option<()> {
        self.lap.diagonal(d)?;
        for (di, vi) in d.iter_mut().zip(&self.v) {
            *di = c64::new(di.re * -0.5, di.im * -0.5) + c64::new(*vi, 0.0);
        }
        Some(())
    }
}
