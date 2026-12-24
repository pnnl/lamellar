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
//!   Chebyshev ([`Chebyshev`], an option): the Chebyshev polynomial of degree `k` in `D^{-1} A` on
//!   `[lower λ, upper λ]` (`k` operator applications per sweep, no colouring, a symmetric smoother), with `λ` an
//!   estimate of the largest eigenvalue of `D^{-1} A` made once per level at setup: a few Lanczos steps on
//!   `D^{-1/2} A D^{-1/2}`, which needs a Hermitian level operator with a positive diagonal (otherwise the hierarchy
//!   is refused), or power iteration on `D^{-1} A` when the caller asserts a real positive spectrum
//!   ([`ChebyshevBound::Power`]).
//! - **Coarsest level**: coarsening stops when a dimension cannot be halved, a coarse box would be empty, or
//!   [`GmgOpts::max_levels`] is reached; the coarsest level is smoothed [`MgOpts::coarse_sweeps`] times, or solved
//!   directly (dense LU, [`GmgOpts::coarse_direct`]) when it is on one PE and small enough.
//! - **Agglomeration** ([`GmgOpts::agglomerate`], on by default; [`agglomerated_levels`] and
//!   [`agglomerated_hierarchy`], whose `build` closure is given the team of each level; [`hierarchy`] and
//!   [`grid_levels`] never agglomerate): when the next coarse
//!   level would leave fewer than [`Agglomeration::min_local`] points on the largest box, or a coarse box would be
//!   empty, the coarse levels move onto the first `k` PEs (a sub-team, `k` the largest of `P/2, P/4, ...` that keeps
//!   [`Agglomeration::target_local`] points per PE, or one PE) with an inter-layout transfer
//!   (`redist::Redistribute`: each fine PE packs the coarse values it computed, the owning coarse PE pulls them;
//!   publish-pull with the two-slot rule). On the sub-team the hierarchy coarsens on as before and agglomerates
//!   again; on one PE it coarsens serially to the end and the coarsest grid is solved directly
//!   ([`GmgOpts::coarse_direct`]). PEs outside a sub-team hold idle levels ([`AggLevel::Idle`]): every level call is
//!   a no-op on them, and they rejoin at the prolongation of the last level they own. The transfers copy values, so
//!   the result is bitwise that of the serial hierarchy with the same levels (every PE count gives the same levels).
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
#[cfg(feature = "lamellar")]
use crate::grid::IndexBox;
use crate::grid::{Boundary, BoxDecomp, Centring, Grid, GridLayout};
#[cfg(feature = "lamellar")]
use crate::halo::{GridHalo, GridHaloOpts};
#[cfg(feature = "lamellar")]
use crate::redist::Redistribute;
#[cfg(feature = "lamellar")]
use crate::stencil::Reach;
use lamellar_solvers::comm::{Comm, CommError};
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
    /// a Chebyshev polynomial in `D^{-1} A` ([`Chebyshev`]); its eigenvalue bound is estimated at setup
    Chebyshev(Chebyshev),
}

/// The Chebyshev smoother ([`Smoother::Chebyshev`]): per sweep, the degree-`degree` Chebyshev iteration for
/// `D^{-1} A x = D^{-1} b` on the interval `[lower λ, upper λ]`, where `λ` estimates the largest eigenvalue of
/// `D^{-1} A` on the level (one estimate per level, at setup, collective over the level's PEs). The defaults
/// (degree 2, `[0.1 λ, 1.1 λ]`, 10 Lanczos steps) cost two operator applications per sweep, as a red-black sweep.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct Chebyshev {
    /// the polynomial degree, `>= 1` (operator applications per sweep); default 2
    pub degree: u32,
    /// the lower end of the interval as a fraction of the bound, in `(0, upper)`; default 0.1 (0.3 contracts less
    /// on Poisson and on the 9-point Monge-Ampère Jacobian)
    pub lower: f64,
    /// the upper end as a multiple of the bound, `> lower`; default 1.1 (a margin over the estimate)
    pub upper: f64,
    /// the Lanczos (or power) steps of the estimate, `>= 1`; default 10
    pub steps: u32,
    /// how the bound is estimated; default [`ChebyshevBound::Lanczos`]
    pub bound: ChebyshevBound,
}

/// How the Chebyshev smoother estimates the largest eigenvalue of `D^{-1} A` ([`Chebyshev::bound`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ChebyshevBound {
    /// Lanczos with full reorthogonalization on `D^{-1/2} A D^{-1/2}`, the largest Ritz value (default). Needs a
    /// level operator that declares itself Hermitian, with a positive diagonal; other levels are refused
    /// (`Invalid`), since the Chebyshev interval is then not justified.
    #[default]
    Lanczos,
    /// Power iteration on `D^{-1} A`, the last growth factor. The caller asserts that `D^{-1} A` has a real
    /// positive spectrum whose largest eigenvalue is the dominant one (for example `A = C S` with `C` a positive
    /// diagonal and `S` Hermitian positive definite, as for a non-divergence operator `a(x) Δ`); nothing checks
    /// it. Power iteration converges slowly, so its estimate is low; [`Chebyshev::upper`] is the margin.
    ///
    /// This is the caller-asserted real-spectrum bound for non-Hermitian levels, kept for operators such as the
    /// 9-point Monge-Ampère Jacobian (`a(x) : D²`, not symmetric), where it gave the fewest GMRES iterations (11
    /// against 13 for red-black and 15 for damped Jacobi at `n = 1023`, 32 PEs) but no shorter solve, since that
    /// hierarchy is rebuilt every Newton step and the estimate with it. If the assertion is wrong (complex or
    /// negative eigenvalues of `D^{-1} A`), the smoother can diverge; nothing detects it.
    Power,
}

impl Default for Chebyshev {
    fn default() -> Self {
        Self {
            degree: 2,
            lower: 0.1,
            upper: 1.1,
            steps: 10,
            bound: ChebyshevBound::Lanczos,
        }
    }
}

impl Chebyshev {
    /// Set [`Self::degree`].
    #[must_use]
    pub fn with_degree(mut self, v: u32) -> Self {
        self.degree = v;
        self
    }
    /// Set [`Self::lower`] and [`Self::upper`].
    #[must_use]
    pub fn with_interval(mut self, lower: f64, upper: f64) -> Self {
        self.lower = lower;
        self.upper = upper;
        self
    }
    /// Set [`Self::steps`].
    #[must_use]
    pub fn with_steps(mut self, v: u32) -> Self {
        self.steps = v;
        self
    }
    /// Set [`Self::bound`].
    #[must_use]
    pub fn with_bound(mut self, v: ChebyshevBound) -> Self {
        self.bound = v;
        self
    }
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
    /// coarse-level agglomeration ([`agglomerated_levels`], [`agglomerated_hierarchy`]; [`hierarchy`] ignores it);
    /// default `Some(Agglomeration::default())` (on). `None` with `coarse_direct = 0` is the hierarchy of the first
    /// preview (the opt-out; it reproduces its results bitwise).
    pub agglomerate: Option<Agglomeration>,
    /// solve the coarsest level directly (dense LU with partial pivoting, factored once at setup) when it lies on
    /// one PE and has at most this many points; default 512 (0: smoothed `coarse_sweeps` times)
    pub coarse_direct: usize,
}

/// When and where coarse levels are agglomerated ([`GmgOpts::agglomerate`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Agglomeration {
    /// agglomerate before a coarse level whose largest box would have fewer points than this (default `8^3`)
    pub min_local: usize,
    /// the points per PE the agglomerated level keeps at least (the sub-team size), default `8^3`; below it one PE
    /// (a larger target puts the agglomerated level on fewer PEs, where it can cost more than the fine level)
    pub target_local: usize,
}

impl Default for Agglomeration {
    fn default() -> Self {
        Self {
            min_local: 512,
            target_local: 512,
        }
    }
}

impl Agglomeration {
    /// Set [`Self::min_local`].
    #[must_use]
    pub fn with_min_local(mut self, v: usize) -> Self {
        self.min_local = v;
        self
    }
    /// Set [`Self::target_local`].
    #[must_use]
    pub fn with_target_local(mut self, v: usize) -> Self {
        self.target_local = v;
        self
    }
}

