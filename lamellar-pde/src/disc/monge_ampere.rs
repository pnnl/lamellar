//! The 2-D Monge-Ampère equation `det D²u = f(x, u, ∇u)` with Dirichlet data, central 9-point scheme
//! ([`MongeAmpere9`]).
//!
//! **Residual.** With `u = u_0 + v` (the optional analytic background `u_0`; Newton solves for `v`) and the central
//! differences `u_xx`, `u_yy`, `u_xy` (the four diagonal neighbours, `1 / (4 h_x h_y)`), `u_x`, `u_y`:
//! `F(v) = f(x, u, ∇u, t) - (u_xx u_yy - u_xy²)` at every unknown. The sign makes the Jacobian a positive
//! (elliptic) operator at a convex iterate, like `-Δ`. Points past the grid's edge (the Dirichlet boundary,
//! corners included) read the data `g(x, t)` of the [`BoundaryData`], with `t` the continuation parameter.
//!
//! **Jacobian.** `J w = -(H_yy w_xx + H_xx w_yy - 2 H_xy w_xy) + ∂f/∂u w + ∂f/∂p · ∇w`, with `H` the Hessian of the
//! linearization point with its eigenvalues projected to `>= eps` ([`project_hessian`], REC-7; default `eps =
//! 1e-8`): at a convex iterate with `λ_min(D²u) >= eps` it is the exact derivative of `F`, and elsewhere the
//! cofactor stays positive definite. It is assembled at each [`NonlinearProblem::linearize`] into a per-point
//! [`Variable`] 9-point stencil in place (no new operator or halo).
//!
//! **Preconditioner.** [`MongeAmpere9::gmg`]: the geometric hierarchy of [`crate::mg`] with the linearization
//! rediscretized on every level: coarse point `i` takes the coefficients (`H`, `∂f/∂u`, `∂f/∂p`) of its fine image
//! `2^l (i + 1) - 1` (injection, local by the aligned coarse boxes) and the coarse spacing.
//!
//! **Initial guess** ([`MongeAmpere9::initial_guess`]): the Poisson solve `Δ_h u = 2 √f(x, 0, 0, t)` with the same
//! Dirichlet data, exact for `u = a |x|² / 2` (`D²u = a I`, `det = a²`, `Δu = 2a`).
//!
//! The scheme is consistent of order 2 and exact on quadratics; it is not monotone (for degenerate or singular data
//! use the wide stencil). Every operation is pointwise or one halo exchange (width 1, corners), so distributed
//! residuals and Jacobians equal the serial ones bitwise.

#![forbid(unsafe_code)]

pub mod wide;

pub use wide::MongeAmpereWide;

use crate::bc::{BoundaryData, FnData, Homogeneous};
use crate::error::{PdeError, PdeLocalError, pde_error};
#[cfg(feature = "lamellar")]
use crate::grid::BoxDecomp;
use crate::grid::field::{for_each_index, strides};
use crate::grid::{Boundary, Centring, Grid, GridLayout};
use crate::mg::{GmgOpts, LevelOp};
use crate::stencil::{Laplacian, StencilOperator, Variable};
use lamellar_solvers::comm::Comm;
use lamellar_solvers::linear::mg::{Hierarchy, MgOpts, Multigrid};
use lamellar_solvers::linear::{DistOperator, LinearOperator, LinearOpts, Shifted, cg};
use lamellar_solvers::nonlinear::{NonlinearProblem, ParamProblem};
use std::convert::Infallible;
use std::ops::Range;

#[cfg(feature = "lamellar")]
type Halo = crate::halo::GridHalo<f64, 2>;
#[cfg(not(feature = "lamellar"))]
#[allow(dead_code)]
#[derive(Debug)]
struct Halo;

/// The right-hand side `f(x, u, p, t)` of `det D²u = f` (`p = ∇u`, `t` the continuation parameter) and its
/// derivatives. The derivatives default to zero (an `f` of `x` and `t` only).
pub trait MaRhs<const D: usize>: Sync {
    /// `f`
    fn f(&self, x: [f64; D], u: f64, p: [f64; D], t: f64) -> f64;
    /// `∂f/∂u` (enters the Jacobian diagonal)
    fn df_du(&self, x: [f64; D], u: f64, p: [f64; D], t: f64) -> f64 {
        let _ = (x, u, p, t);
        0.0
    }
    /// `∂f/∂p` (a first-order term of the Jacobian)
    fn df_dp(&self, x: [f64; D], u: f64, p: [f64; D], t: f64) -> [f64; D] {
        let _ = (x, u, p, t);
        [0.0; D]
    }
}

