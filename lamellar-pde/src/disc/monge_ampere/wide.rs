//! Oberman's wide-stencil Monge-Ampère scheme ([`MongeAmpereWide`]): monotone, for degenerate and singular data.
//!
//! **Directions.** `V_w`: the primitive lattice vectors `v = (a, b)` with `|a|, |b| <= w` (one of `±v`), paired
//! with their orthogonal `v⊥ = (-b, a)` ([`directions`]: 2 pairs for `w = 1`, 4 for `w = 2`, 8 for `w = 3`). The
//! angular resolution is `dθ ~ 1 / w`.
//!
//! **Operator** (the convexified form of Froese and Oberman, with `δ >= 0`):
//! `MA(u) = min over pairs (v, v⊥) of max(D_vv u, δ) max(D_v⊥v⊥ u, δ) + min(D_vv u, δ) + min(D_v⊥v⊥ u, δ)`, with
//! `D_vv` the second difference along `v` at spacing `h |v|`. Where `x ± v h` leaves the grid, the difference uses
//! the intersection with the boundary (`x + s v h`, `0 < s < 1`) and the Dirichlet data there, with the nonuniform
//! three-point weights (exact on quadratics). The residual is `F = f(x, u, ∇u, t) - MA(u)` (central `∇u`), with
//! the background `u = u_0 + v` as in [`MongeAmpere9`](super::MongeAmpere9).
//!
//! **Jacobian** (semismooth): at the active pair (the first minimizing pair, in the order of [`directions`]) the
//! derivative of the active term, `c_1 D_vv + c_2 D_v⊥v⊥` with `c = max(other, δ)` where a difference exceeds `δ`
//! and `1` elsewhere, so `-J` of the second-order part has a positive diagonal and nonpositive off-diagonals: with
//! `∂f/∂u >= 0` and `∂f/∂p = 0`, `J` is an M-matrix (diagonally dominant). It is a per-point [`Variable`] on the
//! offsets `0, ±v` (rewritten in place at each linearization) and is assembled for
//! [`BlockIlu0`](lamellar_solvers::linear::BlockIlu0) by [`StencilOperator::local_block`].
//!
//! Needs equal spacings in both dimensions (the pairs are orthogonal in physical space).

#![forbid(unsafe_code)]

use super::MaRhs;
use crate::bc::{BoundaryData, Homogeneous};
use crate::error::{PdeError, PdeLocalError};
use crate::grid::field::{for_each_index, strides};
use crate::grid::{Boundary, Centring, Grid, GridLayout};
use crate::stencil::{StencilOperator, Variable};
use lamellar_solvers::linear::{DistOperator, LinearOperator};
use lamellar_solvers::nonlinear::{NonlinearProblem, ParamProblem};
use lamellar_solvers::sparse::CsrMatrix;
use std::convert::Infallible;
use std::ops::Range;

#[cfg(feature = "lamellar")]
type Halo = crate::halo::GridHalo<f64, 2>;
#[cfg(not(feature = "lamellar"))]
#[allow(dead_code)]
#[derive(Debug)]
struct Halo;

fn gcd(a: i32, b: i32) -> i32 {
    if b == 0 { a.abs() } else { gcd(b, a % b) }
}

/// The directions of `V_w` (one of each `±v`, `a > 0` or `a = 0 < b`), ordered by `|v|²` then lexicographically,
/// and the orthogonal pairs as indices into them (each pair once, the first member the earlier direction).
pub fn directions(w: u8) -> (Vec<[i8; 2]>, Vec<(usize, usize)>) {
    let w = w as i32;
    let mut v: Vec<[i32; 2]> = Vec::new();
    for a in 0..=w {
        for b in -w..=w {
            if (a == 0 && b <= 0) || gcd(a, b) != 1 {
                continue;
            }
            v.push([a, b]);
        }
    }
    v.sort_by_key(|d| (d[0] * d[0] + d[1] * d[1], d[0], d[1]));
    let canon = |d: [i32; 2]| {
        if d[0] < 0 || (d[0] == 0 && d[1] < 0) {
            [-d[0], -d[1]]
        } else {
            d
        }
    };
    let mut pairs = Vec::new();
    for (i, d) in v.iter().enumerate() {
        let o = canon([-d[1], d[0]]);
        if let Some(j) = v.iter().position(|e| *e == o)
            && j > i
        {
            pairs.push((i, j));
        }
    }
    (v.iter().map(|d| [d[0] as i8, d[1] as i8]).collect(), pairs)
}