impl Default for GmgOpts {
    fn default() -> Self {
        Self {
            smoother: Smoother::Jacobi { omega: 0.8 },
            max_levels: 20,
            spd: false,
            #[cfg(feature = "lamellar")]
            halo: GridHaloOpts::default(),
            agglomerate: Some(Agglomeration::default()),
            coarse_direct: 512,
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
    /// Set [`Self::agglomerate`].
    #[must_use]
    pub fn with_agglomerate(mut self, v: Option<Agglomeration>) -> Self {
        self.agglomerate = v;
        self
    }
    /// Set [`Self::coarse_direct`].
    #[must_use]
    pub fn with_coarse_direct(mut self, v: usize) -> Self {
        self.coarse_direct = v;
        self
    }
}

/// The next coarser grid and decomposition, if `grid` can be coarsened: vertex-centred, Dirichlet in every
/// dimension, an odd number of points `n >= 3`, and every coarse box nonempty. Local (the same on every PE).
pub fn coarsen<const D: usize>(
    grid: &Grid<D>,
    decomp: &BoxDecomp<D>,
) -> Option<(Grid<D>, BoxDecomp<D>)> {
    let g = coarsen_grid(grid)?;
    let dec = coarsen_decomp(grid, decomp)?;
    Some((g, dec))
}

/// The next coarser grid alone (vertex-centred, Dirichlet, odd `n >= 3` in every dimension).
fn coarsen_grid<const D: usize>(grid: &Grid<D>) -> Option<Grid<D>> {
    if grid.centring != Centring::Vertex
        || (0..D).any(|d| {
            grid.bc[d] != Boundary::Dirichlet || grid.n[d] < 3 || grid.n[d].is_multiple_of(2)
        })
    {
        return None;
    }
    let n: [u64; D] = std::array::from_fn(|d| (grid.n[d] - 1) / 2);
    Grid::new(n, grid.lo, grid.hi, grid.bc).ok()
}

/// The coarse decomposition that follows `decomp` on `grid`, if every coarse box is nonempty.
fn coarsen_decomp<const D: usize>(grid: &Grid<D>, decomp: &BoxDecomp<D>) -> Option<BoxDecomp<D>> {
    let fine = decomp.splits_on(grid);
    // coarse point i is owned by the owner of fine point 2 i + 1: the slab boundary s becomes floor(s / 2)
    let splits: [Vec<u64>; D] = std::array::from_fn(|d| fine[d].iter().map(|s| s / 2).collect());
    if splits.iter().any(|s| s.windows(2).any(|w| w[0] >= w[1])) {
        return None;
    }
    Some(BoxDecomp::from_splits(splits))
}

/// The largest box of `decomp` on `grid`, in points.
#[cfg(feature = "lamellar")]
fn max_local<const D: usize>(grid: &Grid<D>, decomp: &BoxDecomp<D>) -> usize {
    decomp
        .splits_on(grid)
        .iter()
        .map(|s| {
            s.windows(2)
                .map(|w| (w[1] - w[0]) as usize)
                .max()
                .unwrap_or(0)
        })
        .product()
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
    direct: Option<DenseLu>,
    /// the Chebyshev estimate `λ` and the interval's centre and half-width (set by `chebyshev_setup`)
    cheb: Option<(f64, f64, f64)>,
    /// the Chebyshev direction
    cheb_d: Vec<f64>,
    #[cfg(feature = "lamellar")]
    agg: Option<AggXfer<D>>,
}

/// The inter-layout transfer of the last level a team owns before an agglomeration (feature `lamellar`).
#[cfg(feature = "lamellar")]
struct AggXfer<const D: usize> {
    /// the coarse points this PE computes in the restriction (those whose fine point `2 i + 1` it owns)
    cb: IndexBox<D>,
    /// the coarse points this PE's prolongation reads (its fine box's interpolation stencil, clipped to the grid)
    nb: IndexBox<D>,
    /// the coarse grid's points per dimension
    cn: [u64; D],
    down: Redistribute<D>,
    up: Redistribute<D>,
    ctmp: Vec<f64>,
    etmp: Vec<f64>,
    dst_len: usize,
}

/// A dense LU factorization with partial pivoting (the direct coarsest solve).
#[derive(Debug)]
struct DenseLu {
    n: usize,
    lu: Vec<f64>,
    piv: Vec<usize>,
}

impl DenseLu {
    /// Factor the matrix of `op` (`n` local points, one PE), formed column by column from `op` applied to the unit
    /// vectors. Deterministic: the pivot is the first largest magnitude.
    fn new(op: &mut LevelOp, n: usize) -> Result<Self, PdeLocalError> {
        let mut a = vec![0.0; n * n];
        let (mut e, mut col) = (vec![0.0; n], vec![0.0; n]);
        for j in 0..n {
            e[j] = 1.0;
            let Ok(()) = op.apply(&e, &mut col);
            e[j] = 0.0;
            for i in 0..n {
                a[i * n + j] = col[i];
            }
        }
        let mut piv = vec![0usize; n];
        for k in 0..n {
            let mut p = k;
            for i in k + 1..n {
                if a[i * n + k].abs() > a[p * n + k].abs() {
                    p = i;
                }
            }
            piv[k] = p;
            if a[p * n + k] == 0.0 || !a[p * n + k].is_finite() {
                return Err(PdeLocalError::Invalid(
                    "multigrid: the coarsest operator is singular",
                ));
            }
            if p != k {
                for j in 0..n {
                    a.swap(k * n + j, p * n + j);
                }
            }
            let d = a[k * n + k];
            for i in k + 1..n {
                let l = a[i * n + k] / d;
                a[i * n + k] = l;
                if l != 0.0 {
                    for j in k + 1..n {
                        a[i * n + j] -= l * a[k * n + j];
                    }
                }
            }
        }
        Ok(Self { n, lu: a, piv })
    }

    /// `x = A^{-1} b`.
    fn solve(&self, b: &[f64], x: &mut [f64]) {
        let n = self.n;
        x.copy_from_slice(b);
        for (k, &p) in self.piv.iter().enumerate() {
            x.swap(k, p);
        }
        for i in 0..n {
            let mut s = x[i];
            for j in 0..i {
                s -= self.lu[i * n + j] * x[j];
            }
            x[i] = s;
        }
        for i in (0..n).rev() {
            let mut s = x[i];
            for j in i + 1..n {
                s -= self.lu[i * n + j] * x[j];
            }
            x[i] = s / self.lu[i * n + i];
        }
    }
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

/// Abort on a broken invariant of the hierarchy (as `crate::error::fatal`, also without the `lamellar` feature).
fn broken(what: &str) -> ! {
    eprintln!("lamellar-pde: fatal: {what}");
    std::process::abort()
}

/// The error of the serial all-reduce (it cannot fail).
fn serial_comm_error(_: CommError) -> PdeLocalError {
    PdeLocalError::Invalid("multigrid: the serial all-reduce failed")
}

/// The local dot product (summed in index order).
fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

/// The largest eigenvalue of the symmetric tridiagonal matrix with diagonal `alpha` and off-diagonal `beta`
/// (`beta.len() + 1 == alpha.len()`, or fewer: the leading block), by Sturm bisection on its Gershgorin interval.
fn tridiag_max(alpha: &[f64], beta: &[f64]) -> f64 {
    let m = alpha.len();
    if m == 0 {
        return 0.0;
    }
    let off = |i: usize| -> f64 {
        if i < beta.len() && i + 1 < m {
            beta[i].abs()
        } else {
            0.0
        }
    };
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for (i, a) in alpha.iter().enumerate() {
        let r = off(i) + if i > 0 { off(i - 1) } else { 0.0 };
        lo = lo.min(a - r);
        hi = hi.max(a + r);
    }
    // the number of eigenvalues below x (the negative pivots of T - x I)
    let below = |x: f64| -> usize {
        let (mut c, mut d) = (0usize, 1.0f64);
        for (i, a) in alpha.iter().enumerate() {
            let b2 = if i > 0 { off(i - 1).powi(2) } else { 0.0 };
            d = a - x - if i > 0 { b2 / d } else { 0.0 };
            if d == 0.0 {
                d = -f64::EPSILON * (x.abs() + 1.0);
            }
            if d < 0.0 {
                c += 1;
            }
        }
        c
    };
    for _ in 0..200 {
        let mid = 0.5 * (lo + hi);
        if mid <= lo || mid >= hi {
            break;
        }
        if below(mid) == m {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

/// The red-black update of one colour on the box `lo + [0, ext)`: `x += D^{-1} (b - tmp)` at the points whose
/// global coordinates have an even sum (`red`) or an odd one, row by row along the last (contiguous) axis, every
/// other point from the row's first point of that colour (the same arithmetic per point as a pointwise test).
fn rb_update<const D: usize>(
    lo: [u64; D],
    ext: [usize; D],
    red: bool,
    x: &mut [f64],
    b: &[f64],
    dinv: &[f64],
    tmp: &[f64],
) {
    if D == 0 {
        // one point, coordinate sum 0 (red)
        if red && !x.is_empty() {
            x[0] += dinv[0] * (b[0] - tmp[0]);
        }
        return;
    }
    let row = ext[D - 1];
    let mut rows = ext;
    rows[D - 1] = 1;
    for_each_local(rows, |r, i| {
        let mut s = lo[D - 1];
        for d in 0..D - 1 {
            s += lo[d] + i[d] as u64;
        }
        let k0 = r * row;
        let mut k = k0 + usize::from(s.is_multiple_of(2) != red);
        while k < k0 + row {
            x[k] += dinv[k] * (b[k] - tmp[k]);
            k += 2;
        }
    });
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
        if let Smoother::Chebyshev(c) = smoother {
            if !(c.degree >= 1
                && c.steps >= 1
                && c.lower > 0.0
                && c.upper > c.lower
                && c.upper.is_finite())
            {
                return Err(PdeLocalError::Invalid(
                    "multigrid: Chebyshev needs degree >= 1, steps >= 1 and 0 < lower < upper",
                ));
            }
            if c.bound == ChebyshevBound::Lanczos && !props.hermitian {
                return Err(PdeLocalError::Invalid(
                    "multigrid: the Chebyshev smoother with Lanczos bounds needs Hermitian level operators",
                ));
            }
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
        if let Smoother::Chebyshev(c) = smoother
            && c.bound == ChebyshevBound::Lanczos
            && dinv.iter().any(|d| *d < 0.0)
        {
            return Err(PdeLocalError::Invalid(
                "multigrid: the Chebyshev smoother with Lanczos bounds needs a positive diagonal",
            ));
        }
        let tmp = vec![0.0; lay.local_len()];
        let cheb_d = match smoother {
            Smoother::Chebyshev(_) => vec![0.0; lay.local_len()],
            _ => Vec::new(),
        };
        Ok(Self {
            props,
            op,
            lay,
            coarse,
            dinv,
            smoother,
            tmp,
            halos: None,
            direct: None,
            cheb: None,
            cheb_d,
            #[cfg(feature = "lamellar")]
            agg: None,
        })
    }

    /// **Collective over the level's PEs** (`comm` is over them, in their order): estimate the Chebyshev bound of
    /// this level (a no-op for the other smoothers and a directly solved level). The reductions give the same bits
    /// on every PE, so every PE takes the same interval (and a non-positive estimate is an error on every PE).
    /// `ce` maps a communication error.
    fn chebyshev_setup<E: From<PdeLocalError>>(
        &mut self,
        comm: &mut dyn Comm,
        ce: impl Fn(CommError) -> E,
    ) -> Result<(), E> {
        let Smoother::Chebyshev(c) = self.smoother else {
            return Ok(());
        };
        if self.direct.is_some() {
            return Ok(());
        }
        let steps = c.steps as usize;
        let lam = match c.bound {
            ChebyshevBound::Lanczos => self.lanczos_max(comm, steps),
            ChebyshevBound::Power => self.power_max(comm, steps),
        }
        .map_err(ce)?;
        if !(lam.is_finite() && lam > 0.0) {
            return Err(E::from(PdeLocalError::Invalid(
                "multigrid: a non-positive or non-finite Chebyshev eigenvalue estimate",
            )));
        }
        let (a, b) = (c.lower * lam, c.upper * lam);
        self.cheb = Some((lam, 0.5 * (b + a), 0.5 * (b - a)));
        Ok(())
    }

    /// The Chebyshev estimate of the largest eigenvalue of `D^{-1} A` on this level, if the smoother is Chebyshev
    /// and the level is not solved directly.
    pub fn chebyshev_estimate(&self) -> Option<f64> {
        self.cheb.map(|c| c.0)
    }

    /// The start vector of the estimates: a hash of the global row-major index, in `[-1, 1)` (independent of the
    /// decomposition).
    fn start_vector(&self) -> Vec<f64> {
        let n = self.lay.grid().n;
        let lo = self.lay.local_box().lo;
        let mut v = vec![0.0; self.lay.local_len()];
        for_each_local(self.lay.extent(), |k, i| {
            let mut gidx = 0u64;
            for d in 0..D {
                gidx = gidx * n[d] + lo[d] + i[d] as u64;
            }
            let mut z = gidx.wrapping_add(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            v[k] = (z >> 11) as f64 * (2.0 / (1u64 << 53) as f64) - 1.0;
        });
        v
    }

    /// The largest Ritz value of `steps` Lanczos steps (full reorthogonalization, twice) on `D^{-1/2} A D^{-1/2}`.
    fn lanczos_max(&mut self, comm: &mut dyn Comm, steps: usize) -> Result<f64, CommError> {
        let s: Vec<f64> = self.dinv.iter().map(|d| d.sqrt()).collect();
        let mut q = self.start_vector();
        let mut nn = [dot(&q, &q)];
        comm.allreduce_sum(&mut nn)?;
        if nn[0] <= 0.0 {
            return Ok(0.0);
        }
        let r = 1.0 / nn[0].sqrt();
        q.iter_mut().for_each(|x| *x *= r);
        let mut basis = vec![q];
        let (mut alpha, mut beta) = (Vec::new(), Vec::new());
        let n = s.len();
        let (mut u, mut w) = (vec![0.0; n], vec![0.0; n]);
        for j in 0..steps {
            for i in 0..n {
                u[i] = s[i] * basis[j][i];
            }
            let Ok(()) = self.op.apply(&u, &mut w);
            w.iter_mut().zip(&s).for_each(|(w, s)| *w *= s);
            let mut aj = 0.0;
            for _ in 0..2 {
                let mut c: Vec<f64> = basis.iter().map(|v| dot(v, &w)).collect();
                comm.allreduce_sum(&mut c)?;
                aj += c[j];
                for (v, ci) in basis.iter().zip(&c) {
                    w.iter_mut().zip(v).for_each(|(w, v)| *w -= ci * v);
                }
            }
            alpha.push(aj);
            let mut bb = [dot(&w, &w)];
            comm.allreduce_sum(&mut bb)?;
            let b = bb[0].max(0.0).sqrt();
            if j + 1 == steps
                || b.partial_cmp(&(1e-12 * aj.abs())) != Some(std::cmp::Ordering::Greater)
            {
                break;
            }
            beta.push(b);
            basis.push(w.iter().map(|x| x / b).collect());
        }
        Ok(tridiag_max(&alpha, &beta))
    }

    /// The growth factor `|D^{-1} A q|` of the last of `steps` power steps from the normalized start vector.
    fn power_max(&mut self, comm: &mut dyn Comm, steps: usize) -> Result<f64, CommError> {
        let mut q = self.start_vector();
        let mut nn = [dot(&q, &q)];
        comm.allreduce_sum(&mut nn)?;
        if nn[0] <= 0.0 {
            return Ok(0.0);
        }
        let mut lam = nn[0].sqrt();
        let mut w = vec![0.0; q.len()];
        for _ in 0..steps {
            let r = 1.0 / lam;
            q.iter_mut().for_each(|x| *x *= r);
            let Ok(()) = self.op.apply(&q, &mut w);
            w.iter_mut().zip(&self.dinv).for_each(|(w, d)| *w *= d);
            let mut ww = [dot(&w, &w)];
            comm.allreduce_sum(&mut ww)?;
            lam = ww[0].sqrt();
            if !(lam > 0.0 && lam.is_finite()) {
                return Ok(lam);
            }
            std::mem::swap(&mut q, &mut w);
        }
        Ok(lam)
    }

    /// Solve this level directly (it must be on one PE, and the coarsest).
    fn set_direct(&mut self) -> Result<(), PdeLocalError> {
        if self.lay.np() != 1 {
            return Err(PdeLocalError::Invalid(
                "multigrid: a direct coarsest solve needs the level on one PE",
            ));
        }
        self.direct = Some(DenseLu::new(&mut self.op, self.lay.local_len())?);
        Ok(())
    }

    /// Whether this level is solved directly ([`GmgOpts::coarse_direct`]).
    pub fn is_direct(&self) -> bool {
        self.direct.is_some()
    }

    /// The counters of the agglomeration transfers (the restriction's and the prolongation's), if this is the last
    /// level of its team before an agglomeration.
    #[cfg(feature = "lamellar")]
    pub fn agglomerate_stats(&self) -> Option<(&crate::halo::HaloStats, &crate::halo::HaloStats)> {
        self.agg.as_ref().map(|a| (a.down.stats(), a.up.stats()))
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
    // the multi-index is stepped like an odometer (no division per point)
    let mut i = [0usize; D];
    for k in 0..n {
        f(k, i);
        let mut d = D;
        while d > 0 {
            d -= 1;
            i[d] += 1;
            if i[d] < ext[d] {
                break;
            }
            i[d] = 0;
        }
    }
}

/// Full weighting onto the coarse box `clo + [0, cext)` from the fine data read by `read` (fine local coordinates
/// relative to `flo`).
fn restrict_box<const D: usize>(
    flo: [u64; D],
    clo: [u64; D],
    cext: [usize; D],
    read: &dyn Fn([isize; D]) -> f64,
    rc: &mut [f64],
) {
    for_each_local(cext, |k, i| {
        // the fine point 2 I + 1 of coarse I, in fine local coordinates
        let c: [isize; D] =
            std::array::from_fn(|d| (2 * (clo[d] + i[d] as u64) + 1) as isize - flo[d] as isize);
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
}

/// `x += P e` on the fine box `flo + [0, fext)`, reading `e` with `read` (coarse coordinates relative to `clo`).
fn prolong_box<const D: usize>(
    flo: [u64; D],
    fext: [usize; D],
    clo: [u64; D],
    read: &dyn Fn([isize; D]) -> f64,
    x: &mut [f64],
) {
    if D <= 3 {
        prolong_box_small(flo, fext, clo, read, x);
        return;
    }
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
}

/// [`prolong_box`] for `D <= 3`: the at most 8 terms of a fine point in a stack buffer, expanded in place in the
/// order (and with the weights) of the general path, so the sums are the same bits.
fn prolong_box_small<const D: usize>(
    flo: [u64; D],
    fext: [usize; D],
    clo: [u64; D],
    read: &dyn Fn([isize; D]) -> f64,
    x: &mut [f64],
) {
    for_each_local(fext, |k, i| {
        let mut buf = [([0isize; D], 1.0f64); 8];
        let mut n = 1usize;
        for d in 0..D {
            let g = flo[d] + i[d] as u64;
            if g % 2 == 1 {
                let c = ((g - 1) / 2) as isize - clo[d] as isize;
                for t in &mut buf[..n] {
                    t.0[d] = c;
                }
            } else {
                // term t becomes terms 2t (coarse I - 1) and 2t + 1 (coarse I), each with half its weight; from
                // the last term down, so no term is overwritten before it is read
                let c0 = g as isize / 2 - 1 - clo[d] as isize;
                for t in (0..n).rev() {
                    let (j, w) = buf[t];
                    let (mut j0, mut j1) = (j, j);
                    j0[d] = c0;
                    j1[d] = c0 + 1;
                    buf[2 * t] = (j0, 0.5 * w);
                    buf[2 * t + 1] = (j1, 0.5 * w);
                }
                n *= 2;
            }
        }
        x[k] += buf[..n].iter().map(|(j, w)| w * read(*j)).sum::<f64>();
    });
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
        if let Some(lu) = &self.direct {
            // the coarsest level, solved: x = A^{-1} b
            lu.solve(b, x);
            return Ok(());
        }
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
                        rb_update(lo, ext, red, x, b, &self.dinv, &self.tmp);
                    }
                }
                Smoother::Chebyshev(c) => {
                    let Some((_, theta, delta)) = self.cheb else {
                        broken("multigrid: the Chebyshev bound was not estimated")
                    };
                    let sigma = theta / delta;
                    let mut rho = 1.0 / sigma;
                    self.op.apply(x, &mut self.tmp)?;
                    let d = &mut self.cheb_d;
                    for i in 0..x.len() {
                        d[i] = self.dinv[i] * (b[i] - self.tmp[i]) / theta;
                    }
                    for k in 1..=c.degree {
                        x.iter_mut().zip(d.iter()).for_each(|(x, d)| *x += d);
                        if k == c.degree {
                            break;
                        }
                        self.op.apply(x, &mut self.tmp)?;
                        let rn = 1.0 / (2.0 * sigma - rho);
                        let (c1, c2) = (rn * rho, 2.0 * rn / delta);
                        for i in 0..x.len() {
                            d[i] = c1 * d[i] + c2 * self.dinv[i] * (b[i] - self.tmp[i]);
                        }
                        rho = rn;
                    }
                }
            }
        }
        Ok(())
    }
    fn restrict(&mut self, r: &[f64], rc: &mut [f64]) -> Result<(), Infallible> {
        let flo = self.lay.local_box().lo;
        #[cfg(feature = "lamellar")]
        if let Some(a) = self.agg.as_mut() {
            // compute the coarse points this PE owns in the fine sense, then move them to their coarse owners
            let (clo, cext) = (a.cb.lo, a.cb.extent());
            let halo = self.halos.as_mut().map(|h| &mut h.0);
            let out = &mut a.ctmp;
            Self::with_reader(&self.lay, halo, r, |read| {
                restrict_box(flo, clo, cext, read, out)
            });
            a.down.exchange(&a.ctmp, rc);
            return Ok(());
        }
        let Some(cl) = &self.coarse else {
            return Ok(());
        };
        let (clo, cext) = (cl.local_box().lo, cl.extent());
        let halo = self.halos.as_mut().map(|h| &mut h.0);
        Self::with_reader(&self.lay, halo, r, |read| {
            restrict_box(flo, clo, cext, read, rc)
        });
        Ok(())
    }
    fn prolong_add(&mut self, e: &[f64], x: &mut [f64]) -> Result<(), Infallible> {
        let (flo, fext) = (self.lay.local_box().lo, self.lay.extent());
        #[cfg(feature = "lamellar")]
        if let Some(a) = self.agg.as_mut() {
            // fetch the coarse points this PE's interpolation reads, then interpolate locally
            a.up.exchange(e, &mut a.etmp);
            let (nb, cn, et) = (a.nb, a.cn, &a.etmp);
            let st = strides(nb.extent());
            let ext = nb.extent();
            let read = |j: [isize; D]| -> f64 {
                // j is relative to nb.lo; points past the grid's Dirichlet edge are 0
                if (0..D).any(|d| {
                    let g = nb.lo[d] as isize + j[d];
                    g < 0 || g >= cn[d] as isize
                }) {
                    return 0.0;
                }
                if (0..D).any(|d| j[d] < 0 || j[d] as usize >= ext[d]) {
                    crate::error::fatal("multigrid: a coarse point outside the agglomerated box")
                }
                et[(0..D).map(|d| j[d] as usize * st[d]).sum::<usize>()]
            };
            prolong_box(flo, fext, nb.lo, &read, x);
            return Ok(());
        }
        let Some(cl) = &self.coarse else {
            return Ok(());
        };
        let clo = cl.local_box().lo;
        let halo = self.halos.as_mut().and_then(|h| h.1.as_mut());
        Self::with_reader(cl, halo, e, |read| prolong_box(flo, fext, clo, read, x));
        Ok(())
    }
    fn coarse_len(&self) -> usize {
        #[cfg(feature = "lamellar")]
        if let Some(a) = &self.agg {
            return a.dst_len;
        }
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
    let nl = grids.len();
    for (l, ((g, _), lay)) in grids.iter().zip(&lays).enumerate() {
        let op = build(g, lay)?;
        let mut lev = GridLevel::new(op, lay.clone(), lays.get(l + 1).cloned(), opts)?;
        if l + 1 == nl && lay.local_len() <= opts.coarse_direct {
            lev.set_direct()?;
        }
        lev.chebyshev_setup(&mut lamellar_solvers::comm::SerialComm, serial_comm_error)?;
        levels.push(Box::new(lev));
    }
    Hierarchy::new(levels).map_err(|_| PdeLocalError::Invalid("multigrid: inconsistent levels"))
}

/// **Collective**: the levels of a distributed hierarchy on `grid` under `decomp` (the finest), with the transfer
/// halos: `build(grid, decomp)` makes each level's operator (collectively, e.g. a `StencilOperator::new` of the
/// rediscretized stencil). Local errors are agreed over the team. It does not agglomerate (`build` is not given a
/// team, so it cannot make a sub-team's operator): [`GmgOpts::agglomerate`] is ignored here, and
/// [`agglomerated_hierarchy`] is the agglomerating form. On a one-PE team the coarsest level is solved directly up to
/// [`GmgOpts::coarse_direct`] points, as in [`serial_hierarchy`].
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
        // on a one-PE team the coarsest level is solved directly as in the serial hierarchy (the same test on
        // every PE of the team: its size and the level count are global)
        if coarse.is_none() && lay.np() == 1 && lay.local_len() <= opts.coarse_direct {
            lamellar_solvers::error::agree_result(
                &mut comm,
                lev.set_direct().map_err(PdeError::<Infallible>::from),
            )?;
        }
        // the Chebyshev bound (collective over the team; the smoother is the same on every PE)
        if matches!(opts.smoother, Smoother::Chebyshev(_)) {
            let est = lev.chebyshev_setup(&mut comm, PdeError::Comm);
            lamellar_solvers::error::agree_result(&mut comm, est)?;
        }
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

/// A level of an agglomerated hierarchy ([`agglomerated_levels`]) on one PE: a grid level of the team that owns it,
/// or an idle level on a PE outside that team (no points; every call is a no-op).
#[derive(Debug)]
#[non_exhaustive]
pub enum AggLevel<const D: usize> {
    /// a level this PE takes part in
    Member(Box<GridLevel<D>>),
    /// a level on a sub-team this PE is not in
    Idle {
        /// the level's global length
        global: u64,
        /// the declared properties (those every level of the hierarchy declares, for an HPD cycle)
        props: OpProps,
    },
}

impl<const D: usize> AggLevel<D> {
    /// The grid level, if this PE takes part in it.
    pub fn member(&self) -> Option<&GridLevel<D>> {
        match self {
            AggLevel::Member(l) => Some(l.as_ref()),
            AggLevel::Idle { .. } => None,
        }
    }
}

impl<const D: usize> DistOperator for AggLevel<D> {
    fn global_len(&self) -> u64 {
        match self {
            AggLevel::Member(l) => l.global_len(),
            AggLevel::Idle { global, .. } => *global,
        }
    }
    fn local_range(&self) -> Range<u64> {
        match self {
            AggLevel::Member(l) => l.local_range(),
            AggLevel::Idle { global, .. } => *global..*global,
        }
    }
}

impl<const D: usize> Level<f64> for AggLevel<D> {
    type Error = Infallible;
    fn apply(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        match self {
            AggLevel::Member(l) => l.apply(x, y),
            AggLevel::Idle { .. } => Ok(()),
        }
    }
    fn smooth(
        &mut self,
        b: &[f64],
        x: &mut [f64],
        sweeps: u32,
        pre: bool,
    ) -> Result<(), Infallible> {
        match self {
            AggLevel::Member(l) => l.smooth(b, x, sweeps, pre),
            AggLevel::Idle { .. } => Ok(()),
        }
    }
    fn restrict(&mut self, r: &[f64], rc: &mut [f64]) -> Result<(), Infallible> {
        match self {
            AggLevel::Member(l) => l.restrict(r, rc),
            AggLevel::Idle { .. } => Ok(()),
        }
    }
    fn prolong_add(&mut self, e: &[f64], x: &mut [f64]) -> Result<(), Infallible> {
        match self {
            AggLevel::Member(l) => l.prolong_add(e, x),
            AggLevel::Idle { .. } => Ok(()),
        }
    }
    fn coarse_len(&self) -> usize {
        match self {
            AggLevel::Member(l) => l.coarse_len(),
            AggLevel::Idle { .. } => 0,
        }
    }
    fn properties(&self) -> OpProps {
        match self {
            AggLevel::Member(l) => l.properties(),
            AggLevel::Idle { props, .. } => *props,
        }
    }
}

/// The agreements (over the whole team) each level of [`agglomerated_levels`] makes on every PE.
#[cfg(feature = "lamellar")]
const AGREES: usize = 5;

/// One counted agreement of a local result over the team.
#[cfg(feature = "lamellar")]
fn ag<T>(
    comm: &mut lamellar_solvers::comm::TeamComm,
    agreed: &mut usize,
    r: Result<T, PdeError<Infallible>>,
) -> Result<T, PdeError<Infallible>> {
    *agreed += 1;
    lamellar_solvers::error::agree_result(comm, r)
}

/// The remaining agreements of a level (successes), up to [`AGREES`].
#[cfg(feature = "lamellar")]
fn pad(
    comm: &mut lamellar_solvers::comm::TeamComm,
    agreed: &mut usize,
) -> Result<(), PdeError<Infallible>> {
    while *agreed < AGREES {
        ag(comm, agreed, Ok(()))?;
    }
    Ok(())
}

/// The plan of one level of an agglomerated hierarchy.
#[cfg(feature = "lamellar")]
struct PlanLevel<const D: usize> {
    g: Grid<D>,
    dec: BoxDecomp<D>,
    stage: usize,
}

/// The coarse points the owner of fine box `[flo, fhi)` computes in the restriction (fine point `2 i + 1` in the
/// box), and those its prolongation reads (clipped to `[0, cn)`), per dimension.
#[cfg(feature = "lamellar")]
fn owner_and_needed<const D: usize>(f: &IndexBox<D>, cn: [u64; D]) -> (IndexBox<D>, IndexBox<D>) {
    let cb = IndexBox {
        lo: std::array::from_fn(|d| f.lo[d] / 2),
        hi: std::array::from_fn(|d| f.hi[d] / 2),
    };
    let nb = IndexBox {
        lo: std::array::from_fn(|d| f.lo[d].div_ceil(2).saturating_sub(1).min(cn[d])),
        hi: std::array::from_fn(|d| f.hi[d].div_ceil(2).min(cn[d])),
    };
    (cb, nb)
}

/// **Collective** over `team`: the levels of a distributed hierarchy with coarse-level agglomeration
/// ([`GmgOpts::agglomerate`]; module documentation), finest first. `build(team, grid, decomp)` makes each level's
/// operator: collectively over `Some(team)` (the team or a sub-team that owns the level; it is called on that
/// team's PEs only), or serially for `None` (a level on one PE). Without [`GmgOpts::agglomerate`] the levels are
/// those of [`grid_levels`]. The sub-teams are the first `k` PEs of `team`; they and their arrays live in the
/// levels, so the levels must be dropped before the world. Local errors are agreed over `team`.
#[cfg(feature = "lamellar")]
pub fn agglomerated_levels<const D: usize>(
    team: &std::sync::Arc<lamellar::LamellarTeam>,
    grid: &Grid<D>,
    decomp: &BoxDecomp<D>,
    opts: &GmgOpts,
    mut build: impl FnMut(
        Option<&std::sync::Arc<lamellar::LamellarTeam>>,
        &Grid<D>,
        &BoxDecomp<D>,
    ) -> Result<LevelOp, PdeError<Infallible>>,
) -> Result<Vec<AggLevel<D>>, PdeError<Infallible>> {
    agg_core(team, grid, decomp, opts, None, &mut |lb: &LevelBuild<
        '_,
        D,
    >| {
        build(lb.team, lb.grid, lb.decomp)
    })
}

/// What the `build` closure of [`agglomerated_levels_injected`] is given for a level (on the PEs that take part in
/// it).
#[cfg(feature = "lamellar")]
#[derive(Debug)]
#[non_exhaustive]
pub struct LevelBuild<'a, const D: usize> {
    /// the level, 0 the finest
    pub level: usize,
    /// the team that owns the level (`None`: one PE, serial)
    pub team: Option<&'a std::sync::Arc<lamellar::LamellarTeam>>,
    /// the level's grid
    pub grid: &'a Grid<D>,
    /// the level's decomposition over its team (`[1; D]` on one PE)
    pub decomp: &'a BoxDecomp<D>,
    /// this PE's layout of the level (rank 0 on one PE)
    pub layout: &'a GridLayout<D>,
    /// the fine field at the fine images of this PE's points of the level, `width` values per point in the
    /// layout's order (level 0: the field itself)
    pub injected: &'a [f64],
}

/// **Collective** over `team`: [`agglomerated_levels`] for operators made from a fine-level field (for example the
/// coefficients of a linearization). `fine` holds `width` values per point of this PE's block of `grid` under
/// `decomp`. For every level the field is injected: coarse point `I` of a level of `n_c` points (per dimension) takes
/// the values of fine point `r (I + 1) - 1`, `r = (n + 1) / (n_c + 1)` (the image the first preview's 9-point
/// Monge-Ampère hierarchy reads), moved to the PE that owns `I`, also on a sub-team or one PE (publish-pull, every
/// PE of `team` takes part; values are copied, so the operators are the same bits on every PE count). Then
/// `build` makes the level's operator from a [`LevelBuild`], collectively over its team or serially.
#[cfg(feature = "lamellar")]
pub fn agglomerated_levels_injected<const D: usize>(
    team: &std::sync::Arc<lamellar::LamellarTeam>,
    grid: &Grid<D>,
    decomp: &BoxDecomp<D>,
    opts: &GmgOpts,
    fine: &[f64],
    width: usize,
    mut build: impl FnMut(&LevelBuild<'_, D>) -> Result<LevelOp, PdeError<Infallible>>,
) -> Result<Vec<AggLevel<D>>, PdeError<Infallible>> {
    agg_core(team, grid, decomp, opts, Some((fine, width)), &mut build)
}

/// **Collective**: [`agglomerated_levels_injected`] as a [`Hierarchy`].
#[cfg(feature = "lamellar")]
pub fn agglomerated_hierarchy_injected<const D: usize>(
    team: &std::sync::Arc<lamellar::LamellarTeam>,
    grid: &Grid<D>,
    decomp: &BoxDecomp<D>,
    opts: &GmgOpts,
    fine: &[f64],
    width: usize,
    build: impl FnMut(&LevelBuild<'_, D>) -> Result<LevelOp, PdeError<Infallible>>,
) -> Result<Hierarchy<f64, Infallible>, PdeError<Infallible>> {
    let mut comm = lamellar_solvers::comm::TeamComm::new(team).map_err(PdeError::Comm)?;
    let levels = agglomerated_levels_injected(team, grid, decomp, opts, fine, width, build)?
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

/// **Collective** over `team` (its root layout `root`, rank `me`): the injection of `fine` (`width` values per
/// point) onto the level `g` under `dec`, owned by the first `k` PEs of `team` (all of them for `k = P`); this PE's
/// values, `width` per point of its box (none outside the first `k`).
#[cfg(feature = "lamellar")]
fn inject_level<const D: usize>(
    team: &std::sync::Arc<lamellar::LamellarTeam>,
    (root, me): (&GridLayout<D>, usize),
    fine: &[f64],
    width: usize,
    g: &Grid<D>,
    dec: &BoxDecomp<D>,
    k: usize,
) -> Result<Vec<f64>, PdeError<Infallible>> {
    let np = team.num_pes();
    let (nf, nc) = (root.grid().n, g.n);
    let r: [u64; D] = std::array::from_fn(|d| (nf[d] + 1) / (nc[d] + 1));
    // the coarse points whose image r (I + 1) - 1 lies in the fine box [lo, hi): [lo / r, hi / r), clipped
    let img = |b: IndexBox<D>| IndexBox {
        lo: std::array::from_fn(|d| (b.lo[d] / r[d]).min(nc[d])),
        hi: std::array::from_fn(|d| (b.hi[d] / r[d]).min(nc[d])),
    };
    let src: Vec<IndexBox<D>> = (0..np).map(|q| img(root.box_of(q))).collect();
    let lay0 = GridLayout::new(g, dec, 0)?;
    let empty = IndexBox {
        lo: [0; D],
        hi: [0; D],
    };
    let dst: Vec<IndexBox<D>> = (0..np)
        .map(|q| if q < k { lay0.box_of(q) } else { empty })
        .collect();
    let mut red = Redistribute::new(team, &src, &dst).map_err(PdeError::Dist)?;
    let (sb, db) = (src[me], dst[me]);
    let fb = root.local_box();
    let fst = strides(fb.extent());
    let mut out = vec![0.0; width * db.len()];
    let (mut x, mut y) = (vec![0.0; sb.len()], vec![0.0; db.len()]);
    for c in 0..width {
        for_each_local(sb.extent(), |t, i| {
            let mut fk = 0usize;
            for d in 0..D {
                let fi = r[d] * (sb.lo[d] + i[d] as u64 + 1) - 1;
                fk += (fi - fb.lo[d]) as usize * fst[d];
            }
            x[t] = fine[width * fk + c];
        });
        red.exchange(&x, &mut y);
        for (t, v) in y.iter().enumerate() {
            out[width * t + c] = *v;
        }
    }
    Ok(out)
}

/// The core of [`agglomerated_levels`] and [`agglomerated_levels_injected`].
#[cfg(feature = "lamellar")]
fn agg_core<const D: usize>(
    team: &std::sync::Arc<lamellar::LamellarTeam>,
    grid: &Grid<D>,
    decomp: &BoxDecomp<D>,
    opts: &GmgOpts,
    inject: Option<(&[f64], usize)>,
    build: &mut dyn FnMut(&LevelBuild<'_, D>) -> Result<LevelOp, PdeError<Infallible>>,
) -> Result<Vec<AggLevel<D>>, PdeError<Infallible>> {
    use lamellar_solvers::error::agree_result;
    let me = team
        .team_pe_id()
        .map_err(|_| PdeError::Dist(lamellar_solvers::dist::DistError::NotInTeam))?;
    let mut comm = lamellar_solvers::comm::TeamComm::new(team).map_err(PdeError::Comm)?;
    let root = agree_result(
        &mut comm,
        GridLayout::new(grid, decomp, me).map_err(PdeError::<Infallible>::from),
    )?;
    let np = team.num_pes();
    let Some(agg) = opts.agglomerate else {
        // every PE builds every level, in order: the injection inside `build` is collective
        let mut l = 0usize;
        return Ok(grid_levels(team, grid, decomp, opts, |g, d| {
            let lay = GridLayout::new(g, d, me)?;
            let store;
            let injected: &[f64] = match inject {
                Some((f, _)) if l == 0 => f,
                Some((f, w)) => {
                    store =
                        agree_result(&mut comm, inject_level(team, (&root, me), f, w, g, d, np))?;
                    &store
                }
                None => &[],
            };
            let lb = LevelBuild {
                level: l,
                team: Some(team),
                grid: g,
                decomp: d,
                layout: &lay,
                injected,
            };
            l += 1;
            build(&lb)
        })?
        .into_iter()
        .map(|l| AggLevel::Member(Box::new(l)))
        .collect());
    };
    // the plan: the same on every PE (it depends only on the arguments)
    let mut stages = vec![team.num_pes()];
    let mut plan = vec![PlanLevel {
        g: grid.clone(),
        dec: decomp.clone(),
        stage: 0,
    }];
    while plan.len() < opts.max_levels.max(1) {
        let last = &plan[plan.len() - 1];
        let Some(ng) = coarsen_grid(&last.g) else {
            break;
        };
        let (s, np) = (last.stage, stages[last.stage]);
        if np == 1 {
            plan.push(PlanLevel {
                g: ng,
                dec: BoxDecomp::new([1; D]),
                stage: s,
            });
            continue;
        }
        if let Some(c) = coarsen_decomp(&last.g, &last.dec)
            && max_local(&ng, &c) >= agg.min_local
        {
            plan.push(PlanLevel {
                g: ng,
                dec: c,
                stage: s,
            });
            continue;
        }
        // agglomerate: the largest of np/2, np/4, ... that keeps target_local points per PE, else one PE
        let mut k = np / 2;
        while k > 1 && ng.len() < (k * agg.target_local.max(1)) as u64 {
            k /= 2;
        }
        let dec = match k {
            0 | 1 => None,
            _ => BoxDecomp::balanced(&ng, k, 1)
                .ok()
                .filter(|d| max_local(&ng, d) > 0),
        };
        let (k, dec) = match dec {
            Some(d) => (k, d),
            None => (1, BoxDecomp::new([1; D])),
        };
        stages.push(k);
        plan.push(PlanLevel {
            g: ng,
            dec,
            stage: stages.len() - 1,
        });
    }
    // the teams of the stages (collective over `team`, in order): None for one PE or a non-member
    let mut teams: Vec<Option<std::sync::Arc<lamellar::LamellarTeam>>> = vec![Some(team.clone())];
    let cheb = matches!(opts.smoother, Smoother::Chebyshev(_));
    // per stage, the communicator of the Chebyshev estimates on a multi-PE sub-team (stage 0 uses `comm`)
    let mut stage_comms: Vec<Option<lamellar_solvers::comm::TeamComm>> = vec![None];
    for &k in &stages[1..] {
        if k == 1 {
            teams.push(None);
            stage_comms.push(None);
            continue;
        }
        let sub = lamellar::LamellarTeam::create_subteam_from_arch(
            team.clone(),
            lamellar::StridedArch::new(0, 1, k),
        );
        let member = sub.filter(|t| t.team_pe_id().is_ok());
        let ok = (me < k) == member.is_some();
        // the Chebyshev estimates' communicator of the stage (collective over its members)
        let sc = match (&member, cheb) {
            (Some(t), true) => {
                Some(lamellar_solvers::comm::TeamComm::new(t).map_err(PdeError::Comm))
            }
            _ => None,
        };
        let sc = sc.transpose();
        agree_result(
            &mut comm,
            match (ok, sc) {
                (false, _) => Err(PdeError::<Infallible>::from(PdeLocalError::Invalid(
                    "multigrid: sub-team membership differs from the plan",
                ))),
                (true, Err(e)) => Err(e),
                (true, Ok(c)) => {
                    stage_comms.push(c);
                    Ok(())
                }
            },
        )?;
        teams.push(member);
    }
    let props = OpProps::GENERAL
        .with_real(true)
        .with_hermitian(opts.spd)
        .with_positive_definite(opts.spd);
    let nl = plan.len();
    let mut levels = Vec::new();
    for l in 0..nl {
        let p = &plan[l];
        let k = stages[p.stage];
        // the injected field (collective over `team`: every PE, every level after the finest)
        let store;
        let injected: &[f64] = match inject {
            Some((f, _)) if l == 0 => f,
            Some((f, w)) => {
                store = agree_result(
                    &mut comm,
                    inject_level(team, (&root, me), f, w, &p.g, &p.dec, k),
                )?;
                &store
            }
            None => &[],
        };
        // every PE makes AGREES agreements per level (over `team`), whatever its part in the level
        let mut agreed = 0usize;
        if me >= k {
            pad(&mut comm, &mut agreed)?;
            levels.push(AggLevel::Idle {
                global: p.g.len(),
                props,
            });
            continue;
        }
        let serial = k == 1;
        let st = if serial {
            None
        } else {
            teams[p.stage].as_ref()
        };
        let rank = if serial { 0 } else { me };
        let next = plan.get(l + 1);
        let boundary = next.is_some_and(|n| n.stage != p.stage);
        let res = (|| -> Result<GridLevel<D>, PdeError<Infallible>> {
            let lay = GridLayout::new(&p.g, &p.dec, rank)?;
            let op = build(&LevelBuild {
                level: l,
                team: st,
                grid: &p.g,
                decomp: &p.dec,
                layout: &lay,
                injected,
            })?;
            let coarse = match next {
                Some(n) if !boundary => Some(GridLayout::new(&n.g, &n.dec, rank)?),
                _ => None,
            };
            let mut lev = GridLevel::new(op, lay, coarse, opts)?;
            if l + 1 == nl && serial && lev.lay.local_len() <= opts.coarse_direct {
                lev.set_direct()?;
            }
            if serial {
                lev.chebyshev_setup(&mut lamellar_solvers::comm::SerialComm, serial_comm_error)?;
            }
            Ok(lev)
        })();
        let mut lev = ag(&mut comm, &mut agreed, res)?;
        if let Some(t) = st {
            // members of a multi-PE team: the Chebyshev bound (over the level's team), the transfer halos and, at
            // a boundary, the agglomeration transfer (collective over the level's team, in the same order on its
            // PEs; errors agreed over `team`)
            let est = if !cheb {
                Ok(())
            } else if p.stage == 0 {
                lev.chebyshev_setup(&mut comm, PdeError::Comm)
            } else {
                match stage_comms[p.stage].as_mut() {
                    Some(c) => lev.chebyshev_setup(c, PdeError::Comm),
                    None => {
                        crate::error::fatal("multigrid: a sub-team member without its communicator")
                    }
                }
            };
            let fine = GridHalo::new(t, &lev.lay, 1, Reach::All, 1, opts.halo.clone())
                .map_err(PdeError::Dist)
                .and_then(|f| est.map(|()| f));
            let fine = ag(&mut comm, &mut agreed, fine)?;
            let ch = match &lev.coarse {
                Some(cl) => {
                    let h = GridHalo::new(t, cl, 1, Reach::All, 1, opts.halo.clone())
                        .map_err(PdeError::Dist);
                    Some(ag(&mut comm, &mut agreed, h)?)
                }
                None => {
                    ag(&mut comm, &mut agreed, Ok::<(), PdeError<Infallible>>(()))?;
                    None
                }
            };
            lev.halos = Some((fine, ch));
            let x = match next {
                Some(n) if boundary => {
                    let kn = stages[n.stage];
                    let cn = n.g.n;
                    let nlay = GridLayout::new(&n.g, &n.dec, 0)?;
                    let empty = IndexBox {
                        lo: [0; D],
                        hi: [0; D],
                    };
                    let (cbs, nbs): (Vec<_>, Vec<_>) = (0..k)
                        .map(|r| owner_and_needed(&lev.lay.box_of(r), cn))
                        .unzip();
                    let dst: Vec<IndexBox<D>> = (0..k)
                        .map(|r| if r < kn { nlay.box_of(r) } else { empty })
                        .collect();
                    let down = Redistribute::new(t, &cbs, &dst).map_err(PdeError::Dist);
                    let down = ag(&mut comm, &mut agreed, down)?;
                    let up = Redistribute::new(t, &dst, &nbs).map_err(PdeError::Dist);
                    let up = ag(&mut comm, &mut agreed, up)?;
                    let (cb, nb) = (cbs[me], nbs[me]);
                    Some(AggXfer {
                        cb,
                        nb,
                        cn,
                        down,
                        up,
                        ctmp: vec![0.0; cb.len()],
                        etmp: vec![0.0; nb.len()],
                        dst_len: dst[me].len(),
                    })
                }
                _ => None,
            };
            lev.agg = x;
        }
        // a one-PE level has no halos (the serial transfers)
        pad(&mut comm, &mut agreed)?;
        levels.push(AggLevel::Member(Box::new(lev)));
    }
    Ok(levels)
}

/// **Collective**: [`agglomerated_levels`] as a [`Hierarchy`].
#[cfg(feature = "lamellar")]
pub fn agglomerated_hierarchy<const D: usize>(
    team: &std::sync::Arc<lamellar::LamellarTeam>,
    grid: &Grid<D>,
    decomp: &BoxDecomp<D>,
    opts: &GmgOpts,
    build: impl FnMut(
        Option<&std::sync::Arc<lamellar::LamellarTeam>>,
        &Grid<D>,
        &BoxDecomp<D>,
    ) -> Result<LevelOp, PdeError<Infallible>>,
) -> Result<Hierarchy<f64, Infallible>, PdeError<Infallible>> {
    let mut comm = lamellar_solvers::comm::TeamComm::new(team).map_err(PdeError::Comm)?;
    let levels = agglomerated_levels(team, grid, decomp, opts, build)?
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic value per index (no RNG dependency).
    fn val(k: usize, s: u64) -> f64 {
        let h = (k as u64 ^ s)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(17);
        (h >> 11) as f64 / (1u64 << 53) as f64 - 0.5
    }

    /// The pointwise red-black update of the first preview.
    fn rb_ref<const D: usize>(
        lo: [u64; D],
        ext: [usize; D],
        red: bool,
        x: &mut [f64],
        b: &[f64],
        di: &[f64],
        t: &[f64],
    ) {
        let st = strides(ext);
        let n: usize = ext.iter().product();
        for k in 0..n {
            let i: [usize; D] = std::array::from_fn(|d| (k / st[d]) % ext[d]);
            let g: [u64; D] = std::array::from_fn(|d| lo[d] + i[d] as u64);
            if g.iter().sum::<u64>().is_multiple_of(2) == red {
                x[k] += di[k] * (b[k] - t[k]);
            }
        }
    }

    /// The general (per-point `Vec`) prolongation of the first preview.
    fn prolong_ref<const D: usize>(
        flo: [u64; D],
        fext: [usize; D],
        clo: [u64; D],
        read: &dyn Fn([isize; D]) -> f64,
        x: &mut [f64],
    ) {
        let st = strides(fext);
        let n: usize = fext.iter().product();
        for (k, xk) in x.iter_mut().enumerate().take(n) {
            let i: [usize; D] = std::array::from_fn(|d| (k / st[d]) % fext[d]);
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
            *xk += terms.iter().map(|(j, w)| w * read(*j)).sum::<f64>();
        }
    }

    fn check<const D: usize>(lo: [u64; D], ext: [usize; D]) {
        let n: usize = ext.iter().product();
        let (b, di, t): (Vec<f64>, Vec<f64>, Vec<f64>) = (
            (0..n).map(|k| val(k, 1)).collect(),
            (0..n).map(|k| val(k, 2)).collect(),
            (0..n).map(|k| val(k, 3)).collect(),
        );
        for red in [true, false] {
            let mut x0: Vec<f64> = (0..n).map(|k| val(k, 4)).collect();
            let mut x1 = x0.clone();
            rb_ref(lo, ext, red, &mut x0, &b, &di, &t);
            rb_update(lo, ext, red, &mut x1, &b, &di, &t);
            assert!(
                x0.iter().zip(&x1).all(|(a, c)| a.to_bits() == c.to_bits()),
                "rb {lo:?} {ext:?} {red}"
            );
        }
        // prolongation: the coarse box covers lo/2 - 1 .. (lo + ext)/2 + 1 (relative coordinates may be negative)
        let clo: [u64; D] = std::array::from_fn(|d| (lo[d] / 2).saturating_sub(1));
        let read = |j: [isize; D]| -> f64 {
            let mut h = 0usize;
            for (d, v) in j.iter().enumerate() {
                h = h.wrapping_mul(131).wrapping_add((*v + 7) as usize + d);
            }
            val(h, 5)
        };
        let mut x0: Vec<f64> = (0..n).map(|k| val(k, 6)).collect();
        let mut x1 = x0.clone();
        prolong_ref(lo, ext, clo, &read, &mut x0);
        prolong_box(lo, ext, clo, &read, &mut x1);
        assert!(
            x0.iter().zip(&x1).all(|(a, c)| a.to_bits() == c.to_bits()),
            "prolong {lo:?} {ext:?}"
        );
    }

    #[test]
    fn fine_kernels_match_the_pointwise_ones_bitwise() {
        for lo in [0u64, 1, 2, 5] {
            for e in [1usize, 2, 3, 6, 7] {
                check::<1>([lo], [e]);
                check::<2>([lo, lo + 1], [e, e + 1]);
                check::<3>([lo, lo + 3, lo + 2], [e, e + 2, e + 1]);
            }
        }
        check::<3>([0, 0, 0], [0, 4, 4]);
        check::<4>([1, 0, 2, 3], [3, 2, 2, 3]);
    }

    fn cheb_level(op: LevelOp, g: &Grid<2>, c: Chebyshev) -> Result<GridLevel<2>, PdeLocalError> {
        let lay = GridLayout::new(g, &BoxDecomp::new([1; 2]), 0)?;
        GridLevel::new(
            op,
            lay,
            None,
            &GmgOpts::default().with_smoother(Smoother::Chebyshev(c)),
        )
    }

    #[test]
    fn chebyshev_bounds_estimate_the_largest_eigenvalue() {
        use crate::bc::Homogeneous;
        use crate::stencil::{Laplacian, StencilOperator};
        use lamellar_solvers::comm::SerialComm;
        use lamellar_solvers::linear::Shifted;
        let n = 31u64;
        let g = Grid::<2>::cube(n, 0.0, 1.0, Boundary::Dirichlet).unwrap();
        // D^{-1} A of -Δ_h (FD2): 1 - (cos θ_1 + cos θ_2) / 2, the largest 1 + cos(π / (n + 1))
        let exact = 1.0 + (std::f64::consts::PI / (n as f64 + 1.0)).cos();
        for (bound, steps, lo) in [
            (ChebyshevBound::Lanczos, 10, 0.98),
            (ChebyshevBound::Power, 30, 0.8),
        ] {
            let lap = StencilOperator::serial(g.clone(), Laplacian::fd2(&g), Homogeneous).unwrap();
            let op: LevelOp = Box::new(Shifted::new(lap, -1.0, 0.0));
            let c = Chebyshev::default().with_bound(bound).with_steps(steps);
            let mut lev = cheb_level(op, &g, c).unwrap();
            lev.chebyshev_setup(&mut SerialComm, serial_comm_error)
                .unwrap();
            let e = lev.chebyshev_estimate().unwrap();
            assert!(
                e <= exact * (1.0 + 1e-12) && e >= lo * exact,
                "{bound:?}: estimate {e}, largest {exact}"
            );
        }
    }

    #[test]
    fn chebyshev_with_lanczos_bounds_refuses_a_general_operator() {
        use crate::bc::Homogeneous;
        use crate::stencil::{StencilOperator, Taps};
        let g = Grid::<2>::cube(15, 0.0, 1.0, Boundary::Dirichlet).unwrap();
        let taps = || {
            Taps::new(vec![
                ([0, 0], 4.0),
                ([1, 0], -1.0),
                ([-1, 0], -1.5),
                ([0, 1], -1.0),
                ([0, -1], -0.5),
            ])
        };
        let op: LevelOp =
            Box::new(StencilOperator::serial(g.clone(), taps(), Homogeneous).unwrap());
        assert!(cheb_level(op, &g, Chebyshev::default()).is_err());
        let op: LevelOp =
            Box::new(StencilOperator::serial(g.clone(), taps(), Homogeneous).unwrap());
        let c = Chebyshev::default().with_bound(ChebyshevBound::Power);
        assert!(cheb_level(op, &g, c).is_ok());
        let op: LevelOp =
            Box::new(StencilOperator::serial(g.clone(), taps(), Homogeneous).unwrap());
        let c = Chebyshev::default().with_interval(1.2, 1.1);
        assert!(cheb_level(op, &g, c.with_bound(ChebyshevBound::Power)).is_err());
    }
}
