//! Geometric multigrid on box grids: the levels of a [`lamellar_solvers::linear::mg::Hierarchy`].
//!
//! - **Coarsening** ([`coarsen`]): factor 2 on vertex-centred Dirichlet grids with an odd number of points per
//!   dimension (`n -> (n - 1) / 2`, fine point `2 i + 1` is coarse point `i`, the spacing doubles). The coarse boxes
//!   follow the fine ones: coarse point `i` belongs to the PE that owns fine point `2 i + 1`
//!   ([`BoxDecomp::from_splits`]), so the transfers only reach one point into the neighbours.
//! - **Transfers**: full weighting (`R`, tensor weights `1/4, 1/2, 1/4`) and (bi/tri)linear interpolation (`P`),
//!   with `R = 2^{-D} P^T`; each is one halo exchange of width 1 with corners ([`Reach::All`]).
//! - **Coarse operators**: rediscretization; the caller's `build` closure makes the operator of every level from
//!   its grid and decomposition (the Laplacian at the coarse spacing, the linearization at the restricted iterate).
//! - **Smoothers** ([`Smoother`]): damped Jacobi (default `ω = 0.8`; one operator application per sweep), and
//!   red-black Gauss-Seidel (two applications per sweep, red then black; reversed after the coarse correction so the
//!   cycle stays symmetric). Red-black is an exact Gauss-Seidel ordering for stencils that couple a point only to
//!   points of the other colour (5- and 7-point); with diagonal couplings (9-point) it is a two-colour hybrid.
//! - **Coarsest level**: coarsening stops when a dimension cannot be halved, a coarse box would be empty, or
//!   [`GmgOpts::max_levels`] is reached; the coarsest level is smoothed [`MgOpts::coarse_sweeps`] times. At large PE
//!   counts the coarsest grid stays large (one point per box at least); agglomerating it onto fewer PEs is a later
//!   addition.
//!
//! Every level operator is `Infallible`; a transfer's halo exchange cannot fail with the lengths the hierarchy
//! allocates (an unexpected transport error aborts, as in [`crate::stencil::StencilOperator`]). Results equal the
//! serial hierarchy's bitwise at the same grid (the transfers and smoothers are pointwise; the level operators are).
//!
//! [`MgOpts::coarse_sweeps`]: lamellar_solvers::linear::mg::MgOpts::coarse_sweeps

#![forbid(unsafe_code)]

#[cfg(feature = "lamellar")]
use crate::error::PdeError;
use crate::error::PdeLocalError;
use crate::grid::{Boundary, BoxDecomp, Centring, Grid, GridLayout};
#[cfg(feature = "lamellar")]
use crate::halo::{GridHalo, GridHaloOpts};
#[cfg(feature = "lamellar")]
use crate::stencil::Reach;
use lamellar_solvers::linear::mg::{Hierarchy, Level};
use lamellar_solvers::linear::{DistOperator, LinearOperator, OpProps};
use std::convert::Infallible;
use std::ops::Range;

/// The transfer halo of a level (none without the `lamellar` feature).
#[cfg(feature = "lamellar")]
type Halo<const D: usize> = GridHalo<f64, D>;
#[cfg(not(feature = "lamellar"))]
#[allow(dead_code)]
#[derive(Debug)]
struct Halo<const D: usize>;

/// The operator of one level, made by the caller.
pub type LevelOp = Box<dyn LinearOperator<f64, Error = Infallible>>;

/// A level smoother.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Smoother {
    /// `x += ω D^{-1} (b - A x)`
    Jacobi {
        /// the damping (in `(0, 1]`; 0.8 is the usual choice for the Laplacian)
        omega: f64,
    },
    /// red-black Gauss-Seidel: red points (even sum of global indices), then black; black then red after the coarse
    /// correction
    RedBlack,
}

/// Options of a geometric hierarchy.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct GmgOpts {
    /// the smoother on every level (default `Jacobi { omega: 0.8 }`)
    pub smoother: Smoother,
    /// the most levels (default 20)
    pub max_levels: usize,
    /// declare every level operator Hermitian positive definite (default `false`): the caller asserts it (for
    /// example `-Δ_h` with Dirichlet data, which the stencil declares only Hermitian), so that an HPD cycle
    /// ([`MgOpts::hpd`](lamellar_solvers::linear::mg::MgOpts::hpd)) can precondition CG. A level operator that does
    /// not declare itself Hermitian is refused.
    pub spd: bool,
    /// the halo options of the transfers (distributed hierarchies)
    #[cfg(feature = "lamellar")]
    pub halo: GridHaloOpts,
}