/// A directional second difference at one point: the value, the weights of `u(x)`, `u(x + s₊ v h)` and
/// `u(x - s₋ v h)`, and whether each neighbour is an unknown (a grid point inside the grid).
#[derive(Clone, Copy, Debug)]
struct Dvv {
    val: f64,
    wc: f64,
    wp: f64,
    wm: f64,
    up: bool,
    um: bool,
}

/// The consumer of the differences at one point: `(k, x, u_c, ∇u, D)`.
type DiffSink<'a> = dyn FnMut(usize, [f64; 2], f64, [f64; 2], &[Dvv]) + 'a;

/// The wide-stencil Monge-Ampère problem ([module docs](self)).
pub struct MongeAmpereWide<R, B> {
    lay: GridLayout<2>,
    rhs: R,
    bc: B,
    w: u8,
    t: f64,
    delta: f64,
    bg: Option<Box<dyn Fn([f64; 2]) -> f64 + Send + Sync>>,
    u0: Vec<f64>,
    xs: Vec<[f64; 2]>,
    dirs: Vec<[i8; 2]>,
    pairs: Vec<(usize, usize)>,
    /// the Variable's offsets: `0`, then `+v, -v` for each direction
    offsets: Vec<[i8; 2]>,
    active: Vec<u32>,
    jac: StencilOperator<f64, Variable<f64, 2>, Homogeneous, 2>,
    #[cfg_attr(not(feature = "lamellar"), allow(dead_code))]
    halo: Option<Halo>,
    #[cfg(feature = "lamellar")]
    team: Option<std::sync::Arc<lamellar::LamellarTeam>>,
}

impl<R, B> std::fmt::Debug for MongeAmpereWide<R, B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MongeAmpereWide")
            .field("grid", &self.lay.grid().n)
            .field("pes", &self.lay.decomp().pes)
            .field("w", &self.w)
            .field("delta", &self.delta)
            .finish()
    }
}

fn check(g: &Grid<2>, w: u8) -> Result<(), PdeLocalError> {
    if g.centring != Centring::Vertex || g.bc.iter().any(|b| *b != Boundary::Dirichlet) {
        return Err(PdeLocalError::Invalid(
            "MongeAmpereWide: a vertex-centred grid with Dirichlet data in both dimensions",
        ));
    }
    if ((g.h(0) - g.h(1)) / g.h(0)).abs() > 1e-12 {
        return Err(PdeLocalError::Invalid(
            "MongeAmpereWide: equal spacings in both dimensions",
        ));
    }
    if w == 0 || w > 16 {
        return Err(PdeLocalError::Invalid("MongeAmpereWide: w in 1 ..= 16"));
    }
    Ok(())
}

fn offsets_of(dirs: &[[i8; 2]]) -> Vec<[i8; 2]> {
    let mut o = vec![[0, 0]];
    for d in dirs {
        o.push(*d);
        o.push([-d[0], -d[1]]);
    }
    o
}

impl<R: MaRhs<2>, B: BoundaryData<f64, 2>> MongeAmpereWide<R, B> {
    fn parts(
        lay: GridLayout<2>,
        rhs: R,
        bc: B,
        w: u8,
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
        let (dirs, pairs) = directions(w);
        let offsets = offsets_of(&dirs);
        Self {
            lay,
            rhs,
            bc,
            w,
            t: 0.0,
            delta: 0.0,
            bg: None,
            u0: vec![0.0; n],
            xs,
            dirs,
            pairs,
            offsets,
            active: vec![0; n],
            jac,
            halo: None,
            #[cfg(feature = "lamellar")]
            team: None,
        }
    }

