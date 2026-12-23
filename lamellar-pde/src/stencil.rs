//! Stencils ([`Stencil`], the constant-coefficient [`Taps`], the [`Laplacian`] of order 2 and 4) and the grid
//! operator [`StencilOperator`] (a `LinearOperator<S>` with `Error = Infallible`), serial or distributed.
//!
//! # Bitwise "distributed equals serial", by construction
//!
//! A stencil computes a point only through [`Stencil::point`], from an accessor `at(offset)`, and sums its taps in
//! its own fixed order. The interior loop reads `x` directly, the shell resolves every offset (inside the box, a
//! halo ghost or a periodic wrap, a Dirichlet boundary value or its odd reflection), and the serial operator
//! resolves periodic wraps from its own vector: every path hands `point` the same values, so every PE count,
//! decomposition, thread count and backend gives the same bits as the serial operator.
//!
//! `apply_block(b, ..)` is one halo exchange of `b` columns and gives the same bits as the column loop.

#![forbid(unsafe_code)]

use crate::bc::BoundaryData;
use crate::error::PdeLocalError;
use crate::grid::field::for_each_index;
use crate::grid::{Boundary, Grid, GridLayout};
use crate::kernels::{GridKernels, HostGrid};
use lamellar_solvers::Scalar;
use lamellar_solvers::layout::DistOperator;
use lamellar_solvers::linear::{LinearOperator, OpProps};
#[cfg(feature = "lamellar")]
use std::cell::RefCell;
use std::convert::Infallible;
use std::marker::PhantomData;
use std::ops::Range;

/// Which neighbours a stencil reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Reach {
    /// axis-aligned offsets only (the halo holds faces)
    Faces,
    /// any offset within the width (faces, edges and corners)
    All,
}

/// A stencil: the value at grid point `i` from the values at `i + offset`, `|offset_d| <= width()`. Only used as
/// a type parameter, so `point` is generic and monomorphizes (not object-safe on purpose).
pub trait Stencil<S: Scalar, const D: usize>: Sync {
    /// The largest `|offset_d|`.
    fn width(&self) -> usize;
    /// Which offsets are read.
    fn reach(&self) -> Reach;
    /// The value at grid index `i` (global), from `at(offset)`. Must sum its taps in a fixed order.
    fn point<F: Fn([isize; D]) -> S>(&self, i: [usize; D], at: F) -> S;
    /// Offsets and weights of a constant-coefficient stencil (a device backend can generate a kernel from them).
    fn taps(&self) -> Option<&[([i8; D], S)]> {
        None
    }
    /// The declared properties of the operator on a periodic or homogeneous-Dirichlet grid.
    fn properties(&self) -> OpProps {
        OpProps::GENERAL
    }
    /// For a stencil built for one PE's box (as [`Variable`]): that box's lower corner and extent, checked against
    /// the operator's layout when the operator is built. `None` (the default): valid on any layout. Must be `Some`
    /// on every PE or on none (the distributed operator then agrees the check over the team).
    fn bound_box(&self) -> Option<([u64; D], [u64; D])> {
        None
    }
}

/// The halo width of a stencil, independent of the scalar type, for
/// [`BoxDecomp::balanced_for`](crate::grid::BoxDecomp::balanced_for) ([`Laplacian`] is a stencil for every scalar,
/// so [`Stencil::width`] alone would need the scalar named). Implemented for the crate's stencils; a stencil of an
/// application implements it with its [`Stencil::width`].
pub trait StencilWidth {
    /// The largest `|offset_d|` (as [`Stencil::width`]).
    fn stencil_width(&self) -> usize;
}

impl<const D: usize> StencilWidth for Laplacian<D> {
    fn stencil_width(&self) -> usize {
        <Self as Stencil<f64, D>>::width(self)
    }
}

impl<S: Scalar, const D: usize> StencilWidth for Taps<S, D> {
    fn stencil_width(&self) -> usize {
        self.width()
    }
}

impl<S: Scalar, const D: usize> StencilWidth for Variable<S, D> {
    fn stencil_width(&self) -> usize {
        self.width
    }
}

/// A constant-coefficient stencil: `sum_k w_k at(offset_k)`, in the given order.
#[derive(Clone, Debug, PartialEq)]
pub struct Taps<S, const D: usize> {
    taps: Vec<([i8; D], S)>,
    width: usize,
    reach: Reach,
    props: OpProps,
}