impl Default for GmgOpts {
    fn default() -> Self {
        Self {
            smoother: Smoother::Jacobi { omega: 0.8 },
            max_levels: 20,
            spd: false,
            #[cfg(feature = "lamellar")]
            halo: GridHaloOpts::default(),
        }
    }
}

impl GmgOpts {
    /// Set the smoother.
    #[must_use]
    pub fn with_smoother(mut self, s: Smoother) -> Self {
        self.smoother = s;
        self
    }
    /// Set [`Self::spd`].
    #[must_use]
    pub fn with_spd(mut self, v: bool) -> Self {
        self.spd = v;
        self
    }
    /// Set the most levels.
    #[must_use]
    pub fn with_max_levels(mut self, v: usize) -> Self {
        self.max_levels = v;
        self
    }
}

/// The next coarser grid and decomposition, if `grid` can be coarsened: vertex-centred, Dirichlet in every
/// dimension, an odd number of points `n >= 3`, and every coarse box nonempty. Local (the same on every PE).
pub fn coarsen<const D: usize>(
    grid: &Grid<D>,
    decomp: &BoxDecomp<D>,
) -> Option<(Grid<D>, BoxDecomp<D>)> {
    if grid.centring != Centring::Vertex
        || (0..D).any(|d| {
            grid.bc[d] != Boundary::Dirichlet || grid.n[d] < 3 || grid.n[d].is_multiple_of(2)
        })
    {
        return None;
    }
    let fine = decomp.splits_on(grid);
    // coarse point i is owned by the owner of fine point 2 i + 1: the slab boundary s becomes floor(s / 2)
    let splits: [Vec<u64>; D] = std::array::from_fn(|d| fine[d].iter().map(|s| s / 2).collect());
    if splits.iter().any(|s| s.windows(2).any(|w| w[0] >= w[1])) {
        return None;
    }
    let n: [u64; D] = std::array::from_fn(|d| (grid.n[d] - 1) / 2);
    let g = Grid::new(n, grid.lo, grid.hi, grid.bc).ok()?;
    Some((g, BoxDecomp::from_splits(splits)))
}

/// One level of a geometric hierarchy ([`Level`]).
pub struct GridLevel<const D: usize> {
    op: LevelOp,
    props: OpProps,
    lay: GridLayout<D>,
    coarse: Option<GridLayout<D>>,
    dinv: Vec<f64>,
    smoother: Smoother,
    tmp: Vec<f64>,
    halos: Option<(Halo<D>, Option<Halo<D>>)>,
}

impl<const D: usize> std::fmt::Debug for GridLevel<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GridLevel")
            .field("grid", &self.lay.grid().n)
            .field("pes", &self.lay.decomp().pes)
            .field("smoother", &self.smoother)
            .finish()
    }
}

/// The parity colour of a global index.
fn colour<const D: usize>(i: [u64; D]) -> bool {
    i.iter().sum::<u64>().is_multiple_of(2)
}

impl<const D: usize> GridLevel<D> {
    fn new(
        op: LevelOp,
        lay: GridLayout<D>,
        coarse: Option<GridLayout<D>>,
        opts: &GmgOpts,
    ) -> Result<Self, PdeLocalError> {
        let smoother = opts.smoother;
        let mut props = op.properties();
        if opts.spd {
            if !props.hermitian {
                return Err(PdeLocalError::Invalid(
                    "multigrid: spd declared for a level operator that is not Hermitian",
                ));
            }
            props = props.with_positive_definite(true);
        }
        if op.local_len() != lay.local_len() {
            return Err(PdeLocalError::Invalid(
                "multigrid: a level operator's length is not its layout's",
            ));
        }
        if let Smoother::Jacobi { omega } = smoother
            && !(omega > 0.0 && omega <= 1.0)
        {
            return Err(PdeLocalError::Invalid("multigrid: Jacobi omega in (0, 1]"));
        }
        let mut dinv = vec![0.0; lay.local_len()];
        op.diagonal(&mut dinv).ok_or(PdeLocalError::Invalid(
            "multigrid: a level operator without a diagonal",
        ))?;
        if dinv.iter().any(|d| !(d.is_finite() && *d != 0.0)) {
            return Err(PdeLocalError::Invalid(
                "multigrid: a zero or non-finite diagonal entry",
            ));
        }
        dinv.iter_mut().for_each(|d| *d = 1.0 / *d);
        let tmp = vec![0.0; lay.local_len()];
        Ok(Self {
            props,
            op,
            lay,
            coarse,
            dinv,
            smoother,
            tmp,
            halos: None,
        })
    }