    fn identity_var(lay: &GridLayout<2>, w: u8) -> Variable<f64, 2> {
        let (dirs, _) = directions(w);
        Variable::new(
            lay,
            offsets_of(&dirs),
            |_, t| if t == 0 { 1.0 } else { 0.0 },
        )
    }

    /// The serial problem on `grid` with directions `V_w`.
    pub fn serial(grid: Grid<2>, w: u8, rhs: R, bc: B) -> Result<Self, PdeLocalError> {
        check(&grid, w)?;
        let lay = GridLayout::serial(&grid)?;
        let jac = StencilOperator::serial(grid, Self::identity_var(&lay, w), Homogeneous)?;
        Ok(Self::parts(lay, rhs, bc, w, jac))
    }

    /// **Collective**: the distributed problem on `decomp` (every box at least `w` points wide where split).
    #[cfg(feature = "lamellar")]
    pub fn new(
        team: &std::sync::Arc<lamellar::LamellarTeam>,
        grid: Grid<2>,
        decomp: crate::grid::BoxDecomp<2>,
        w: u8,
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
            check(&grid, w)
                .and_then(|_| GridLayout::new(&grid, &decomp, me))
                .map_err(PdeError::<Infallible>::from),
        )?;
        let jac = StencilOperator::new(
            team,
            grid,
            decomp,
            Self::identity_var(&lay, w),
            Homogeneous,
            opts.clone(),
        )?;
        let halo = agree_result(
            &mut comm,
            Halo::new(team, &lay, w as usize, crate::stencil::Reach::All, 1, opts)
                .map_err(PdeError::Dist),
        )?;
        let mut p = Self::parts(lay, rhs, bc, w, jac);
        p.halo = Some(halo);
        p.team = Some(team.clone());
        Ok(p)
    }

    /// `δ` (default 0; finite and `>= 0`).
    pub fn with_delta(mut self, delta: f64) -> Result<Self, PdeLocalError> {
        if !(delta.is_finite() && delta >= 0.0) {
            return Err(PdeLocalError::Invalid(
                "MongeAmpereWide: delta finite and >= 0",
            ));
        }
        self.delta = delta;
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

    /// The coordinates of the local points.
    pub fn coords(&self) -> &[[f64; 2]] {
        &self.xs
    }

    /// The directions and the orthogonal pairs.
    pub fn pairs(&self) -> (&[[i8; 2]], &[(usize, usize)]) {
        (&self.dirs, &self.pairs)
    }

    /// The active pair of each local point at the last linearization.
    pub fn active(&self) -> &[u32] {
        &self.active
    }

    /// `u = u_0 + v`. Local.
    pub fn total(&self, v: &[f64], u: &mut [f64]) {
        for ((u, v), u0) in u.iter_mut().zip(v).zip(&self.u0) {
            *u = u0 + v;
        }
    }

    /// **Collective**: the Poisson initial guess `Δ_h u = 2 √f(x, 0, 0, t)` minus the background, as
    /// [`MongeAmpere9::initial_guess`](super::MongeAmpere9::initial_guess). Returns the PCG iterations.
    pub fn initial_guess<C: lamellar_solvers::comm::Comm + ?Sized>(
        &self,
        comm: &mut C,
        v: &mut [f64],
        gmg: &crate::mg::GmgOpts,
        lin: &lamellar_solvers::linear::LinearOpts,
    ) -> Result<u64, PdeError<Infallible>> {
        #[cfg(feature = "lamellar")]
        let team = self.team.clone();
        #[cfg(not(feature = "lamellar"))]
        let team: Option<Infallible> = None;
        let src = super::GuessSource {
            lay: &self.lay,
            rhs: &self.rhs,
            bc: &self.bc,
            t: self.t,
            xs: &self.xs,
            u0: &self.u0,
        };
        super::poisson_guess(&src, team, comm, v, gmg, lin)
    }

    /// This PE's block of the Jacobian at the last linearization, for `BlockIlu0`. Local.
    pub fn jacobian_block(&self) -> CsrMatrix<f64> {
        self.jac.local_block()
    }

    /// **Collective**: the discrete convexity of `u = u_0 + v`, as
    /// [`MongeAmpere9::convexity`](super::MongeAmpere9::convexity): the Hessian from the second differences along
    /// `(1, 0)`, `(0, 1)` and `(1, ±1)` (`u_xy = (D_(1,1) - D_(1,-1)) / 2`; these steps always land on nodes, so this
    /// is the 9-point Hessian), one halo exchange and two all-reduces.
    pub fn convexity<C: lamellar_solvers::comm::Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        v: &[f64],
    ) -> Result<super::Convexity, PdeError<Infallible>> {
        let find = |a: [i8; 2]| {
            self.dirs
                .iter()
                .position(|d| *d == a || *d == [-a[0], -a[1]])
        };
        let (Some(ix), Some(iy), Some(id), Some(ia)) =
            (find([1, 0]), find([0, 1]), find([1, 1]), find([1, -1]))
        else {
            return Err(PdeLocalError::Invalid(
                "MongeAmpereWide: the unit and diagonal directions are missing",
            )
            .into());
        };
        let (mut cnt, mut lmin) = (0u64, f64::INFINITY);
        self.with_diffs(v, |_, _, _, _, ds| {
            let b = 0.5 * (ds[id].val - ds[ia].val);
            let (ok, l) = super::hessian_class(ds[ix].val, b, ds[iy].val);
            cnt += u64::from(!ok);
            lmin = lmin.min(l);
        });
        super::convexity_reduce(comm, cnt, lmin, self.lay.global_len())
    }

    /// Every directional difference at every local point: `out(k, i, x, u_c, p, D)` with `D` the differences in
    /// the order of the directions. **Collective** (one halo exchange of width `w`).
    fn with_diffs(
        &mut self,
        v: &[f64],
        mut out: impl FnMut(usize, [f64; 2], f64, [f64; 2], &[Dvv]),
    ) {
        let lay = &self.lay;
        let b = lay.local_box();
        let ext = b.extent();
        let st = strides(ext);
        let g = lay.grid();
        let n = g.n;
        let h = g.h(0);
        let (bc, t, bg, u0, xs, dirs) =
            (&self.bc, self.t, &self.bg, &self.u0, &self.xs, &self.dirs);
        let lo = [b.lo[0] as i64, b.lo[1] as i64];
        let body = |read: &dyn Fn([i64; 2]) -> f64, out: &mut DiffSink<'_>| {
            let mut ds = Vec::with_capacity(dirs.len());
            let mut k = 0usize;
            for_each_index([0; 2], ext, |i| {
                let gi = [lo[0] + i[0] as i64, lo[1] + i[1] as i64];
                let uc = read(gi);
                ds.clear();
                for d in dirs {
                    let dv = [d[0] as i64, d[1] as i64];
                    // the step to the boundary along +v and -v, in units of v h
                    let reach = |sg: i64| -> f64 {
                        let mut t = f64::INFINITY;
                        for e in 0..2 {
                            let c = sg * dv[e];
                            if c > 0 {
                                t = t.min((n[e] as i64 - gi[e]) as f64 / c as f64);
                            } else if c < 0 {
                                t = t.min((gi[e] + 1) as f64 / (-c) as f64);
                            }
                        }
                        t.min(1.0)
                    };
                    let side = |sg: i64, s: f64| -> (f64, bool) {
                        if s >= 1.0 {
                            let j = [gi[0] + sg * dv[0], gi[1] + sg * dv[1]];
                            let unknown = (0..2).all(|e| j[e] >= 0 && j[e] < n[e] as i64);
                            if unknown {
                                (read(j), true)
                            } else {
                                (bc.value([g.coord(0, j[0]), g.coord(1, j[1])], t), false)
                            }
                        } else {
                            let x = [
                                g.coord(0, gi[0]) + sg as f64 * s * dv[0] as f64 * g.h(0),
                                g.coord(1, gi[1]) + sg as f64 * s * dv[1] as f64 * g.h(1),
                            ];
                            (bc.value(x, t), false)
                        }
                    };
                    let (sp, sm) = (reach(1), reach(-1));
                    let (vp, up) = side(1, sp);
                    let (vm, um) = side(-1, sm);
                    let hv2 = h * h * (dv[0] * dv[0] + dv[1] * dv[1]) as f64;
                    let wp = 2.0 / (hv2 * sp * (sp + sm));
                    let wm = 2.0 / (hv2 * sm * (sp + sm));
                    ds.push(Dvv {
                        val: wp * (vp - uc) + wm * (vm - uc),
                        wc: -(wp + wm),
                        wp,
                        wm,
                        up,
                        um,
                    });
                }
                // the central gradient from the unit directions (the first two: (0, 1) and (1, 0))
                let p = [
                    (read2(read, gi, [1, 0], n, bc, t, g) - read2(read, gi, [-1, 0], n, bc, t, g))
                        / (2.0 * h),
                    (read2(read, gi, [0, 1], n, bc, t, g) - read2(read, gi, [0, -1], n, bc, t, g))
                        / (2.0 * h),
                ];
                out(k, xs[k], uc, p, &ds);
                k += 1;
            });
        };
        let inside =
            move |j: [i64; 2]| (0..2).all(|d| j[d] >= lo[d] && j[d] < lo[d] + ext[d] as i64);
        let loc = move |j: [i64; 2]| {
            ((j[0] - lo[0]) as usize) * st[0] + ((j[1] - lo[1]) as usize) * st[1]
        };
        let bgv = |j: [i64; 2]| {
            bg.as_ref()
                .map_or(0.0, |f| f([g.coord(0, j[0]), g.coord(1, j[1])]))
        };
        #[cfg(feature = "lamellar")]
        if let Some(hl) = &mut self.halo {
            let r = hl.exchange(
                v,
                || (),
                |gh| {
                    let read = |j: [i64; 2]| -> f64 {
                        if inside(j) {
                            let k = loc(j);
                            return u0[k] + v[k];
                        }
                        let jl = [(j[0] - lo[0]) as isize, (j[1] - lo[1]) as isize];
                        bgv(j)
                            + gh.get(jl, 0).unwrap_or_else(|| {
                                crate::error::fatal("MongeAmpereWide: a ghost outside the halo")
                            })
                    };
                    body(&read, &mut out);
                },
            );
            if let Err(e) = r {
                crate::error::fatal(&format!("MongeAmpereWide: halo exchange: {e}"));
            }
            return;
        }
        let _ = bgv;
        let read = |j: [i64; 2]| -> f64 {
            let k = loc(j);
            u0[k] + v[k]
        };
        let _ = inside;
        body(&read, &mut out);
    }
}

