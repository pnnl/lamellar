//! The common imports of an application: `use lamellar_pde::prelude::*;`.
//!
//! Grids, layouts and decompositions; the stencil operators and the Schrödinger operator; boundary data; the
//! errors; the solvers types a grid application uses next to them (communicators, linear solvers, time
//! integrators, checkpoints); and the reference states of the harmonic trap. Additive: names are only added.
//!
//! Checkpoints of a grid run: open them with
//! [`Checkpointer::for_region_map`](lamellar_solvers::checkpoint::Checkpointer::for_region_map) on the operator's
//! [`GridLayout`] (its identity and boxes, so a resume may change the PE count or decomposition), or
//! [`Checkpointer::for_operator`](lamellar_solvers::checkpoint::Checkpointer::for_operator) for a fixed one; not
//! `Checkpointer::new`, which records only the block offsets.

pub use crate::bc::{FnData, Homogeneous};
pub use crate::cases::tdse_harmonic::{coherent_state, gaussian_state};
pub use crate::disc::Schrodinger;
pub use crate::error::{NoOperatorError, PdeError, PdeFailure, PdeLocalError, pde_error};
pub use crate::grid::{Boundary, BoxDecomp, Grid, GridLayout, IndexBox, field, gather_grid};
#[cfg(feature = "lamellar")]
pub use crate::halo::{GridHaloOpts, HaloSync};
pub use crate::report::{CaseReport, observed_orders, rel_diff};
pub use crate::stencil::{
    FdOrder, GhostRule, Laplacian, Reach, Stencil, StencilOperator, StencilWidth, Taps, Variable,
};
pub use crate::{Scalar, c64};
pub use lamellar_solvers::SolverError;
pub use lamellar_solvers::checkpoint::{CheckpointConfig, Checkpointer, RegionMap, Resume};
#[cfg(feature = "lamellar")]
pub use lamellar_solvers::comm::TeamComm;
pub use lamellar_solvers::comm::{Comm, SerialComm};
pub use lamellar_solvers::error::agree_result;
pub use lamellar_solvers::layout::DistOperator;
pub use lamellar_solvers::linear::{
    Identity, Jacobi, LinearOperator, LinearOpts, LinearSolver, Method, OpProps, Shifted,
};
pub use lamellar_solvers::time::{Integrator, Monitor, Scheme, TimeOpts};