    /// The layout of this level.
    pub fn layout(&self) -> &GridLayout<D> {
        &self.lay
    }

    /// The counters of the transfer halos (distributed levels): the restriction's (on this level) and the
    /// prolongation's (on the next coarser level; `None` on the coarsest).
    #[cfg(feature = "lamellar")]
    pub fn transfer_halo_stats(
        &self,
    ) -> Option<(&crate::halo::HaloStats, Option<&crate::halo::HaloStats>)> {
        self.halos
            .as_ref()
            .map(|(f, c)| (f.stats(), c.as_ref().map(GridHalo::stats)))
    }

    /// Run `f` with a reader of `x` (this level's layout `lay`, local data `x`) at any local coordinate within one
    /// point of the box: inside from `x`, outside from the halo (or 0 past the grid's Dirichlet edge).
    fn with_reader<R>(
        lay: &GridLayout<D>,
        halo: Option<&mut Halo<D>>,
        x: &[f64],
        f: impl FnOnce(&dyn Fn([isize; D]) -> f64) -> R,
    ) -> R {
        let b = lay.local_box();
        let ext = b.extent();
        let st = strides(ext);
        let n = lay.grid().n;
        let inside = move |j: [isize; D]| (0..D).all(|d| j[d] >= 0 && (j[d] as usize) < ext[d]);
        let outside_grid = move |j: [isize; D]| {
            (0..D).any(|d| b.lo[d] as isize + j[d] < 0 || b.lo[d] as isize + j[d] >= n[d] as isize)
        };
        let at = move |j: [isize; D]| -> usize { (0..D).map(|d| j[d] as usize * st[d]).sum() };
        #[cfg(feature = "lamellar")]
        if let Some(h) = halo {
            let mut f = Some(f);
            let r = h.exchange(
                x,
                || None,
                |g| {
                    let read = |j: [isize; D]| -> f64 {
                        if inside(j) {
                            x[at(j)]
                        } else if outside_grid(j) {
                            0.0
                        } else {
                            g.get(j, 0).unwrap_or_else(|| {
                                crate::error::fatal("multigrid: a ghost outside the halo")
                            })
                        }
                    };
                    f.take().map(|f| f(&read))
                },
            );
            return match r {
                Ok((_, Some(v))) => v,
                Ok(_) => crate::error::fatal("multigrid: the transfer did not run"),
                Err(e) => crate::error::fatal(&format!("multigrid: halo exchange: {e}")),
            };
        }
        #[cfg(not(feature = "lamellar"))]
        let _ = halo;
        let read = |j: [isize; D]| -> f64 {
            if inside(j) {
                x[at(j)]
            } else {
                // serial: the box is the grid, so outside is past the Dirichlet edge
                let _ = outside_grid;
                0.0
            }
        };
        f(&read)
    }
}

fn strides<const D: usize>(ext: [usize; D]) -> [usize; D] {
    let mut s = [1usize; D];
    for d in (0..D.saturating_sub(1)).rev() {
        s[d] = s[d + 1] * ext[d + 1];
    }
    s
}

/// Every local index of a box of extents `ext`, row-major, with its local multi-index.
fn for_each_local<const D: usize>(ext: [usize; D], mut f: impl FnMut(usize, [usize; D])) {
    let n: usize = ext.iter().product();
    let st = strides(ext);
    for k in 0..n {
        let i: [usize; D] = std::array::from_fn(|d| (k / st[d]) % ext[d]);
        f(k, i);
    }
}

impl<const D: usize> DistOperator for GridLevel<D> {
    fn global_len(&self) -> u64 {
        self.lay.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.lay.local_range()
    }
}