/// `f = f(x)`.
#[derive(Clone, Copy, Debug)]
pub struct FnRhs<F>(pub F);

impl<const D: usize, F: Fn([f64; D]) -> f64 + Sync> MaRhs<D> for FnRhs<F> {
    fn f(&self, x: [f64; D], _u: f64, _p: [f64; D], _t: f64) -> f64 {
        (self.0)(x)
    }
}

/// The offsets of the 9-point stencil, in the order of the Jacobian weights.
pub const OFFSETS9: [[i8; 2]; 9] = [
    [-1, -1],
    [-1, 0],
    [-1, 1],
    [0, -1],
    [0, 0],
    [0, 1],
    [1, -1],
    [1, 0],
    [1, 1],
];

/// The symmetric 2x2 matrix `[[a, b], [b, c]]` (as `[a, b, c]`) with its eigenvalues raised to at least `eps`
/// (unchanged when both already are).
pub fn project_hessian(h: [f64; 3], eps: f64) -> [f64; 3] {
    let [a, b, c] = h;
    let m = 0.5 * (a + c);
    let r = (0.25 * (a - c) * (a - c) + b * b).sqrt();
    let (l1, l2) = (m + r, m - r);
    if l2 >= eps {
        return h;
    }
    if r == 0.0 {
        let l = m.max(eps);
        return [l, 0.0, l];
    }
    let (p1, p2) = (l1.max(eps), l2.max(eps));
    // H' = p1 P1 + p2 (I - P1), P1 = (H - l2 I) / (l1 - l2)
    let s = 1.0 / (l1 - l2);
    let q = [(a - l2) * s, b * s, (c - l2) * s];
    [
        p2 + (p1 - p2) * q[0],
        (p1 - p2) * q[1],
        p2 + (p1 - p2) * q[2],
    ]
}

/// The linearization coefficients of one point: the projected Hessian `[H_xx, H_xy, H_yy]`, `∂f/∂u`, `∂f/∂p`.
type Coef = [f64; 6];

/// The 9 Jacobian weights (in the order of [`OFFSETS9`]) of `c` at spacings `hx`, `hy`.
fn jac_weights(c: &Coef, hx: f64, hy: f64) -> [f64; 9] {
    let [hxx, hxy, hyy, du, px, py] = *c;
    let (ax, ay, axy) = (1.0 / (hx * hx), 1.0 / (hy * hy), 0.25 / (hx * hy));
    let (gx, gy) = (0.5 * px / hx, 0.5 * py / hy);
    let d = 2.0 * hxy * axy;
    [
        d,
        -hyy * ax - gx,
        -d,
        -hxx * ay - gy,
        du + 2.0 * hyy * ax + 2.0 * hxx * ay,
        -hxx * ay + gy,
        -d,
        -hyy * ax + gx,
        d,
    ]
}

/// The central differences at local point `i` from the reader of `u`: `[u, u_x, u_y, u_xx, u_xy, u_yy]`.
#[inline]
fn diffs(rd: &dyn Fn([isize; 2]) -> f64, i: [isize; 2], hx: f64, hy: f64) -> [f64; 6] {
    let at = |a: isize, b: isize| rd([i[0] + a, i[1] + b]);
    let u = at(0, 0);
    let (e, w, n, s) = (at(1, 0), at(-1, 0), at(0, 1), at(0, -1));
    [
        u,
        (e - w) / (2.0 * hx),
        (n - s) / (2.0 * hy),
        (e - 2.0 * u + w) / (hx * hx),
        (at(1, 1) - at(1, -1) - at(-1, 1) + at(-1, -1)) / (4.0 * hx * hy),
        (n - 2.0 * u + s) / (hy * hy),
    ]
}

/// The analytic background `u_0`.
type Background = Box<dyn Fn([f64; 2]) -> f64 + Send + Sync>;