/// `u` at grid index `gi + o` (a unit offset): the unknown, or the Dirichlet data on the boundary.
#[inline]
fn read2<B: BoundaryData<f64, 2>>(
    read: &dyn Fn([i64; 2]) -> f64,
    gi: [i64; 2],
    o: [i64; 2],
    n: [u64; 2],
    bc: &B,
    t: f64,
    g: &Grid<2>,
) -> f64 {
    let j = [gi[0] + o[0], gi[1] + o[1]];
    if (0..2).all(|e| j[e] >= 0 && j[e] < n[e] as i64) {
        read(j)
    } else {
        bc.value([g.coord(0, j[0]), g.coord(1, j[1])], t)
    }
}

/// The value of a pair's term and its derivatives with respect to the two differences.
#[inline]
fn term(a: f64, b: f64, delta: f64) -> (f64, f64, f64) {
    let v = a.max(delta) * b.max(delta) + a.min(delta) + b.min(delta);
    let ca = if a > delta { b.max(delta) } else { 1.0 };
    let cb = if b > delta { a.max(delta) } else { 1.0 };
    (v, ca, cb)
}

impl<R, B> DistOperator for MongeAmpereWide<R, B> {
    fn global_len(&self) -> u64 {
        self.lay.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.lay.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        let mut e = self.lay.identity();
        e.push(("ma_wide_w".into(), self.w.to_string()));
        e
    }
}