impl<const D: usize> Level<f64> for GridLevel<D> {
    type Error = Infallible;
    fn apply(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        self.op.apply(x, y)
    }
    fn smooth(
        &mut self,
        b: &[f64],
        x: &mut [f64],
        sweeps: u32,
        pre: bool,
    ) -> Result<(), Infallible> {
        let lo = self.lay.local_box().lo;
        let ext = self.lay.extent();
        for _ in 0..sweeps {
            match self.smoother {
                Smoother::Jacobi { omega } => {
                    self.op.apply(x, &mut self.tmp)?;
                    for i in 0..x.len() {
                        x[i] += omega * self.dinv[i] * (b[i] - self.tmp[i]);
                    }
                }
                Smoother::RedBlack => {
                    let order = if pre { [true, false] } else { [false, true] };
                    for red in order {
                        self.op.apply(x, &mut self.tmp)?;
                        let (dinv, tmp) = (&self.dinv, &self.tmp);
                        for_each_local(ext, |k, i| {
                            let g: [u64; D] = std::array::from_fn(|d| lo[d] + i[d] as u64);
                            if colour(g) == red {
                                x[k] += dinv[k] * (b[k] - tmp[k]);
                            }
                        });
                    }
                }
            }
        }
        Ok(())
    }
    fn restrict(&mut self, r: &[f64], rc: &mut [f64]) -> Result<(), Infallible> {
        let Some(cl) = &self.coarse else {
            return Ok(());
        };
        let (flo, clo, cext) = (self.lay.local_box().lo, cl.local_box().lo, cl.extent());
        let halo = self.halos.as_mut().map(|h| &mut h.0);
        Self::with_reader(&self.lay, halo, r, |read| {
            for_each_local(cext, |k, i| {
                // the fine point 2 I + 1 of coarse I, in fine local coordinates
                let c: [isize; D] = std::array::from_fn(|d| {
                    (2 * (clo[d] + i[d] as u64) + 1) as isize - flo[d] as isize
                });
                let mut acc = 0.0;
                for o in 0..3usize.pow(D as u32) {
                    let mut w = 1.0;
                    let mut j = c;
                    let mut t = o;
                    for jd in j.iter_mut() {
                        let od = (t % 3) as isize - 1;
                        t /= 3;
                        *jd += od;
                        w *= if od == 0 { 0.5 } else { 0.25 };
                    }
                    acc += w * read(j);
                }
                rc[k] = acc;
            });
        });
        Ok(())
    }
    fn prolong_add(&mut self, e: &[f64], x: &mut [f64]) -> Result<(), Infallible> {
        let Some(cl) = &self.coarse else {
            return Ok(());
        };
        let (flo, fext, clo) = (
            self.lay.local_box().lo,
            self.lay.extent(),
            cl.local_box().lo,
        );
        let halo = self.halos.as_mut().and_then(|h| h.1.as_mut());
        Self::with_reader(cl, halo, e, |read| {
            for_each_local(fext, |k, i| {
                // per dimension: an odd fine index 2 I + 1 takes coarse I; an even one 2 I takes (I - 1, I) / 2
                let mut terms: Vec<([isize; D], f64)> = vec![([0; D], 1.0)];
                for d in 0..D {
                    let g = flo[d] + i[d] as u64;
                    let mut next = Vec::with_capacity(terms.len() * 2);
                    for (j, w) in &terms {
                        if g % 2 == 1 {
                            let mut j = *j;
                            j[d] = ((g - 1) / 2) as isize - clo[d] as isize;
                            next.push((j, *w));
                        } else {
                            for c in [g as isize / 2 - 1, g as isize / 2] {
                                let mut j = *j;
                                j[d] = c - clo[d] as isize;
                                next.push((j, 0.5 * w));
                            }
                        }
                    }
                    terms = next;
                }
                x[k] += terms.iter().map(|(j, w)| w * read(*j)).sum::<f64>();
            });
        });
        Ok(())
    }
    fn coarse_len(&self) -> usize {
        self.coarse.as_ref().map_or(0, GridLayout::local_len)
    }
    fn properties(&self) -> OpProps {
        self.props
    }
}

/// The levels of a serial hierarchy on `grid`, finest first: `build(grid, layout)` makes each level's operator.
pub fn serial_hierarchy<const D: usize>(
    grid: &Grid<D>,
    opts: &GmgOpts,
    mut build: impl FnMut(&Grid<D>, &GridLayout<D>) -> Result<LevelOp, PdeLocalError>,
) -> Result<Hierarchy<f64, Infallible>, PdeLocalError> {
    let mut grids = vec![(grid.clone(), BoxDecomp::new([1; D]))];
    while grids.len() < opts.max_levels.max(1) {
        let Some(next) = coarsen(&grids[grids.len() - 1].0, &grids[grids.len() - 1].1) else {
            break;
        };
        grids.push(next);
    }
    let lays = grids
        .iter()
        .map(|(g, dec)| GridLayout::new(g, dec, 0))
        .collect::<Result<Vec<_>, _>>()?;
    let mut levels: Vec<Box<dyn Level<f64, Error = Infallible>>> = Vec::new();
    for (l, ((g, _), lay)) in grids.iter().zip(&lays).enumerate() {
        let op = build(g, lay)?;
        levels.push(Box::new(GridLevel::new(
            op,
            lay.clone(),
            lays.get(l + 1).cloned(),
            opts,
        )?));
    }
    Hierarchy::new(levels).map_err(|_| PdeLocalError::Invalid("multigrid: inconsistent levels"))
}