/// The central 9-point Monge-Ampère problem ([module docs](self)): a [`NonlinearProblem`] for `v` (`u = u_0 + v`)
/// and a [`ParamProblem`] in `t`.
pub struct MongeAmpere9<R, B> {
    lay: GridLayout<2>,
    rhs: R,
    bc: B,
    t: f64,
    eps: f64,
    bg: Option<Background>,
    /// `u_0` at the local points (zeros without a background)
    u0: Vec<f64>,
    /// the coordinates of the local points
    xs: Vec<[f64; 2]>,
    coef: Vec<Coef>,
    jac: StencilOperator<f64, Variable<f64, 2>, Homogeneous, 2>,
    #[cfg_attr(not(feature = "lamellar"), allow(dead_code))]
    halo: Option<Halo>,
    #[cfg(feature = "lamellar")]
    team: Option<std::sync::Arc<lamellar::LamellarTeam>>,
}

impl<R, B> std::fmt::Debug for MongeAmpere9<R, B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MongeAmpere9")
            .field("grid", &self.lay.grid().n)
            .field("pes", &self.lay.decomp().pes)
            .field("t", &self.t)
            .field("eps", &self.eps)
            .finish()
    }
}

fn check_grid(g: &Grid<2>) -> Result<(), PdeLocalError> {
    if g.centring != Centring::Vertex || g.bc.iter().any(|b| *b != Boundary::Dirichlet) {
        return Err(PdeLocalError::Invalid(
            "MongeAmpere9: a vertex-centred grid with Dirichlet data in both dimensions",
        ));
    }
    Ok(())
}

/// The identity Hessian (the coefficients before the first linearization).
const COEF0: Coef = [1.0, 0.0, 1.0, 0.0, 0.0, 0.0];

/// The Jacobian stencil of `coef` (this PE's points of `lay`) on `lay`'s grid.
fn jac_stencil(lay: &GridLayout<2>, mut coef: impl FnMut(usize) -> Coef) -> Variable<f64, 2> {
    let g = lay.grid();
    let (hx, hy) = (g.h(0), g.h(1));
    let b = lay.local_box();
    let ext = b.extent();
    let st = strides(ext);
    let mut var = Variable::new(lay, OFFSETS9.to_vec(), |_, _| 0.0);
    let w = var.weights_mut();
    for_each_index([0; 2], ext, |i| {
        let k = i[0] * st[0] + i[1] * st[1];
        w[k * 9..k * 9 + 9].copy_from_slice(&jac_weights(&coef(k), hx, hy));
    });
    var
}

impl<R: MaRhs<2>, B: BoundaryData<f64, 2>> MongeAmpere9<R, B> {
    fn parts(
        lay: GridLayout<2>,
        rhs: R,
        bc: B,
        jac: StencilOperator<f64, Variable<f64, 2>, Homogeneous, 2>,
    ) -> Self {
        let g = lay.grid().clone();
        let b = lay.local_box();
        let mut xs = Vec::with_capacity(lay.local_len());
        for_each_index([0; 2], b.extent(), |i| {
            xs.push([
                g.coord(0, (b.lo[0] + i[0] as u64) as i64),
                g.coord(1, (b.lo[1] + i[1] as u64) as i64),
            ]);
        });
        let n = lay.local_len();
        Self {
            lay,
            rhs,
            bc,
            t: 0.0,
            eps: 1e-8,
            bg: None,
            u0: vec![0.0; n],
            xs,
            coef: vec![COEF0; n],
            jac,
            halo: None,
            #[cfg(feature = "lamellar")]
            team: None,
        }
    }

    /// The serial problem on `grid` (vertex-centred, Dirichlet in both dimensions).
    pub fn serial(grid: Grid<2>, rhs: R, bc: B) -> Result<Self, PdeLocalError> {
        check_grid(&grid)?;
        let lay = GridLayout::serial(&grid)?;
        let var = jac_stencil(&lay, |_| COEF0);
        let jac = StencilOperator::serial(grid, var, Homogeneous)?;
        Ok(Self::parts(lay, rhs, bc, jac))
    }