impl<R: MaRhs<2>, B: BoundaryData<f64, 2>> NonlinearProblem<f64> for MongeAmpereWide<R, B> {
    type Error = Infallible;
    /// `f = F(v)`: one halo exchange (width `w`).
    fn residual(&mut self, v: &[f64], f: &mut [f64]) -> Result<(), Infallible> {
        let (t, delta) = (self.t, self.delta);
        let pairs = std::mem::take(&mut self.pairs);
        let mut vals = vec![(0.0, 0.0, [0.0; 2], [0.0; 2]); f.len()];
        self.with_diffs(v, |k, x, uc, p, ds| {
            let ma = pairs
                .iter()
                .map(|&(i, j)| term(ds[i].val, ds[j].val, delta).0)
                .fold(f64::INFINITY, f64::min);
            vals[k] = (ma, uc, p, x);
        });
        self.pairs = pairs;
        for (k, (ma, uc, p, x)) in vals.into_iter().enumerate() {
            f[k] = self.rhs.f(x, uc, p, t) - ma;
        }
        Ok(())
    }
    /// Linearize at `v` (semismooth: the first minimizing pair): one halo exchange; the weights are rewritten in
    /// place.
    fn linearize(&mut self, v: &[f64]) -> Result<(), Infallible> {
        let (t, delta) = (self.t, self.delta);
        let pairs = std::mem::take(&mut self.pairs);
        let nt = self.offsets.len();
        let nl = self.lay.local_len();
        let mut wts = vec![0.0; nl * nt];
        let mut active = vec![0u32; nl];
        let mut pts = vec![(0.0, [0.0; 2], [0.0; 2]); nl];
        self.with_diffs(v, |k, x, uc, p, ds| {
            let mut best = (f64::INFINITY, 0usize, 0.0, 0.0);
            for (q, &(i, j)) in pairs.iter().enumerate() {
                let (val, ca, cb) = term(ds[i].val, ds[j].val, delta);
                if val < best.0 {
                    best = (val, q, ca, cb);
                }
            }
            let (_, q, ca, cb) = best;
            active[k] = q as u32;
            let w = &mut wts[k * nt..(k + 1) * nt];
            for (dir, c) in [(pairs[q].0, ca), (pairs[q].1, cb)] {
                let d = ds[dir];
                w[0] -= c * d.wc;
                if d.up {
                    w[1 + 2 * dir] -= c * d.wp;
                }
                if d.um {
                    w[2 + 2 * dir] -= c * d.wm;
                }
            }
            pts[k] = (uc, p, x);
        });
        self.pairs = pairs;
        // dF/du and the central first-order term (directions 0 and 1 are (0, 1) and (1, 0))
        let h = self.lay.grid().h(0);
        for (k, (uc, p, x)) in pts.into_iter().enumerate() {
            let w = &mut wts[k * nt..(k + 1) * nt];
            w[0] += self.rhs.df_du(x, uc, p, t);
            let dp = self.rhs.df_dp(x, uc, p, t);
            // offsets 1, 2: +(0, 1), -(0, 1); 3, 4: +(1, 0), -(1, 0)
            w[1] += dp[1] / (2.0 * h);
            w[2] -= dp[1] / (2.0 * h);
            w[3] += dp[0] / (2.0 * h);
            w[4] -= dp[0] / (2.0 * h);
        }
        self.active = active;
        self.jac.stencil_mut().weights_mut().copy_from_slice(&wts);
        Ok(())
    }
    fn apply_jacobian(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        self.jac.apply(x, y)
    }
    fn jacobian_diagonal(&self, d: &mut [f64]) -> Option<()> {
        self.jac.diagonal(d)
    }
}

impl<R: MaRhs<2>, B: BoundaryData<f64, 2>> ParamProblem<f64> for MongeAmpereWide<R, B> {
    fn set_param(&mut self, t: f64) -> Result<(), Infallible> {
        self.t = t;
        Ok(())
    }
}