impl<S: Scalar, const D: usize> Taps<S, D> {
    /// The stencil of `taps` (offset, weight), summed in this order. Width and reach follow from the offsets.
    pub fn new(taps: Vec<([i8; D], S)>) -> Self {
        let width = taps
            .iter()
            .flat_map(|(o, _)| o.iter().map(|v| v.unsigned_abs() as usize))
            .max()
            .unwrap_or(0);
        let all = taps
            .iter()
            .any(|(o, _)| o.iter().filter(|&&v| v != 0).count() > 1);
        Self {
            taps,
            width,
            reach: if all { Reach::All } else { Reach::Faces },
            props: OpProps::GENERAL,
        }
    }
    /// Declare the properties (not checked).
    #[must_use]
    pub fn with_properties(mut self, p: OpProps) -> Self {
        self.props = p;
        self
    }
    /// Declare reach [`Reach::All`] even for axis-aligned taps (to exercise the corner halo).
    #[must_use]
    pub fn with_reach(mut self, r: Reach) -> Self {
        if r == Reach::All {
            self.reach = Reach::All;
        }
        self
    }
}

impl<S: Scalar, const D: usize> Stencil<S, D> for Taps<S, D> {
    fn width(&self) -> usize {
        self.width
    }
    fn reach(&self) -> Reach {
        self.reach
    }
    #[inline]
    fn point<F: Fn([isize; D]) -> S>(&self, _i: [usize; D], at: F) -> S {
        let mut s = S::zero();
        for (o, w) in &self.taps {
            s += at(std::array::from_fn(|d| o[d] as isize)) * *w;
        }
        s
    }
    fn taps(&self) -> Option<&[([i8; D], S)]> {
        Some(&self.taps)
    }
    fn properties(&self) -> OpProps {
        self.props
    }
}

/// A stencil with per-point weights on one PE's box (assembled Jacobians, Galerkin coarse operators): `sum_t w_t(i)
/// at(offset_t)`, in the order of the offsets, like [`Taps`] (with equal weights everywhere it gives the same bits as
/// [`Taps`]). The weights are this PE's, so a `Variable` belongs to the layout it was built for: building an
/// operator on another layout is refused (`Invalid`; agreed over the team by the distributed constructor).
#[derive(Clone, Debug, PartialEq)]
pub struct Variable<S, const D: usize> {
    offsets: Vec<[i8; D]>,
    // point-major: weights of point k at k * offsets.len() ..
    w: Vec<S>,
    lo: [u64; D],
    ext: [u64; D],
    sd: [usize; D],
    width: usize,
    reach: Reach,
    props: OpProps,
}

impl<S: Scalar, const D: usize> Variable<S, D> {
    /// The stencil of `offsets` with weights `weight(i, t)` at grid index `i` (of this PE's box of `layout`) for
    /// offset `t`. Width and reach follow from the offsets.
    pub fn new(
        layout: &GridLayout<D>,
        offsets: Vec<[i8; D]>,
        weight: impl Fn([u64; D], usize) -> S,
    ) -> Self {
        let b = layout.local_box();
        let ext = b.extent();
        let nt = offsets.len();
        let mut w = Vec::with_capacity(layout.local_len() * nt);
        for_each_index([0; D], ext, |i| {
            let gi: [u64; D] = std::array::from_fn(|d| b.lo[d] + i[d] as u64);
            for t in 0..nt {
                w.push(weight(gi, t));
            }
        });
        let width = offsets
            .iter()
            .flat_map(|o| o.iter().map(|v| v.unsigned_abs() as usize))
            .max()
            .unwrap_or(0);
        let all = offsets
            .iter()
            .any(|o| o.iter().filter(|&&v| v != 0).count() > 1);
        Self {
            offsets,
            w,
            lo: b.lo,
            ext: std::array::from_fn(|d| ext[d] as u64),
            sd: crate::grid::field::strides(ext),
            width,
            reach: if all { Reach::All } else { Reach::Faces },
            props: OpProps::GENERAL,
        }
    }
    /// Declare the properties (not checked).
    #[must_use]
    pub fn with_properties(mut self, p: OpProps) -> Self {
        self.props = p;
        self
    }
    /// The offsets.
    pub fn offsets(&self) -> &[[i8; D]] {
        &self.offsets
    }
    /// The weights, point-major: point `k` of the box (lexicographic) holds `offsets().len()` weights from
    /// `k * offsets().len()`, in the order of the offsets. Writing them changes the stencil in place (a Jacobian
    /// relinearized at a new iterate, without rebuilding its operator or halo).
    pub fn weights_mut(&mut self) -> &mut [S] {
        &mut self.w
    }
}

impl<S: Scalar, const D: usize> Stencil<S, D> for Variable<S, D> {
    fn width(&self) -> usize {
        self.width
    }
    fn reach(&self) -> Reach {
        self.reach
    }
    #[inline]
    fn point<F: Fn([isize; D]) -> S>(&self, i: [usize; D], at: F) -> S {
        let mut k = 0usize;
        for d in 0..D {
            k += (i[d] - self.lo[d] as usize) * self.sd[d];
        }
        let nt = self.offsets.len();
        let mut s = S::zero();
        for (t, o) in self.offsets.iter().enumerate() {
            s += at(std::array::from_fn(|d| o[d] as isize)) * self.w[k * nt + t];
        }
        s
    }
    fn properties(&self) -> OpProps {
        self.props
    }
    fn bound_box(&self) -> Option<([u64; D], [u64; D])> {
        Some((self.lo, self.ext))
    }
}