    /// **Collective**: the distributed problem on `decomp` (local errors agreed over the team).
    #[cfg(feature = "lamellar")]
    pub fn new(
        team: &std::sync::Arc<lamellar::LamellarTeam>,
        grid: Grid<2>,
        decomp: BoxDecomp<2>,
        rhs: R,
        bc: B,
        opts: crate::halo::GridHaloOpts,
    ) -> Result<Self, PdeError<Infallible>> {
        use lamellar_solvers::error::agree_result;
        let me = team
            .team_pe_id()
            .map_err(|_| PdeError::Dist(lamellar_solvers::dist::DistError::NotInTeam))?;
        let mut comm = lamellar_solvers::comm::TeamComm::new(team).map_err(PdeError::Comm)?;
        let lay = agree_result(
            &mut comm,
            check_grid(&grid)
                .and_then(|_| GridLayout::new(&grid, &decomp, me))
                .map_err(PdeError::<Infallible>::from),
        )?;
        let var = jac_stencil(&lay, |_| COEF0);
        let jac = StencilOperator::new(team, grid, decomp, var, Homogeneous, opts.clone())?;
        let halo = agree_result(
            &mut comm,
            Halo::new(team, &lay, 1, crate::stencil::Reach::All, 1, opts).map_err(PdeError::Dist),
        )?;
        let mut p = Self::parts(lay, rhs, bc, jac);
        p.halo = Some(halo);
        p.team = Some(team.clone());
        Ok(p)
    }

    /// The Hessian floor of the linearization (default `1e-8`; finite and `>= 0`).
    pub fn with_eps(mut self, eps: f64) -> Result<Self, PdeLocalError> {
        if !(eps.is_finite() && eps >= 0.0) {
            return Err(PdeLocalError::Invalid("MongeAmpere9: eps finite and >= 0"));
        }
        self.eps = eps;
        Ok(self)
    }

    /// The analytic background `u_0` (`u = u_0 + v`; the unknown is `v`).
    #[must_use]
    pub fn with_background(mut self, u0: impl Fn([f64; 2]) -> f64 + Send + Sync + 'static) -> Self {
        self.u0 = self.xs.iter().map(|&x| u0(x)).collect();
        self.bg = Some(Box::new(u0));
        self
    }

    /// The layout.
    pub fn layout(&self) -> &GridLayout<2> {
        &self.lay
    }

    /// The continuation parameter.
    pub fn param(&self) -> f64 {
        self.t
    }

    /// The coordinates of the local points (lexicographic in the box).
    pub fn coords(&self) -> &[[f64; 2]] {
        &self.xs
    }

    /// `u = u_0 + v` at the local points. Local.
    pub fn total(&self, v: &[f64], u: &mut [f64]) {
        for ((u, v), u0) in u.iter_mut().zip(v).zip(&self.u0) {
            *u = u0 + v;
        }
    }

    /// Run `f` with a reader of the total `u = u_0 + v` at local coordinates within one point of the box (the halo
    /// exchange of `v` when distributed; the Dirichlet data past the grid's edge). **Collective.**
    fn with_total<T>(&mut self, v: &[f64], f: impl FnOnce(&dyn Fn([isize; 2]) -> f64) -> T) -> T {
        let lay = &self.lay;
        let b = lay.local_box();
        let ext = b.extent();
        let st = strides(ext);
        let g = lay.grid();
        let n = g.n;
        let (bc, t, bg, u0) = (&self.bc, self.t, &self.bg, &self.u0);
        let inside = move |j: [isize; 2]| (0..2).all(|d| j[d] >= 0 && (j[d] as usize) < ext[d]);
        let gl = move |j: [isize; 2]| -> [i64; 2] {
            [b.lo[0] as i64 + j[0] as i64, b.lo[1] as i64 + j[1] as i64]
        };
        let edge = move |gi: [i64; 2]| (0..2).any(|d| gi[d] < 0 || gi[d] >= n[d] as i64);
        let xof = move |gi: [i64; 2]| [g.coord(0, gi[0]), g.coord(1, gi[1])];
        let bgv = move |x: [f64; 2]| bg.as_ref().map_or(0.0, |f| f(x));
        #[cfg(feature = "lamellar")]
        if let Some(h) = &mut self.halo {
            let mut f = Some(f);
            let r = h.exchange(
                v,
                || None,
                |gh| {
                    let read = |j: [isize; 2]| -> f64 {
                        if inside(j) {
                            let k = j[0] as usize * st[0] + j[1] as usize * st[1];
                            return u0[k] + v[k];
                        }
                        let gi = gl(j);
                        let x = xof(gi);
                        if edge(gi) {
                            bc.value(x, t)
                        } else {
                            bgv(x)
                                + gh.get(j, 0).unwrap_or_else(|| {
                                    crate::error::fatal("MongeAmpere9: a ghost outside the halo")
                                })
                        }
                    };
                    f.take().map(|f| f(&read))
                },
            );
            return match r {
                Ok((_, Some(v))) => v,
                Ok(_) => crate::error::fatal("MongeAmpere9: the exchange did not run"),
                Err(e) => crate::error::fatal(&format!("MongeAmpere9: halo exchange: {e}")),
            };
        }
        let _ = bgv;
        let read = |j: [isize; 2]| -> f64 {
            if inside(j) {
                let k = j[0] as usize * st[0] + j[1] as usize * st[1];
                u0[k] + v[k]
            } else {
                // serial: the box is the grid, so every other point is on the Dirichlet boundary
                bc.value(xof(gl(j)), t)
            }
        };
        let _ = edge;
        f(&read)
    }