/// **Collective**: the levels of a distributed hierarchy on `grid` under `decomp` (the finest), with the transfer
/// halos: `build(grid, decomp)` makes each level's operator (collectively, e.g. a `StencilOperator::new` of the
/// rediscretized stencil). Local errors are agreed over the team.
#[cfg(feature = "lamellar")]
pub fn hierarchy<const D: usize>(
    team: &std::sync::Arc<lamellar::LamellarTeam>,
    grid: &Grid<D>,
    decomp: &BoxDecomp<D>,
    opts: &GmgOpts,
    build: impl FnMut(&Grid<D>, &BoxDecomp<D>) -> Result<LevelOp, PdeError<Infallible>>,
) -> Result<Hierarchy<f64, Infallible>, PdeError<Infallible>> {
    let mut comm = lamellar_solvers::comm::TeamComm::new(team).map_err(PdeError::Comm)?;
    let levels = grid_levels(team, grid, decomp, opts, build)?
        .into_iter()
        .map(|l| Box::new(l) as Box<dyn Level<f64, Error = Infallible>>)
        .collect();
    lamellar_solvers::error::agree_result(
        &mut comm,
        Hierarchy::new(levels).map_err(|_| {
            PdeError::<Infallible>::from(PdeLocalError::Invalid("multigrid: inconsistent levels"))
        }),
    )
}

/// **Collective**: the levels of [`hierarchy`], finest first, before they are boxed into a [`Hierarchy`] (so a
/// caller can wrap them, e.g. to time each level, and pass them to [`Hierarchy::new`]).
#[cfg(feature = "lamellar")]
pub fn grid_levels<const D: usize>(
    team: &std::sync::Arc<lamellar::LamellarTeam>,
    grid: &Grid<D>,
    decomp: &BoxDecomp<D>,
    opts: &GmgOpts,
    mut build: impl FnMut(&Grid<D>, &BoxDecomp<D>) -> Result<LevelOp, PdeError<Infallible>>,
) -> Result<Vec<GridLevel<D>>, PdeError<Infallible>> {
    let me = team
        .team_pe_id()
        .map_err(|_| PdeError::Dist(lamellar_solvers::dist::DistError::NotInTeam))?;
    let mut comm = lamellar_solvers::comm::TeamComm::new(team).map_err(PdeError::Comm)?;
    let mut grids = vec![(grid.clone(), decomp.clone())];
    while grids.len() < opts.max_levels.max(1) {
        let Some(next) = coarsen(&grids[grids.len() - 1].0, &grids[grids.len() - 1].1) else {
            break;
        };
        grids.push(next);
    }
    let lays = lamellar_solvers::error::agree_result(
        &mut comm,
        grids
            .iter()
            .map(|(g, dec)| GridLayout::new(g, dec, me))
            .collect::<Result<Vec<_>, _>>()
            .map_err(PdeError::<Infallible>::from),
    )?;
    let mut levels = Vec::new();
    for (l, ((g, dec), lay)) in grids.iter().zip(&lays).enumerate() {
        let op = build(g, dec)?;
        let coarse = lays.get(l + 1).cloned();
        let mut lev = lamellar_solvers::error::agree_result(
            &mut comm,
            GridLevel::new(op, lay.clone(), coarse.clone(), opts)
                .map_err(PdeError::<Infallible>::from),
        )?;
        // the transfer halos (collective, in the same order on every PE; a local error is agreed)
        let fine =
            GridHalo::new(team, lay, 1, Reach::All, 1, opts.halo.clone()).map_err(PdeError::Dist);
        let fine = lamellar_solvers::error::agree_result(&mut comm, fine)?;
        let ch = match &coarse {
            Some(cl) => {
                let h = GridHalo::new(team, cl, 1, Reach::All, 1, opts.halo.clone())
                    .map_err(PdeError::Dist);
                Some(lamellar_solvers::error::agree_result(&mut comm, h)?)
            }
            None => None,
        };
        lev.halos = Some((fine, ch));
        levels.push(lev);
    }
    Ok(levels)
}