/// Finite-difference order of the [`Laplacian`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FdOrder {
    /// second order: 3 points per dimension (width 1)
    Fd2,
    /// fourth order: 5 points per dimension (width 2)
    Fd4,
}

/// The discrete Laplacian `sum_d d^2/dx_d^2` with spacings `h_d`, for any scalar. Real symmetric (negative
/// semidefinite) on periodic and homogeneous-Dirichlet grids.
///
/// Order of the sums at a point: for each dimension `d` in turn, `(u_{+e_d} + u_{-e_d}) / h_d^2` (FD2), or
/// `(16 (u_{+e_d} + u_{-e_d}) - (u_{+2e_d} + u_{-2e_d})) / (12 h_d^2)` (FD4), added to an accumulator starting at 0;
/// then the centre term `c_0 u_0`.
#[derive(Clone, Debug, PartialEq)]
pub struct Laplacian<const D: usize> {
    ih2: [f64; D],
    c0: f64,
    order: FdOrder,
}

impl<const D: usize> Laplacian<D> {
    /// The Laplacian of `order` on `grid`'s spacings.
    pub fn new(grid: &Grid<D>, order: FdOrder) -> Self {
        let ih2: [f64; D] = std::array::from_fn(|d| 1.0 / (grid.h(d) * grid.h(d)));
        let sum: f64 = ih2.iter().sum();
        let c0 = match order {
            FdOrder::Fd2 => -2.0 * sum,
            FdOrder::Fd4 => -2.5 * sum,
        };
        Self { ih2, c0, order }
    }
    /// Second order.
    pub fn fd2(grid: &Grid<D>) -> Self {
        Self::new(grid, FdOrder::Fd2)
    }
    /// Fourth order.
    pub fn fd4(grid: &Grid<D>) -> Self {
        Self::new(grid, FdOrder::Fd4)
    }
    /// The order.
    pub fn order(&self) -> FdOrder {
        self.order
    }
    /// The centre weight `c_0` (the diagonal away from Dirichlet edges).
    pub fn centre(&self) -> f64 {
        self.c0
    }
}

impl<S: Scalar, const D: usize> Stencil<S, D> for Laplacian<D> {
    fn width(&self) -> usize {
        match self.order {
            FdOrder::Fd2 => 1,
            FdOrder::Fd4 => 2,
        }
    }
    fn reach(&self) -> Reach {
        Reach::Faces
    }
    #[inline]
    fn point<F: Fn([isize; D]) -> S>(&self, _i: [usize; D], at: F) -> S {
        let e = |d: usize, k: isize| -> [isize; D] {
            std::array::from_fn(|t| if t == d { k } else { 0 })
        };
        let mut s = S::zero();
        match self.order {
            FdOrder::Fd2 => {
                for (d, &w) in self.ih2.iter().enumerate() {
                    s += (at(e(d, 1)) + at(e(d, -1))).mul_real(w);
                }
            }
            FdOrder::Fd4 => {
                for (d, &w) in self.ih2.iter().enumerate() {
                    let near = (at(e(d, 1)) + at(e(d, -1))).mul_real(16.0);
                    let far = at(e(d, 2)) + at(e(d, -2));
                    s += (near - far).mul_real(w / 12.0);
                }
            }
        }
        s + at([0; D]).mul_real(self.c0)
    }
    fn properties(&self) -> OpProps {
        OpProps::GENERAL
            .with_hermitian(true)
            .with_real(true)
            .with_complex_symmetric(true)
    }
}

/// How a stencil wider than one point reads past a vertex-centred Dirichlet boundary point.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GhostRule {
    /// The odd reflection `u(x_b - s) = 2 g(x_b) - u(x_b + s)` (default): keeps a symmetric stencil symmetric and
    /// is exact for the sine modes of the homogeneous problem, but is only second-order accurate for general data
    /// (FD4 drops to order 2 at the boundary).
    #[default]
    Reflect,
    /// The degree-4 extrapolation through the boundary value and the first four interior points, `u(x_b - h) =
    /// 5 g - 10 u_1 + 10 u_2 - 5 u_3 + u_4` (width-2 stencils only): keeps FD4 fourth order with boundary data. The
    /// operator is no longer symmetric (properties `GENERAL`); a box at a Dirichlet edge needs at least 4 points
    /// across it.
    Extrapolate,
}

/// The geometry the shell resolution needs (this PE's box in the grid).
#[derive(Clone, Debug)]
struct Geo<const D: usize> {
    lo: [isize; D],
    ext: [isize; D],
    n: [isize; D],
    periodic: [bool; D],
    dirichlet: [bool; D],
    extrapolate: bool,
}