    /// **Collective**: a geometric multigrid preconditioner for the Jacobian at the last linearization, the
    /// linearization rediscretized on every level ([module docs](self)). `gmg.spd` is ignored (the Jacobian is not
    /// declared symmetric); use it with GMRES (`mg.hpd = false`).
    pub fn gmg(
        &self,
        gmg: &GmgOpts,
        mg: MgOpts,
    ) -> Result<Multigrid<f64, Infallible>, PdeError<Infallible>> {
        let fine = self.lay.clone();
        let coef = &self.coef;
        let opts = gmg.clone().with_spd(false);
        // the coefficients of the fine image of coarse point gi (global) on a coarse grid of n points
        let lookup = |g: &Grid<2>,
                      lay: &GridLayout<2>|
         -> Result<Variable<f64, 2>, PdeLocalError> {
            let nf = fine.grid().n;
            let r: [u64; 2] = std::array::from_fn(|d| (nf[d] + 1) / (g.n[d] + 1));
            let fb = fine.local_box();
            let fst = strides(fb.extent());
            let mut bad = false;
            let var = jac_stencil(lay, |k| {
                let gi = lay.local_to_grid(k);
                let fi: [u64; 2] = std::array::from_fn(|d| r[d] * (gi[d] + 1) - 1);
                if (0..2).any(|d| fi[d] < fb.lo[d] || fi[d] >= fb.hi[d]) {
                    bad = true;
                    return COEF0;
                }
                coef[(fi[0] - fb.lo[0]) as usize * fst[0] + (fi[1] - fb.lo[1]) as usize * fst[1]]
            });
            if bad {
                return Err(PdeLocalError::Invalid(
                    "MongeAmpere9: a coarse point's fine image on another PE",
                ));
            }
            Ok(var)
        };
        #[cfg(feature = "lamellar")]
        let team = self.team.clone();
        #[cfg(not(feature = "lamellar"))]
        let team: Option<Infallible> = None;
        let h: Hierarchy<f64, Infallible> = match team {
            #[cfg(feature = "lamellar")]
            Some(team) => {
                let me = team.team_pe_id().unwrap_or(0);
                let mut comm =
                    lamellar_solvers::comm::TeamComm::new(&team).map_err(PdeError::Comm)?;
                crate::mg::hierarchy(&team, fine.grid(), fine.decomp(), &opts, |g, dec| {
                    let lay = GridLayout::new(g, dec, me)?;
                    let var = lamellar_solvers::error::agree_result(
                        &mut comm,
                        lookup(g, &lay).map_err(PdeError::from),
                    )?;
                    let op = StencilOperator::new(
                        &team,
                        g.clone(),
                        dec.clone(),
                        var,
                        Homogeneous,
                        opts.halo.clone(),
                    )?;
                    Ok(Box::new(op) as LevelOp)
                })?
            }
            #[cfg(not(feature = "lamellar"))]
            Some(t) => match t {},
            None => serial_gmg(fine.grid(), &opts, &lookup)?,
        };
        Multigrid::new(h, mg).map_err(pde_error)
    }

    /// **Collective**: the initial guess: `v` from the Poisson solve `Δ_h u = 2 √f(x, 0, 0, t)` with the Dirichlet
    /// data (PCG with a geometric multigrid cycle, `lin` its tolerances), minus the background. Returns the PCG
    /// iterations. A negative `f` at a point is an `Invalid` error.
    pub fn initial_guess<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        v: &mut [f64],
        gmg: &GmgOpts,
        lin: &LinearOpts,
    ) -> Result<u64, PdeError<Infallible>> {
        #[cfg(feature = "lamellar")]
        let team = self.team.clone();
        #[cfg(not(feature = "lamellar"))]
        let team: Option<Infallible> = None;
        let src = GuessSource {
            lay: &self.lay,
            rhs: &self.rhs,
            bc: &self.bc,
            t: self.t,
            xs: &self.xs,
            u0: &self.u0,
        };
        poisson_guess(&src, team, comm, v, gmg, lin)
    }
}

/// What the Poisson initial guess reads of a Monge-Ampère problem.
pub(crate) struct GuessSource<'a, R, B> {
    pub(crate) lay: &'a GridLayout<2>,
    pub(crate) rhs: &'a R,
    pub(crate) bc: &'a B,
    pub(crate) t: f64,
    pub(crate) xs: &'a [[f64; 2]],
    pub(crate) u0: &'a [f64],
}

#[cfg(feature = "lamellar")]
pub(crate) type TeamOpt = Option<std::sync::Arc<lamellar::LamellarTeam>>;
#[cfg(not(feature = "lamellar"))]
pub(crate) type TeamOpt = Option<Infallible>;

/// **Collective**: the Poisson initial guess `Δ_h u = 2 √f(x, 0, 0, t)` ([`MongeAmpere9::initial_guess`]).
pub(crate) fn poisson_guess<R: MaRhs<2>, B: BoundaryData<f64, 2>, C: Comm + ?Sized>(
    src: &GuessSource<'_, R, B>,
    team: TeamOpt,
    comm: &mut C,
    v: &mut [f64],
    gmg: &GmgOpts,
    lin: &LinearOpts,
) -> Result<u64, PdeError<Infallible>> {
    let t = src.t;
    let neg = src.xs.iter().any(|&x| src.rhs.f(x, 0.0, [0.0; 2], t) < 0.0);
    let neg = lamellar_solvers::comm::any_failed(comm, neg).map_err(PdeError::Comm)?;
    if neg {
        return Err(PdeLocalError::Invalid("Monge-Ampère: f < 0 in the initial guess").into());
    }
    let g = src.lay.grid().clone();
    let bc = src.bc;
    let data = FnData(move |x: [f64; 2], _t: f64| bc.value(x, t));
    let opts = gmg.clone().with_spd(true);
    let build_lap = |g: &Grid<2>| Laplacian::fd2(g);
    let (mut lap, h) = match team {
        #[cfg(feature = "lamellar")]
        Some(team) => {
            let dec = src.lay.decomp().clone();
            let lap = StencilOperator::new(
                &team,
                g.clone(),
                dec.clone(),
                build_lap(&g),
                data,
                opts.halo.clone(),
            )?;
            let h = crate::mg::hierarchy(&team, &g, &dec, &opts, |g, d| {
                let op = StencilOperator::new(
                    &team,
                    g.clone(),
                    d.clone(),
                    build_lap(g),
                    Homogeneous,
                    opts.halo.clone(),
                )?;
                Ok(Box::new(Shifted::new(op, -1.0, 0.0)) as LevelOp)
            })?;
            (lap, h)
        }
        #[cfg(not(feature = "lamellar"))]
        Some(t) => match t {},
        None => {
            let lap = StencilOperator::serial(g.clone(), build_lap(&g), data)?;
            let h = crate::mg::serial_hierarchy(&g, &opts, |g, _| {
                let op = StencilOperator::serial(g.clone(), build_lap(g), Homogeneous)?;
                Ok(Box::new(Shifted::new(op, -1.0, 0.0)) as LevelOp)
            })?;
            (lap, h)
        }
    };
    let mut m = Multigrid::new(h, MgOpts::default().with_hpd(true)).map_err(pde_error)?;
    // -L w = b_g - 2 sqrt(f)
    let mut b = vec![0.0; v.len()];
    let Ok(()) = lap.affine(t, &mut b);
    for (bi, &x) in b.iter_mut().zip(src.xs) {
        *bi -= 2.0 * src.rhs.f(x, 0.0, [0.0; 2], t).sqrt();
    }
    v.iter_mut().for_each(|x| *x = 0.0);
    let mut a = Shifted::new(lap, -1.0, 0.0);
    let o = cg(&mut a, &mut m, comm, &b, v, lin).map_err(pde_error)?;
    for (v, u0) in v.iter_mut().zip(src.u0) {
        *v -= u0;
    }
    Ok(o.stats.counts.iters)
}