impl<const D: usize> Geo<D> {
    fn new(lay: &GridLayout<D>) -> Self {
        let b = lay.local_box();
        let g = lay.grid();
        Self {
            lo: std::array::from_fn(|d| b.lo[d] as isize),
            ext: std::array::from_fn(|d| (b.hi[d] - b.lo[d]) as isize),
            n: std::array::from_fn(|d| g.n[d] as isize),
            periodic: std::array::from_fn(|d| g.bc[d] == Boundary::Periodic),
            dirichlet: std::array::from_fn(|d| g.bc[d] == Boundary::Dirichlet),
            extrapolate: false,
        }
    }
    #[inline]
    fn in_box(&self, j: [isize; D]) -> bool {
        (0..D).all(|d| j[d] >= 0 && j[d] < self.ext[d])
    }
    /// The global index of local point `j`, periodic dimensions wrapped.
    #[inline]
    fn wrapped_global(&self, j: [isize; D]) -> [isize; D] {
        std::array::from_fn(|d| {
            let g = self.lo[d] + j[d];
            if self.periodic[d] {
                g.rem_euclid(self.n[d])
            } else {
                g
            }
        })
    }
}

/// The value at local point `j`: inside the domain `inside(j)`; at a Dirichlet boundary point the boundary value
/// (`affine`) or zero (the linear part); past it the odd reflection `2 g - u(mirror)` (`-u(mirror)` linear), or
/// with [`GhostRule::Extrapolate`] `5 g - 10 u_1 + 10 u_2 - 5 u_3 + u_4` (`g` taken as zero in the linear part).
#[inline]
fn resolve<S: Scalar, const D: usize>(
    geo: &Geo<D>,
    j: [isize; D],
    inside: &impl Fn([isize; D]) -> S,
    bval: &impl Fn([isize; D]) -> S,
    affine: bool,
) -> S {
    if !geo.in_box(j) {
        for d in 0..D {
            if !geo.dirichlet[d] {
                continue;
            }
            let g = geo.lo[d] + j[d];
            let n = geo.n[d];
            if geo.extrapolate && (g == -2 || g == n + 1) {
                // the interior points 1 .. 4 away from the boundary point, nearest first
                let (gb, step) = if g < 0 { (-1, 1) } else { (n, -1) };
                let at = |s: isize| {
                    let mut jm = j;
                    jm[d] = gb + s * step - geo.lo[d];
                    resolve(geo, jm, inside, bval, affine)
                };
                let bv = if affine {
                    let mut jb = j;
                    jb[d] = gb - geo.lo[d];
                    bval(jb)
                } else {
                    S::zero()
                };
                return bv.mul_real(5.0) - at(1).mul_real(10.0) + at(2).mul_real(10.0)
                    - at(3).mul_real(5.0)
                    + at(4);
            }
            if g < -1 || g > n {
                let (gb, gm) = if g < -1 { (-1, -2 - g) } else { (n, 2 * n - g) };
                let mut jm = j;
                jm[d] = gm - geo.lo[d];
                let v = resolve(geo, jm, inside, bval, affine);
                if affine {
                    let mut jb = j;
                    jb[d] = gb - geo.lo[d];
                    return bval(jb).mul_real(2.0) - v;
                }
                return -v;
            }
            if g == -1 || g == n {
                return if affine { bval(j) } else { S::zero() };
            }
        }
    }
    inside(j)
}

/// The shell of the box (every point within `w` of a box face), visited once each, slab by slab.
fn for_each_shell<const D: usize>(ext: [usize; D], w: usize, mut f: impl FnMut([usize; D])) {
    for d in 0..D {
        let bands = [
            (0, w.min(ext[d])),
            (w.max(ext[d].saturating_sub(w)), ext[d]),
        ];
        for (a, b) in bands {
            if a >= b {
                continue;
            }
            let lo: [usize; D] = std::array::from_fn(|e| match e.cmp(&d) {
                std::cmp::Ordering::Less => w,
                std::cmp::Ordering::Equal => a,
                std::cmp::Ordering::Greater => 0,
            });
            let hi: [usize; D] = std::array::from_fn(|e| match e.cmp(&d) {
                std::cmp::Ordering::Less => ext[e].saturating_sub(w),
                std::cmp::Ordering::Equal => b,
                std::cmp::Ordering::Greater => ext[e],
            });
            for_each_index(lo, hi, &mut f);
        }
    }
}

#[cfg(feature = "lamellar")]
struct DistPart<S: Scalar, const D: usize> {
    team: std::sync::Arc<lamellar::LamellarTeam>,
    opts: crate::halo::GridHaloOpts,
    halos: Vec<crate::halo::GridHalo<S, D>>,
}