/// The Jacobian stencil of a level from its grid and layout.
type Lookup<'a> = dyn Fn(&Grid<2>, &GridLayout<2>) -> Result<Variable<f64, 2>, PdeLocalError> + 'a;

/// The serial hierarchy of the rediscretized linearization.
fn serial_gmg(
    g: &Grid<2>,
    opts: &GmgOpts,
    lookup: &Lookup<'_>,
) -> Result<Hierarchy<f64, Infallible>, PdeError<Infallible>> {
    Ok(crate::mg::serial_hierarchy(g, opts, |g, lay| {
        let var = lookup(g, lay)?;
        Ok(Box::new(StencilOperator::serial(g.clone(), var, Homogeneous)?) as LevelOp)
    })?)
}

impl<R, B> DistOperator for MongeAmpere9<R, B> {
    fn global_len(&self) -> u64 {
        self.lay.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.lay.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.lay.identity()
    }
}

impl<R: MaRhs<2>, B: BoundaryData<f64, 2>> NonlinearProblem<f64> for MongeAmpere9<R, B> {
    type Error = Infallible;
    /// `f = F(v)`: one halo exchange.
    fn residual(&mut self, v: &[f64], f: &mut [f64]) -> Result<(), Infallible> {
        let g = self.lay.grid();
        let (hx, hy) = (g.h(0), g.h(1));
        let ext = self.lay.local_box().extent();
        let d = self.with_total(v, |rd| {
            let mut out = Vec::with_capacity(ext[0] * ext[1]);
            for_each_index([0; 2], ext, |i| {
                out.push(diffs(rd, [i[0] as isize, i[1] as isize], hx, hy));
            });
            out
        });
        let t = self.t;
        for (k, d) in d.iter().enumerate() {
            f[k] = self.rhs.f(self.xs[k], d[0], [d[1], d[2]], t) - (d[3] * d[5] - d[4] * d[4]);
        }
        Ok(())
    }
    /// Linearize at `v`: one halo exchange; the Jacobian weights are rewritten in place.
    fn linearize(&mut self, v: &[f64]) -> Result<(), Infallible> {
        let g = self.lay.grid();
        let (hx, hy) = (g.h(0), g.h(1));
        let ext = self.lay.local_box().extent();
        let d = self.with_total(v, |rd| {
            let mut out = Vec::with_capacity(ext[0] * ext[1]);
            for_each_index([0; 2], ext, |i| {
                out.push(diffs(rd, [i[0] as isize, i[1] as isize], hx, hy));
            });
            out
        });
        let t = self.t;
        for (k, d) in d.iter().enumerate() {
            let x = self.xs[k];
            let p = [d[1], d[2]];
            let h = project_hessian([d[3], d[4], d[5]], self.eps);
            let dp = self.rhs.df_dp(x, d[0], p, t);
            self.coef[k] = [
                h[0],
                h[1],
                h[2],
                self.rhs.df_du(x, d[0], p, t),
                dp[0],
                dp[1],
            ];
        }
        let w = self.jac.stencil_mut().weights_mut();
        for (k, c) in self.coef.iter().enumerate() {
            w[k * 9..k * 9 + 9].copy_from_slice(&jac_weights(c, hx, hy));
        }
        Ok(())
    }
    /// `y = J x`: one halo exchange.
    fn apply_jacobian(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        self.jac.apply(x, y)
    }
    fn jacobian_diagonal(&self, d: &mut [f64]) -> Option<()> {
        self.jac.diagonal(d)
    }
}

impl<R: MaRhs<2>, B: BoundaryData<f64, 2>> ParamProblem<f64> for MongeAmpere9<R, B> {
    /// Set `t` (local).
    fn set_param(&mut self, t: f64) -> Result<(), Infallible> {
        self.t = t;
        Ok(())
    }
}