/// A stencil on a (decomposed) grid as a [`LinearOperator<S>`] with `Error = Infallible`: `apply` is the linear part
/// (Dirichlet boundary values zero), [`StencilOperator::affine`] the boundary contribution. See the
/// [module documentation](self).
pub struct StencilOperator<S: Scalar, St: Stencil<S, D>, B: BoundaryData<S, D>, const D: usize> {
    layout: GridLayout<D>,
    stencil: St,
    bc: B,
    width: usize,
    geo: Geo<D>,
    par: bool,
    #[cfg(feature = "lamellar")]
    dist: Option<DistPart<S, D>>,
    _s: PhantomData<S>,
}

impl<S: Scalar, St: Stencil<S, D>, B: BoundaryData<S, D>, const D: usize>
    StencilOperator<S, St, B, D>
{
    /// A stencil bound to one PE's box ([`Stencil::bound_box`]) must be bound to this layout's box (local check).
    fn check_bound(layout: &GridLayout<D>, stencil: &St) -> Result<(), PdeLocalError> {
        match stencil.bound_box() {
            Some((lo, ext)) => {
                let b = layout.local_box();
                let bext = b.extent();
                if lo != b.lo || (0..D).any(|d| ext[d] != bext[d] as u64) {
                    return Err(PdeLocalError::Invalid(
                        "the stencil (a Variable) was built for another box than the operator's layout",
                    ));
                }
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn check(layout: &GridLayout<D>, w: usize) -> Result<(), PdeLocalError> {
        let g = layout.grid();
        for d in 0..D {
            if (g.n[d] as usize) < w {
                return Err(PdeLocalError::Invalid(
                    "the grid is narrower than the stencil width",
                ));
            }
            let split = layout.decomp().pes[d] > 1 || g.bc[d] == Boundary::Periodic;
            if split && (0..layout.np()).any(|p| layout.box_of(p).extent()[d] < w) {
                return Err(PdeLocalError::Invalid(
                    "a box is narrower than the stencil width",
                ));
            }
        }
        Ok(())
    }

    /// The serial operator (one PE owns the grid; no Lamellar).
    pub fn serial(grid: Grid<D>, stencil: St, bc: B) -> Result<Self, PdeLocalError> {
        let layout = GridLayout::serial(&grid)?;
        let width = stencil.width();
        Self::check(&layout, width)?;
        Self::check_bound(&layout, &stencil)?;
        Ok(Self {
            geo: Geo::new(&layout),
            layout,
            stencil,
            bc,
            width,
            par: false,
            #[cfg(feature = "lamellar")]
            dist: None,
            _s: PhantomData,
        })
    }

    /// **Collective** (every PE of `team`, with the same arguments): the distributed operator; builds the halo of
    /// one column. The argument checks give the same answer on every PE for the same arguments.
    #[cfg(feature = "lamellar")]
    pub fn new(
        team: &std::sync::Arc<lamellar::LamellarTeam>,
        grid: Grid<D>,
        decomp: crate::grid::BoxDecomp<D>,
        stencil: St,
        bc: B,
        opts: crate::halo::GridHaloOpts,
    ) -> Result<Self, crate::error::PdeError<Infallible>> {
        use crate::error::PdeFailure;
        use lamellar_solvers::SolverError;
        let me = team
            .team_pe_id()
            .map_err(|_| SolverError::Method(PdeFailure::Decomp("this PE is not in the team")))?;
        if decomp.np() != team.num_pes() {
            return Err(SolverError::Method(PdeFailure::Decomp(
                "the decomposition does not match the team size",
            )));
        }
        let layout = GridLayout::new(&grid, &decomp, me)?;
        let width = stencil.width();
        Self::check(&layout, width)?;
        if stencil.bound_box().is_some() {
            // a per-PE check: agreed, so that no PE goes on into the halo construction alone
            let local = Self::check_bound(&layout, &stencil)
                .map_err(crate::error::PdeError::<Infallible>::from);
            let mut comm =
                lamellar_solvers::comm::TeamComm::new(team).map_err(SolverError::from)?;
            lamellar_solvers::error::agree_result(&mut comm, local)?;
        }
        let h = crate::halo::GridHalo::new(
            team,
            &layout,
            width.max(1),
            stencil.reach(),
            1,
            opts.clone(),
        )?;
        Ok(Self {
            geo: Geo::new(&layout),
            layout,
            stencil,
            bc,
            width,
            par: false,
            dist: Some(DistPart {
                team: team.clone(),
                opts,
                halos: vec![h],
            }),
            _s: PhantomData,
        })
    }

    /// The ghost rule past Dirichlet boundary points (default [`GhostRule::Reflect`]). Local and the same on every
    /// PE for the same arguments: `Invalid` for [`GhostRule::Extrapolate`] with a stencil wider than 2, or with a
    /// box at a Dirichlet edge narrower than 4 points across it (on any PE), or a grid narrower than 4.
    pub fn with_ghost_rule(mut self, rule: GhostRule) -> Result<Self, PdeLocalError> {
        if rule == GhostRule::Extrapolate {
            if self.width > 2 {
                return Err(PdeLocalError::Invalid(
                    "GhostRule::Extrapolate needs a stencil of width <= 2",
                ));
            }
            let g = self.layout.grid();
            for d in 0..D {
                if g.bc[d] != Boundary::Dirichlet || self.width < 2 {
                    continue;
                }
                let n = g.n[d];
                let narrow = (0..self.layout.np()).any(|p| {
                    let b = self.layout.box_of(p);
                    (b.lo[d] == 0 || b.hi[d] == n) && b.hi[d] - b.lo[d] < 4
                });
                if n < 4 || narrow {
                    return Err(PdeLocalError::Invalid(
                        "GhostRule::Extrapolate needs 4 points across every box at a Dirichlet edge",
                    ));
                }
            }
        }
        self.geo.extrapolate = rule == GhostRule::Extrapolate;
        Ok(self)
    }

    /// Use the rayon pool for the interior (never changes results). Off by default; enable inside `pool.install` (see `TsqrOpts::par`).
    #[must_use]
    pub fn with_par(mut self, par: bool) -> Self {
        self.par = par;
        self
    }

    /// The layout.
    pub fn layout(&self) -> &GridLayout<D> {
        &self.layout
    }

    /// The grid.
    pub fn grid(&self) -> &Grid<D> {
        self.layout.grid()
    }

    /// The stencil.
    pub fn stencil(&self) -> &St {
        &self.stencil
    }

    /// The stencil, mutably (crate-internal: its width, reach and box must not change).
    pub(crate) fn stencil_mut(&mut self) -> &mut St {
        &mut self.stencil
    }

    /// The halo counters of the `cols`-column halo, if it exists (distributed operators).
    #[cfg(feature = "lamellar")]
    pub fn halo_stats(&self, cols: usize) -> Option<&crate::halo::HaloStats> {
        self.dist
            .as_ref()?
            .halos
            .iter()
            .find(|h| h.cols() == cols)
            .map(|h| h.stats())
    }

    /// This PE's diagonal block of the linear part in CSR, for [`BlockIlu0`](lamellar_solvers::linear::BlockIlu0):
    /// row and column `k` are local point `k` (lexicographic in the box), columns sorted. Couplings to other PEs'
    /// points are dropped; a periodic wrap onto this PE's own box is kept, and the Dirichlet reflection terms are
    /// included as in [`LinearOperator::diagonal`]. Exact zeros are dropped except on the diagonal (every row
    /// holds its diagonal). Each entry is the stencil evaluated on a unit vector, so `(block x)_k` and
    /// `(A x)_k` (with zero ghosts) agree to rounding (the summation order differs). Local.
    pub fn local_block(&self) -> lamellar_solvers::sparse::CsrMatrix<S> {
        let ext = self.layout.extent();
        let origin = self.layout.local_box().lo;
        let sd = crate::grid::field::strides(ext);
        let geo = &self.geo;
        let zero = |_: [isize; D]| S::zero();
        // the local index of point j if it is on this PE (periodic dimensions wrapped)
        let col = |j: [isize; D]| -> Option<usize> {
            let g = geo.wrapped_global(j);
            let mut k = 0usize;
            for d in 0..D {
                let l = g[d] - geo.lo[d];
                if l < 0 || l >= geo.ext[d] {
                    return None;
                }
                k += l as usize * sd[d];
            }
            Some(k)
        };
        let n = self.layout.local_len();
        let mut indptr = Vec::with_capacity(n + 1);
        let mut indices = Vec::new();
        let mut vals = Vec::new();
        indptr.push(0u64);
        let mut k = 0usize;
        for_each_index([0; D], ext, |i| {
            let ii: [isize; D] = std::array::from_fn(|d| i[d] as isize);
            let gi: [usize; D] = std::array::from_fn(|d| origin[d] as usize + i[d]);
            let touched = std::cell::RefCell::new(vec![k]);
            let rec = |j: [isize; D]| {
                if let Some(c) = col(j) {
                    touched.borrow_mut().push(c);
                }
                S::zero()
            };
            let _ = self.stencil.point(gi, |off| {
                let j: [isize; D] = std::array::from_fn(|d| ii[d] + off[d]);
                resolve(geo, j, &rec, &zero, false)
            });
            let mut cols = touched.into_inner();
            cols.sort_unstable();
            cols.dedup();
            for c in cols {
                let unit = |j: [isize; D]| {
                    if col(j) == Some(c) {
                        S::one()
                    } else {
                        S::zero()
                    }
                };
                let v = self.stencil.point(gi, |off| {
                    let j: [isize; D] = std::array::from_fn(|d| ii[d] + off[d]);
                    resolve(geo, j, &unit, &zero, false)
                });
                if c == k || v.abs2() > 0.0 {
                    indices.push(c as u32);
                    vals.push(v);
                }
            }
            indptr.push(indices.len() as u64);
            k += 1;
        });
        lamellar_solvers::sparse::CsrMatrix {
            nrows: n,
            ncols: n,
            indptr,
            indices,
            vals,
        }
    }

    /// The boundary value at local point `j` at time `t`.
    fn bval(&self, j: [isize; D], t: f64) -> S {
        let g = self.layout.grid();
        let x: [f64; D] = std::array::from_fn(|d| g.coord(d, (self.geo.lo[d] + j[d]) as i64));
        self.bc.value(x, t)
    }

    /// `b = b_g(t)`, the boundary contribution of the affine stencil (zero for homogeneous data). Local.
    pub fn affine(&mut self, t: f64, b: &mut [S]) -> Result<(), Infallible> {
        b.iter_mut().for_each(|v| *v = S::zero());
        if self.bc.is_zero() {
            return Ok(());
        }
        let ext = self.layout.extent();
        let origin = self.layout.local_box().lo;
        let sd = crate::grid::field::strides(ext);
        let geo = &self.geo;
        let zero = |_: [isize; D]| S::zero();
        let bv = |j: [isize; D]| self.bval(j, t);
        for_each_shell(ext, self.width, |i| {
            let k: usize = (0..D).map(|d| i[d] * sd[d]).sum();
            let gi: [usize; D] = std::array::from_fn(|d| origin[d] as usize + i[d]);
            b[k] = self.stencil.point(gi, |off| {
                let j: [isize; D] = std::array::from_fn(|d| i[d] as isize + off[d]);
                resolve(geo, j, &zero, &bv, true)
            });
        });
        Ok(())
    }

    /// The shell of `y = A x` for `b` columns, with `ghost(j, c)` the value of an out-of-box point inside the
    /// domain.
    #[allow(clippy::too_many_arguments)]
    fn shell(
        stencil: &St,
        geo: &Geo<D>,
        width: usize,
        origin: [u64; D],
        x: &[S],
        y: &mut [S],
        b: usize,
        ghost: impl Fn([isize; D], usize) -> S,
        post: &impl Fn(usize, S, S) -> S,
    ) {
        let ext: [usize; D] = std::array::from_fn(|d| geo.ext[d] as usize);
        let sd = crate::grid::field::strides(ext);
        let zero = |_: [isize; D]| S::zero();
        for_each_shell(ext, width, |i| {
            let k: usize = (0..D).map(|d| i[d] * sd[d]).sum();
            let gi: [usize; D] = std::array::from_fn(|d| origin[d] as usize + i[d]);
            for c in 0..b {
                let inside = |j: [isize; D]| -> S {
                    if geo.in_box(j) {
                        let kk: usize = (0..D).map(|d| j[d] as usize * sd[d]).sum();
                        x[kk * b + c]
                    } else {
                        ghost(j, c)
                    }
                };
                let v = stencil.point(gi, |off| {
                    let j: [isize; D] = std::array::from_fn(|d| i[d] as isize + off[d]);
                    resolve(geo, j, &inside, &zero, false)
                });
                y[k * b + c] = post(k, v, x[k * b + c]);
            }
        });
    }

    /// `y = A x` for `b` columns (row-major `local_len x b`).
    fn apply_cols(&mut self, b: usize, x: &[S], y: &mut [S]) {
        self.apply_cols_post(b, x, y, &|_, v, _| v);
    }

    /// `y_kc = post(k, (A x)_kc, x_kc)` for `b` columns, `k` the local point index: a point-wise operation fused
    /// into the stencil's store (one pass over `y`; the same bits as `apply_cols` followed by a loop applying
    /// `post`). Collective as `apply_cols`.
    pub(crate) fn apply_cols_post<P: Fn(usize, S, S) -> S + Sync>(
        &mut self,
        b: usize,
        x: &[S],
        y: &mut [S],
        post: &P,
    ) {
        let n = self.layout.local_len();
        let ext = self.layout.extent();
        let origin = self.layout.local_box().lo;
        let w = self.width;
        let ok = x.len() == n * b && y.len() == n * b && b > 0;
        debug_assert!(
            ok,
            "StencilOperator: blocks of {} and {} elements, expected {}",
            x.len(),
            y.len(),
            n * b
        );
        let ilo = [w; D];
        let ihi: [usize; D] = std::array::from_fn(|d| ext[d].saturating_sub(w));
        let stencil = &self.stencil;
        let geo = &self.geo;
        let par = self.par;
        #[cfg(feature = "lamellar")]
        let layout = &self.layout;
        #[cfg(feature = "lamellar")]
        if let Some(dist) = &mut self.dist {
            let cols = b.max(1);
            let pos = match dist.halos.iter().position(|h| h.cols() == cols) {
                Some(p) => p,
                None => {
                    // collective: every PE calls apply_block with the same b
                    let h = crate::halo::GridHalo::new(
                        &dist.team,
                        layout,
                        w.max(1),
                        stencil.reach(),
                        cols,
                        dist.opts.clone(),
                    )
                    .unwrap_or_else(|e| crate::error::fatal(&format!("halo construction: {e}")));
                    dist.halos.push(h);
                    dist.halos.len() - 1
                }
            };
            let halo = &mut dist.halos[pos];
            let ycell = RefCell::new(y);
            // `exchange` checks x; a wrong y (or b = 0) skips both callbacks here (the exchange still synchronizes)
            let r = halo.exchange(
                x,
                || {
                    if ok {
                        let mut y = ycell.borrow_mut();
                        HostGrid.interior(stencil, x, &mut y, ext, b, origin, ilo, ihi, par, post);
                    }
                },
                |gh| {
                    if !ok {
                        return;
                    }
                    let mut y = ycell.borrow_mut();
                    Self::shell(
                        stencil,
                        geo,
                        w,
                        origin,
                        x,
                        &mut y,
                        b,
                        |j, c| {
                            gh.get(j, c)
                                .unwrap_or_else(|| crate::error::fatal("a ghost outside the halo"))
                        },
                        post,
                    );
                },
            );
            match r {
                Ok(_) => {}
                Err(lamellar_solvers::dist::DistError::Shape { .. }) if !ok => {}
                Err(e) => crate::error::fatal(&format!("halo exchange: {e}")),
            }
            return;
        }
        if !ok {
            return;
        }
        HostGrid.interior(stencil, x, y, ext, b, origin, ilo, ihi, par, post);
        let ghost = |j: [isize; D], c: usize| -> S {
            // serial: the box is the grid; wrap the periodic dimensions
            let g = geo.wrapped_global(j);
            let sd = crate::grid::field::strides(ext);
            let kk: usize = (0..D).map(|d| g[d] as usize * sd[d]).sum();
            x[kk * b + c]
        };
        Self::shell(stencil, geo, w, origin, x, y, b, ghost, post);
    }
}

impl<S: Scalar, St: Stencil<S, D>, B: BoundaryData<S, D>, const D: usize> DistOperator
    for StencilOperator<S, St, B, D>
{
    fn global_len(&self) -> u64 {
        self.layout.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.layout.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.layout.identity()
    }
}

impl<S: Scalar, St: Stencil<S, D>, B: BoundaryData<S, D>, const D: usize> LinearOperator<S>
    for StencilOperator<S, St, B, D>
{
    type Error = Infallible;
    /// **Collective** (distributed: one halo exchange). Lengths are the caller's responsibility (the solvers check
    /// them first); with wrong lengths `y` is unspecified (debug builds assert).
    fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Infallible> {
        self.apply_cols(1, x, y);
        Ok(())
    }
    /// One halo exchange of `b` columns (a halo per column count is built on first use, collectively); the same
    /// bits as the column loop.
    fn apply_block(&mut self, b: usize, x: &[S], y: &mut [S]) -> Result<(), Infallible> {
        if b == 0 {
            return Ok(());
        }
        self.apply_cols(b, x, y);
        Ok(())
    }
    /// The stencil's properties; `GENERAL` with [`GhostRule::Extrapolate`] at a Dirichlet edge of a width-2 stencil
    /// (the extrapolated ghosts make the operator non-symmetric).
    fn properties(&self) -> OpProps {
        let edge = (0..D).any(|d| self.geo.dirichlet[d]);
        if self.geo.extrapolate && edge && self.width >= 2 {
            return OpProps::GENERAL;
        }
        self.stencil.properties()
    }
    /// The diagonal of the linear part (including the reflection terms at Dirichlet edges). Local.
    fn diagonal(&self, dg: &mut [S]) -> Option<()> {
        let ext = self.layout.extent();
        let origin = self.layout.local_box().lo;
        let geo = &self.geo;
        let zero = |_: [isize; D]| S::zero();
        let mut k = 0usize;
        for_each_index([0; D], ext, |i| {
            let ii: [isize; D] = std::array::from_fn(|d| i[d] as isize);
            let me = geo.wrapped_global(ii);
            let gi: [usize; D] = std::array::from_fn(|d| origin[d] as usize + i[d]);
            let ind = |j: [isize; D]| {
                if geo.wrapped_global(j) == me {
                    S::one()
                } else {
                    S::zero()
                }
            };
            dg[k] = self.stencil.point(gi, |off| {
                let j: [isize; D] = std::array::from_fn(|d| ii[d] + off[d]);
                resolve(geo, j, &ind, &zero, false)
            });
            k += 1;
        });
        Some(())
    }
}
