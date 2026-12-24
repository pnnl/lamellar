//! Case 2: the 2-D Monge-Ampère equation `det D²u = f` with Dirichlet data from an exact solution, on a box.
//!
//! Exact cases ([`Exact`]):
//! - [`Exact::Smooth`]: `u = exp(|x|² / 2)`, `f = (1 + |x|²) exp(|x|²)` on `[-1, 1]²`.
//! - [`Exact::ExpRhs`]: the same `u` with `det D²u = exp(-λ t u) g_t(x)` and `g_t = det D²u* exp(λ t u*)`, so `u*` is
//!   exact at every continuation parameter `t`; the run continues from `t = 0` to `t = 1` (it exercises `∂f/∂u`).
//! - [`Exact::Degenerate`]: `u = max(|x - x_0| - 0.2, 0)² / 2` with `x_0 = (1/2, 1/2)` on `[0, 1]²`,
//!   `f = max(1 - 0.2 / |x - x_0|, 0)` (zero on a disc).
//! - [`Exact::Singular`]: `u = -√(2 - |x|²)`, `f = 2 / (2 - |x|²)²` on `[-1, 1]²` (an unbounded gradient at the
//!   corners).
//! - [`Exact::EguchiHanson`]: the toric Eguchi-Hanson potential in log coordinates `ξ = (log|z_1|², log|z_2|²)`,
//!   `φ(ξ) = K(e^{ξ_1} + e^{ξ_2})` with `K(s) = R + a² log(s / (a² + R))`, `R = √(s² + a⁴)`. Then `K' = R / s` and
//!   `K'(K' + s K'') = 1`, so `det D²φ = e^{ξ_1 + ξ_2}` exactly (Ricci-flat): the 2-D closed-form acceptance case,
//!   on an interior box with Dirichlet data from `φ`. An oracle file ([`EhOracle`]) may give `a`, the box and
//!   reference values; without one the closed form is evaluated in the crate.
//!
//! Schemes ([`MaScheme`]): the central 9-point [`MongeAmpere9`] (GMRES with the rediscretized GMG cycle) or the wide
//! stencil [`MongeAmpereWide`] (GMRES with [`BlockIlu0`]). The rough-case rule: `Degenerate` and `Singular` are refused
//! on the 9-point scheme unless [`Spec::eps`] `> 0` (the run then solves `det D²u = f + eps`, whose error against `u`
//! is reported, not bounded).
//!
//! Every run starts from the Poisson initial guess (`Δ_h u = 2 √f`) and solves with Newton-Krylov (backtracking) to
//! `|F| <= max(rtol |F_0|, rtol |F(u_guess)|)`: the second term is the floor of the continuation steps, which start
//! close to their solutions.
//!
//! **Newton's tolerance** ([`Spec::rtol`]): the 9-point scheme defaults to `rtol = 1e-8`, the wide stencil to
//! `1e-10`. The residual of the 9-point scheme cannot be driven below a rounding floor that grows like `h^{-2}`
//! (the operator's scale), and from `n = 1023` on `1e-10` lies below it, so the backtracking line search fails
//! (Newton stalls at the floor; measured with and without coarse-level agglomeration). `1e-8` converges up to
//! `n = 4095` (4 Newton steps; the error `|u_h - u|_∞` is the discretization error, unchanged in its leading digits
//! from `1e-10` where both converge). At `n = 8191` `1e-8` is below the floor too and the line search fails: such
//! grids need `Spec::with_rtol(1e-7)` or looser. A tighter tolerance on small grids is `Spec::with_rtol(1e-10)`.
//!
//! The wide stencil keeps `1e-10`, and here the tolerance is not what limits large grids. Its semismooth Newton
//! (the active direction pair changes between steps) needs more steps as `n` grows: 19 at `n = 255` and 49 at
//! `n = 511` (smooth case, `w = 2`, 32 PEs; `1e-8` saves 2-3 steps). From `n = 1023` on it reaches the limit of 60
//! steps with `|F|` far above either tolerance (about `0.1` at `n = 1023`, `0.65` at `n = 2047`), so `1e-10` and
//! `1e-8` fail alike. The loosest tolerances that converge within 60 steps were `1e-4` at `n = 1023` and `1e-3` at
//! `n = 2047`. The wide stencil's error is set by its angular resolution (about `7.5e-4` for `w = 2` in the smooth
//! case, flat in `h`), so such a loose tolerance costs little accuracy (`7.6e-4` and `8.4e-4`). Treat it as a
//! workaround to set explicitly with `Spec::with_rtol`; it is not a default.
//! The report ([`run`]) records the error `|u_h - u|_∞` at the grid points, the Newton and inner iterations, and
//! checks that Newton converged; the order in `h` is checked across sizes by the tests. It also records the discrete
//! convexity of the result ([`MongeAmpere9::convexity`]): `nonconvex_nodes` and `min_hess_eig`, and a `convex` check
//! (no non-convex node) for the cases that declare it ([`Exact::convexity_required`]: Eguchi-Hanson).
//!
//! **Tabulated oracle cases** ([`EhTable`]): an external Eguchi-Hanson oracle in either form (log coordinates,
//! `det D²u = e^{y_1 + y_2}`, or moment coordinates, a manufactured `f(x)`), on any box, as node tables of `f` and of
//! the Dirichlet data. The tables carry the physics; the crate only reads them ([`EhTable::rhs`],
//! [`EhTable::boundary`]). `pde-dist ma-tab` solves them.

#![forbid(unsafe_code)]

use crate::bc::FnData;
use crate::disc::monge_ampere::{Convexity, MaRhs, MongeAmpere9, MongeAmpereWide};
use crate::error::{PdeError, PdeLocalError, pde_error};
use crate::grid::{Boundary, Grid};
use crate::mg::GmgOpts;
use crate::report::CaseReport;
use lamellar_solvers::SolverError;
use lamellar_solvers::comm::{Comm, ReduceOp};
use lamellar_solvers::linear::mg::{MgOpts, Multigrid};
use lamellar_solvers::linear::{BlockIlu0, DistOperator, LinearOpts, Preconditioner};
use lamellar_solvers::nonlinear::{
    ContinuationOpts, NewtonOpts, NonlinearProblem, ParamProblem, continuation, newton_krylov,
};
use std::convert::Infallible;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The exact solutions ([module docs](self)).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Exact {
    /// `u = exp(|x|² / 2)` on `[-1, 1]²`
    Smooth,
    /// `det D²u = exp(-λ t u) g_t(x)`, continued from `t = 0` to 1
    ExpRhs {
        /// `λ`
        lambda: f64,
    },
    /// `u = max(|x - x_0| - 0.2, 0)² / 2` on `[0, 1]²`
    Degenerate,
    /// `u = -√(2 - |x|²)` on `[-1, 1]²`
    Singular,
    /// the toric Eguchi-Hanson potential in log coordinates on `[lo, hi]²`
    EguchiHanson {
        /// the parameter `a > 0`
        a: f64,
        /// the box
        lo: f64,
        /// the box
        hi: f64,
    },
}

impl Exact {
    /// The domain `[lo, hi]²`.
    pub fn domain(&self) -> (f64, f64) {
        match *self {
            Exact::Degenerate => (0.0, 1.0),
            Exact::EguchiHanson { lo, hi, .. } => (lo, hi),
            _ => (-1.0, 1.0),
        }
    }

    /// `u(x)`.
    pub fn u(&self, x: [f64; 2]) -> f64 {
        let r2 = x[0] * x[0] + x[1] * x[1];
        match *self {
            Exact::Smooth | Exact::ExpRhs { .. } => (0.5 * r2).exp(),
            Exact::Degenerate => {
                let r = ((x[0] - 0.5).powi(2) + (x[1] - 0.5).powi(2)).sqrt();
                0.5 * (r - 0.2).max(0.0).powi(2)
            }
            Exact::Singular => -(2.0 - r2).sqrt(),
            Exact::EguchiHanson { a, .. } => eh_potential(a, x),
        }
    }

    /// `det D²u(x)` (the right-hand side at `t = 1` for `ExpRhs` is `exp(-λ u) g_1`, equal to it at `u = u*`).
    pub fn det(&self, x: [f64; 2]) -> f64 {
        let r2 = x[0] * x[0] + x[1] * x[1];
        match *self {
            Exact::Smooth | Exact::ExpRhs { .. } => (1.0 + r2) * r2.exp(),
            Exact::Degenerate => {
                let r = ((x[0] - 0.5).powi(2) + (x[1] - 0.5).powi(2)).sqrt();
                (1.0 - 0.2 / r).max(0.0)
            }
            Exact::Singular => 2.0 / (2.0 - r2).powi(2),
            Exact::EguchiHanson { .. } => (x[0] + x[1]).exp(),
        }
    }
}

impl Exact {
    /// The exact solution is strictly convex and the discrete result must be convex at every node (the `convex`
    /// check of [`run`]): the Eguchi-Hanson case. The other cases record their convexity only.
    pub fn convexity_required(&self) -> bool {
        matches!(self, Exact::EguchiHanson { .. })
    }
}

/// Record a [`Convexity`] in a report: the values `nonconvex_nodes` and `min_hess_eig`, and, if `required`, the
/// check `convex` (`nonconvex_nodes <= 0`).
pub fn report_convexity(r: &mut CaseReport, c: &Convexity, required: bool) {
    r.value("nonconvex_nodes", c.nonconvex as f64)
        .value("min_hess_eig", c.min_eig);
    if required {
        r.check(
            "convex",
            c.nonconvex as f64,
            0.0,
            "the discrete Hessian is positive definite at every node (the case requires a convex solution)",
        );
    }
}

/// `φ(ξ) = K(e^{ξ_1} + e^{ξ_2})`, `K(s) = R + a² log(s / (a² + R))`, `R = √(s² + a⁴)`.
pub fn eh_potential(a: f64, x: [f64; 2]) -> f64 {
    let s = x[0].exp() + x[1].exp();
    let a2 = a * a;
    let r = (s * s + a2 * a2).sqrt();
    r + a2 * (s / (a2 + r)).ln()
}

/// The Eguchi-Hanson oracle: a text file of `key value...` lines (`#` comments): `a A`, `box LO HI`, `tol TOL` (the
/// bound on `|u_h - φ|_∞` relative to `|φ|_∞`, optional), and any number of `ref X Y PHI` reference values of the
/// potential, checked against the closed form to `1e-12` relative. It covers square boxes in log coordinates; a
/// non-square box or the moment-coordinate form is read as tabulated data with [`EhTable`] (whose fields stay
/// separate, because these fields are public).
#[derive(Clone, Debug, PartialEq)]
pub struct EhOracle {
    /// `a`
    pub a: f64,
    /// the box `[lo, hi]²`
    pub lo: f64,
    /// the box
    pub hi: f64,
    /// the error bound, if given
    pub tol: Option<f64>,
    /// `(x, y, φ)` reference values
    pub refs: Vec<([f64; 2], f64)>,
}

impl EhOracle {
    /// Read and check an oracle file.
    pub fn from_file(path: &Path) -> Result<Self, PdeLocalError> {
        let text = std::fs::read_to_string(path)
            .map_err(|_| PdeLocalError::Invalid("Eguchi-Hanson oracle: cannot read the file"))?;
        Self::parse(&text)
    }

    /// Parse and check an oracle's text.
    pub fn parse(text: &str) -> Result<Self, PdeLocalError> {
        let bad = PdeLocalError::Invalid("Eguchi-Hanson oracle: a malformed line");
        let (mut a, mut lo, mut hi, mut tol, mut refs) = (None, None, None, None, Vec::new());
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut it = line.split_whitespace();
            let key = it.next().ok_or(bad.clone())?;
            let nums: Vec<f64> = it
                .map(|t| t.parse::<f64>().map_err(|_| bad.clone()))
                .collect::<Result<_, _>>()?;
            match (key, nums.as_slice()) {
                ("a", [v]) => a = Some(*v),
                ("box", [l, h]) => {
                    lo = Some(*l);
                    hi = Some(*h);
                }
                ("tol", [t]) => tol = Some(*t),
                ("ref", [x, y, p]) => refs.push(([*x, *y], *p)),
                _ => return Err(bad),
            }
        }
        let (Some(a), Some(lo), Some(hi)) = (a, lo, hi) else {
            return Err(PdeLocalError::Invalid(
                "Eguchi-Hanson oracle: a and box are required",
            ));
        };
        if !(a > 0.0 && lo < hi && lo.is_finite() && hi.is_finite()) {
            return Err(PdeLocalError::Invalid(
                "Eguchi-Hanson oracle: a > 0 and lo < hi",
            ));
        }
        for &(x, p) in &refs {
            let q = eh_potential(a, x);
            // written so that a NaN fails
            let close = (q - p).abs() <= 1e-12 * p.abs().max(1.0);
            if !close {
                return Err(PdeLocalError::Invalid(
                    "Eguchi-Hanson oracle: a reference value disagrees with the closed form",
                ));
            }
        }
        Ok(Self {
            a,
            lo,
            hi,
            tol,
            refs,
        })
    }

    /// The case of this oracle.
    pub fn exact(&self) -> Exact {
        Exact::EguchiHanson {
            a: self.a,
            lo: self.lo,
            hi: self.hi,
        }
    }
}

/// The node lattice of a table: `m` nodes per side from `lo` at spacing `h`.
#[derive(Clone, Debug, PartialEq)]
struct Lattice {
    lo: [f64; 2],
    h: [f64; 2],
    m: usize,
}

impl Lattice {
    /// The node index of a coordinate; `None` off the lattice (beyond rounding) or outside it.
    fn index(&self, x: [f64; 2]) -> Option<usize> {
        let t = [
            (x[0] - self.lo[0]) / self.h[0],
            (x[1] - self.lo[1]) / self.h[1],
        ];
        let r = t.map(f64::round);
        let ok = |d: usize| (t[d] - r[d]).abs() <= 1e-6 && r[d] >= 0.0 && r[d] < self.m as f64;
        (ok(0) && ok(1)).then(|| r[0] as usize * self.m + r[1] as usize)
    }
}

/// Values on a lattice, looked up by coordinate (NaN off the lattice).
#[derive(Clone, Debug, PartialEq)]
struct NodeTable {
    at: Lattice,
    v: Arc<Vec<f64>>,
}

impl NodeTable {
    fn value(&self, x: [f64; 2]) -> f64 {
        self.at.index(x).map_or(f64::NAN, |k| self.v[k])
    }
}

/// A tabulated Eguchi-Hanson oracle case ([module docs](self)), read from a text file of whitespace-separated
/// tokens:
/// - `box A1 B1 A2 B2`: the box `[A1, B1] x [A2, B2]` (any aspect);
/// - `intervals N`: `N + 1` nodes per side, boundary included (`N` even, in `[4, 4096]`, so the `N - 1` unknowns per
///   side coarsen for the GMG cycle);
/// - `atol A`: Newton's absolute tolerance on the 2-norm of the residual (set by the oracle from its residual
///   tolerance);
/// - `g` and `f`, each followed by `(N + 1)²` values at the nodes `(i, j)`, row-major with `i` along the first
///   coordinate: the Dirichlet data (read on the boundary nodes) and `f` (read on the interior nodes);
/// - optionally `gb K` followed by the Dirichlet data at the `4 K N` boundary points at spacing `h / K` (edge `i = 0`
///   for `j = 0..KN`, edge `i = KN` likewise, then the edges `j = 0` and `j = KN` for `i = 1..KN-1`): the wide stencil
///   reads the data where a direction crosses the boundary between nodes (`K = 6` covers `w <= 3`). A boundary read off
///   the lattice is NaN, so a missing value fails the solve rather than being approximated.
///
/// The exact solution is strictly convex in both forms, so [`EhTable::convexity_required`] is true.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct EhTable {
    /// `[A1, B1, A2, B2]`
    pub bbox: [f64; 4],
    /// `N`
    pub intervals: u64,
    /// Newton's absolute tolerance (2-norm)
    pub atol: f64,
    /// the Dirichlet data at the nodes (boundary used)
    pub g: Vec<f64>,
    /// `f` at the nodes (interior used)
    pub f: Vec<f64>,
    /// `(K, values)` of `gb`, if given
    pub gb: Option<(u32, Vec<f64>)>,
}

impl EhTable {
    /// Read and check a table file.
    pub fn from_file(path: &Path) -> Result<Self, PdeLocalError> {
        let text = std::fs::read_to_string(path)
            .map_err(|_| PdeLocalError::Invalid("Eguchi-Hanson table: cannot read the file"))?;
        Self::parse(&text)
    }

    /// Parse and check a table's text.
    pub fn parse(text: &str) -> Result<Self, PdeLocalError> {
        let bad = |m: &'static str| PdeLocalError::Invalid(m);
        let toks: Vec<&str> = text.split_whitespace().collect();
        let mut k = 0usize;
        let take = |k: &mut usize| -> Result<f64, PdeLocalError> {
            let t = toks
                .get(*k)
                .ok_or(bad("Eguchi-Hanson table: a value is missing"))?;
            *k += 1;
            t.parse::<f64>()
                .map_err(|_| bad("Eguchi-Hanson table: a malformed number"))
        };
        let (mut bbox, mut n, mut atol, mut g, mut f, mut gb) =
            (None, None, None, None, None, None);
        while k < toks.len() {
            let key = toks[k];
            k += 1;
            match key {
                "box" => {
                    let mut b = [0.0; 4];
                    for v in &mut b {
                        *v = take(&mut k)?;
                    }
                    bbox = Some(b);
                }
                "intervals" => {
                    let v = take(&mut k)?;
                    if !((4.0..=4096.0).contains(&v)
                        && v.fract() == 0.0
                        && (v as u64).is_multiple_of(2))
                    {
                        return Err(bad("Eguchi-Hanson table: intervals even, in [4, 4096]"));
                    }
                    n = Some(v as usize);
                }
                "atol" => atol = Some(take(&mut k)?),
                "g" | "f" => {
                    let nn = n.ok_or(bad("Eguchi-Hanson table: intervals before g and f"))?;
                    let mut v = Vec::with_capacity((nn + 1) * (nn + 1));
                    for _ in 0..(nn + 1) * (nn + 1) {
                        v.push(take(&mut k)?);
                    }
                    if key == "g" {
                        g = Some(v);
                    } else {
                        f = Some(v);
                    }
                }
                "gb" => {
                    let nn = n.ok_or(bad("Eguchi-Hanson table: intervals before gb"))?;
                    let kk = take(&mut k)?;
                    if !((1.0..=64.0).contains(&kk) && kk.fract() == 0.0) {
                        return Err(bad("Eguchi-Hanson table: gb K in [1, 64]"));
                    }
                    let kk = kk as usize;
                    let mut v = Vec::with_capacity(4 * kk * nn);
                    for _ in 0..4 * kk * nn {
                        v.push(take(&mut k)?);
                    }
                    gb = Some((kk as u32, v));
                }
                _ => return Err(bad("Eguchi-Hanson table: an unknown key")),
            }
        }
        let (Some(bbox), Some(n), Some(atol), Some(g), Some(f)) = (bbox, n, atol, g, f) else {
            return Err(bad(
                "Eguchi-Hanson table: box, intervals, atol, g and f are required",
            ));
        };
        if !(bbox.iter().all(|v| v.is_finite()) && bbox[1] > bbox[0] && bbox[3] > bbox[2]) {
            return Err(bad("Eguchi-Hanson table: a finite box with B > A"));
        }
        if !(atol.is_finite() && atol > 0.0) {
            return Err(bad("Eguchi-Hanson table: atol > 0"));
        }
        Ok(Self {
            bbox,
            intervals: n as u64,
            atol,
            g,
            f,
            gb,
        })
    }

    fn lattice(&self) -> Lattice {
        let n = self.intervals as f64;
        let b = self.bbox;
        Lattice {
            lo: [b[0], b[2]],
            h: [(b[1] - b[0]) / n, (b[3] - b[2]) / n],
            m: self.intervals as usize + 1,
        }
    }

    /// The grid of the unknowns: `N - 1` per side, vertex-centred, Dirichlet.
    pub fn grid(&self) -> Result<Grid<2>, PdeLocalError> {
        let b = self.bbox;
        Grid::<2>::new(
            [self.intervals - 1; 2],
            [b[0], b[2]],
            [b[1], b[3]],
            [Boundary::Dirichlet; 2],
        )
    }

    /// `f(x)` from the table (looked up by node; NaN off the nodes).
    pub fn rhs(&self) -> TabRhs {
        TabRhs(NodeTable {
            at: self.lattice(),
            v: Arc::new(self.f.clone()),
        })
    }

    /// The Dirichlet data: `gb` if given, else the boundary nodes of `g` (NaN off the lattice).
    pub fn boundary(&self) -> FnData<Bdata> {
        let at = self.lattice();
        let t = match &self.gb {
            None => NodeTable {
                at,
                v: Arc::new(self.g.clone()),
            },
            Some((kk, v)) => {
                let kk = *kk as usize;
                let m = kk * self.intervals as usize + 1;
                let mut t = vec![f64::NAN; m * m];
                let mut it = v.iter();
                let mut put = |i: usize, j: usize| {
                    if let Some(x) = it.next() {
                        t[i * m + j] = *x;
                    }
                };
                for i in [0, m - 1] {
                    for j in 0..m {
                        put(i, j);
                    }
                }
                for j in [0, m - 1] {
                    for i in 1..m - 1 {
                        put(i, j);
                    }
                }
                NodeTable {
                    at: Lattice {
                        lo: at.lo,
                        h: [at.h[0] / kk as f64, at.h[1] / kk as f64],
                        m,
                    },
                    v: Arc::new(t),
                }
            }
        };
        FnData(Box::new(move |x, _| t.value(x)))
    }

    /// The node array (`(N + 1)²`, row-major): the boundary from `g`, the interior from `u` (the gathered unknowns,
    /// lexicographic).
    pub fn nodes(&self, u: &[f64]) -> Vec<f64> {
        let n = self.intervals as usize;
        let m = n + 1;
        let mut out = self.g.clone();
        for i in 1..n {
            for j in 1..n {
                if let Some(x) = u.get((i - 1) * (n - 1) + (j - 1)) {
                    out[i * m + j] = *x;
                }
            }
        }
        out
    }

    /// True: the Eguchi-Hanson potential is strictly convex in both forms.
    pub fn convexity_required(&self) -> bool {
        true
    }
}

/// `f(x)` from a node table ([`EhTable::rhs`]).
#[derive(Clone, Debug)]
pub struct TabRhs(NodeTable);

impl MaRhs<2> for TabRhs {
    fn f(&self, x: [f64; 2], _u: f64, _p: [f64; 2], _t: f64) -> f64 {
        self.0.value(x)
    }
}

/// The scheme of a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MaScheme {
    /// [`MongeAmpere9`] with GMRES and the GMG cycle
    NinePoint,
    /// [`MongeAmpereWide`] with GMRES and `BlockIlu0`
    Wide {
        /// the stencil width
        w: u8,
    },
}

/// The specification of a case-2 run.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Spec {
    /// interior points per dimension (odd for the GMG cycle to coarsen)
    pub n: u64,
    /// the exact solution
    pub exact: Exact,
    /// the scheme
    pub scheme: MaScheme,
    /// `f + eps` on the 9-point scheme for the degenerate and singular cases (default 0)
    pub eps: f64,
    /// Newton's relative tolerance (default 1e-8 on the 9-point scheme, 1e-10 on the wide stencil; see the module
    /// documentation for the rounding floor that sets it)
    pub rtol: f64,
    /// the inner relative tolerance cap (default 1e-4, Eisenstat-Walker below it)
    pub inner_rtol: f64,
    /// continuation steps of `ExpRhs` (default 4, `dt = 1/4`)
    pub cont_steps: u32,
    /// the oracle file of `EguchiHanson` (its box and `a` must match the case's)
    pub oracle: Option<PathBuf>,
}

impl Spec {
    /// A run with the defaults.
    pub fn new(n: u64, exact: Exact, scheme: MaScheme) -> Self {
        Self {
            n,
            exact,
            scheme,
            eps: 0.0,
            // the 9-point residual's rounding floor passes 1e-10 at n = 1023 (the module documentation)
            rtol: match scheme {
                MaScheme::NinePoint => 1e-8,
                MaScheme::Wide { .. } => 1e-10,
            },
            inner_rtol: 1e-4,
            cont_steps: 4,
            oracle: None,
        }
    }
    /// Set [`Self::eps`].
    #[must_use]
    pub fn with_eps(mut self, v: f64) -> Self {
        self.eps = v;
        self
    }
    /// Set [`Self::rtol`].
    #[must_use]
    pub fn with_rtol(mut self, v: f64) -> Self {
        self.rtol = v;
        self
    }
    /// Set [`Self::oracle`].
    #[must_use]
    pub fn with_oracle(mut self, p: impl Into<PathBuf>) -> Self {
        self.oracle = Some(p.into());
        self
    }

    /// The grid.
    pub fn grid(&self) -> Result<Grid<2>, PdeLocalError> {
        let (lo, hi) = self.exact.domain();
        Grid::<2>::cube(self.n, lo, hi, Boundary::Dirichlet)
    }

    /// The rough-case rule (module docs) and the parameters (local).
    pub fn validate(&self) -> Result<(), PdeLocalError> {
        let rough = matches!(self.exact, Exact::Degenerate | Exact::Singular);
        let positive = self.eps > 0.0;
        if rough && self.scheme == MaScheme::NinePoint && !positive {
            return Err(PdeLocalError::Invalid(
                "Monge-Ampère: the degenerate and singular cases need the wide stencil, or eps > 0 on the 9-point scheme",
            ));
        }
        if !(self.eps >= 0.0 && self.eps.is_finite() && self.rtol > 0.0 && self.inner_rtol > 0.0) {
            return Err(PdeLocalError::Invalid("Monge-Ampère: eps >= 0, rtol > 0"));
        }
        if let Exact::EguchiHanson { a, lo, hi } = self.exact
            && !(a > 0.0 && lo < hi)
        {
            return Err(PdeLocalError::Invalid(
                "Monge-Ampère: Eguchi-Hanson needs a > 0, lo < hi",
            ));
        }
        if let Exact::ExpRhs { lambda } = self.exact
            && !(lambda.is_finite() && self.cont_steps > 0)
        {
            return Err(PdeLocalError::Invalid(
                "Monge-Ampère: a finite lambda and cont_steps > 0",
            ));
        }
        Ok(())
    }

    /// The oracle, if [`Self::oracle`] is set: read, checked, and matched against the case (local).
    pub fn read_oracle(&self) -> Result<Option<EhOracle>, PdeLocalError> {
        let Some(p) = &self.oracle else {
            return Ok(None);
        };
        let o = EhOracle::from_file(p)?;
        if o.exact() != self.exact {
            return Err(PdeLocalError::Invalid(
                "Monge-Ampère: the oracle's a or box differs from the case",
            ));
        }
        Ok(Some(o))
    }
}

/// The right-hand side of a case (`t` is the continuation parameter of `ExpRhs`).
#[derive(Clone, Copy, Debug)]
pub struct CaseRhs {
    exact: Exact,
    eps: f64,
}

impl MaRhs<2> for CaseRhs {
    fn f(&self, x: [f64; 2], u: f64, _p: [f64; 2], t: f64) -> f64 {
        match self.exact {
            Exact::ExpRhs { lambda } => {
                let us = self.exact.u(x);
                self.exact.det(x) * (lambda * t * (us - u)).exp()
            }
            e => e.det(x) + self.eps,
        }
    }
    fn df_du(&self, x: [f64; 2], u: f64, p: [f64; 2], t: f64) -> f64 {
        match self.exact {
            Exact::ExpRhs { lambda } => -lambda * t * self.f(x, u, p, t),
            _ => 0.0,
        }
    }
}

/// A case's preconditioner: the GMG cycle (9-point) or `BlockIlu0` (wide).
#[derive(Debug)]
pub enum CasePrecond {
    /// the GMG cycle
    Mg(Multigrid<f64, Infallible>),
    /// block ILU(0)
    Ilu(BlockIlu0<f64>),
}

impl DistOperator for CasePrecond {
    fn global_len(&self) -> u64 {
        match self {
            CasePrecond::Mg(m) => m.global_len(),
            CasePrecond::Ilu(m) => m.global_len(),
        }
    }
    fn local_range(&self) -> Range<u64> {
        match self {
            CasePrecond::Mg(m) => m.local_range(),
            CasePrecond::Ilu(m) => m.local_range(),
        }
    }
}

impl Preconditioner<f64> for CasePrecond {
    type Error = Infallible;
    fn apply_inv(&mut self, r: &[f64], z: &mut [f64]) -> Result<(), Infallible> {
        match self {
            CasePrecond::Mg(m) => m.apply_inv(r, z),
            CasePrecond::Ilu(m) => m.apply_inv(r, z),
        }
    }
}

/// The problem of a run (either scheme).
pub enum CaseProblem {
    /// the 9-point scheme
    Nine(Box<MongeAmpere9<CaseRhs, FnData<Bdata>>>),
    /// the wide stencil
    Wide(Box<MongeAmpereWide<CaseRhs, FnData<Bdata>>>),
}

/// The Dirichlet data of a case: `u*` on the boundary.
pub type Bdata = Box<dyn Fn([f64; 2], f64) -> f64 + Send + Sync>;

impl std::fmt::Debug for CaseProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaseProblem::Nine(p) => p.fmt(f),
            CaseProblem::Wide(p) => p.fmt(f),
        }
    }
}

fn bdata(e: Exact) -> FnData<Bdata> {
    FnData(Box::new(move |x, _| e.u(x)))
}

impl CaseProblem {
    /// The serial problem of `spec` (validated).
    pub fn serial(spec: &Spec) -> Result<Self, PdeLocalError> {
        spec.validate()?;
        let g = spec.grid()?;
        let rhs = CaseRhs {
            exact: spec.exact,
            eps: spec.eps,
        };
        Ok(match spec.scheme {
            MaScheme::NinePoint => {
                CaseProblem::Nine(Box::new(MongeAmpere9::serial(g, rhs, bdata(spec.exact))?))
            }
            MaScheme::Wide { w } => CaseProblem::Wide(Box::new(MongeAmpereWide::serial(
                g,
                w,
                rhs,
                bdata(spec.exact),
            )?)),
        })
    }

    /// **Collective**: the distributed problem of `spec` on `decomp`.
    #[cfg(feature = "lamellar")]
    pub fn new(
        team: &std::sync::Arc<lamellar::LamellarTeam>,
        spec: &Spec,
        decomp: crate::grid::BoxDecomp<2>,
    ) -> Result<Self, PdeError<Infallible>> {
        let mut comm = lamellar_solvers::comm::TeamComm::new(team).map_err(PdeError::Comm)?;
        let g = lamellar_solvers::error::agree_result(
            &mut comm,
            spec.validate()
                .and_then(|_| spec.grid())
                .map_err(PdeError::<Infallible>::from),
        )?;
        let rhs = CaseRhs {
            exact: spec.exact,
            eps: spec.eps,
        };
        let o = crate::halo::GridHaloOpts::default();
        Ok(match spec.scheme {
            MaScheme::NinePoint => CaseProblem::Nine(Box::new(MongeAmpere9::new(
                team,
                g,
                decomp,
                rhs,
                bdata(spec.exact),
                o,
            )?)),
            MaScheme::Wide { w } => CaseProblem::Wide(Box::new(MongeAmpereWide::new(
                team,
                g,
                decomp,
                w,
                rhs,
                bdata(spec.exact),
                o,
            )?)),
        })
    }

    /// The coordinates of the local points.
    pub fn coords(&self) -> &[[f64; 2]] {
        match self {
            CaseProblem::Nine(p) => p.coords(),
            CaseProblem::Wide(p) => p.coords(),
        }
    }

    /// The layout.
    pub fn layout(&self) -> &crate::grid::GridLayout<2> {
        match self {
            CaseProblem::Nine(p) => p.layout(),
            CaseProblem::Wide(p) => p.layout(),
        }
    }

    /// **Collective**: the discrete convexity of `u_h` (this PE's block `u`).
    pub fn convexity<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        u: &[f64],
    ) -> Result<Convexity, PdeError<Infallible>> {
        match self {
            CaseProblem::Nine(p) => p.convexity(comm, u),
            CaseProblem::Wide(p) => p.convexity(comm, u),
        }
    }

    fn precond(&mut self, gmg: &GmgOpts) -> Result<CasePrecond, PdeError<Infallible>> {
        match self {
            CaseProblem::Nine(p) => Ok(CasePrecond::Mg(p.gmg(gmg, MgOpts::default())?)),
            CaseProblem::Wide(p) => {
                let blk = p.jacobian_block();
                Ok(CasePrecond::Ilu(
                    BlockIlu0::new(&**p, &blk).map_err(pde_error)?,
                ))
            }
        }
    }
}

impl DistOperator for CaseProblem {
    fn global_len(&self) -> u64 {
        match self {
            CaseProblem::Nine(p) => p.global_len(),
            CaseProblem::Wide(p) => p.global_len(),
        }
    }
    fn local_range(&self) -> Range<u64> {
        match self {
            CaseProblem::Nine(p) => p.local_range(),
            CaseProblem::Wide(p) => p.local_range(),
        }
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        match self {
            CaseProblem::Nine(p) => p.identity_entries(),
            CaseProblem::Wide(p) => p.identity_entries(),
        }
    }
}

impl NonlinearProblem<f64> for CaseProblem {
    type Error = Infallible;
    fn residual(&mut self, u: &[f64], f: &mut [f64]) -> Result<(), Infallible> {
        match self {
            CaseProblem::Nine(p) => p.residual(u, f),
            CaseProblem::Wide(p) => p.residual(u, f),
        }
    }
    fn linearize(&mut self, u: &[f64]) -> Result<(), Infallible> {
        match self {
            CaseProblem::Nine(p) => p.linearize(u),
            CaseProblem::Wide(p) => p.linearize(u),
        }
    }
    fn apply_jacobian(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        match self {
            CaseProblem::Nine(p) => p.apply_jacobian(x, y),
            CaseProblem::Wide(p) => p.apply_jacobian(x, y),
        }
    }
    fn jacobian_diagonal(&self, d: &mut [f64]) -> Option<()> {
        match self {
            CaseProblem::Nine(p) => p.jacobian_diagonal(d),
            CaseProblem::Wide(p) => p.jacobian_diagonal(d),
        }
    }
}

impl ParamProblem<f64> for CaseProblem {
    fn set_param(&mut self, t: f64) -> Result<(), Infallible> {
        match self {
            CaseProblem::Nine(p) => p.set_param(t),
            CaseProblem::Wide(p) => p.set_param(t),
        }
    }
}

/// **Collective**: solve `spec` on `p` (from [`CaseProblem::serial`] or [`CaseProblem::new`]): the initial guess,
/// then Newton-Krylov (or the continuation of `ExpRhs`). Returns the report and this PE's block of `u_h`. The
/// multigrid options are the defaults ([`run_with`] takes them).
pub fn run<C: Comm + ?Sized>(
    p: &mut CaseProblem,
    comm: &mut C,
    spec: &Spec,
) -> Result<(CaseReport, Vec<f64>), PdeError<Infallible>> {
    run_with(p, comm, spec, &GmgOpts::default())
}

/// **Collective**: [`run`] with the multigrid options `gmg` of the initial guess and of the 9-point preconditioner.
pub fn run_with<C: Comm + ?Sized>(
    p: &mut CaseProblem,
    comm: &mut C,
    spec: &Spec,
    gmg: &GmgOpts,
) -> Result<(CaseReport, Vec<f64>), PdeError<Infallible>> {
    let oracle = lamellar_solvers::error::agree_result(
        comm,
        spec.read_oracle().map_err(PdeError::<Infallible>::from),
    )?;
    let n = p.coords().len();
    let mut v = vec![0.0; n];
    let guess_lin = LinearOpts::new(1e-10, 500);
    let exp = matches!(spec.exact, Exact::ExpRhs { .. });
    let Ok(()) = p.set_param(if exp { 0.0 } else { 1.0 });
    let guess_iters = match p {
        CaseProblem::Nine(q) => q.initial_guess(comm, &mut v, gmg, &guess_lin)?,
        CaseProblem::Wide(q) => q.initial_guess(comm, &mut v, gmg, &guess_lin)?,
    };
    // the absolute floor: rtol times |F| at the initial guess (a continuation step starts close to its solution, so
    // a purely relative test would ask for rtol times a tiny |F_0|)
    let mut f0 = vec![0.0; n];
    let Ok(()) = p.residual(&v, &mut f0);
    let mut ss = [f0.iter().map(|x| x * x).sum::<f64>()];
    comm.allreduce_sum(&mut ss).map_err(PdeError::Comm)?;
    let newton = NewtonOpts::new(spec.rtol, 60)
        .with_atol(spec.rtol * ss[0].sqrt())
        .with_inner(LinearOpts::new(spec.inner_rtol, 600).with_restart(40));
    let to_lin =
        |e: PdeError<Infallible>| -> lamellar_solvers::linear::LinearError<Infallible, Infallible> {
            let _ = e;
            SolverError::InvalidInput("Monge-Ampère: the preconditioner set-up failed")
        };
    let (newton_iters, inner_iters, cont_steps) = if exp {
        let dt = 1.0 / spec.cont_steps as f64;
        let co = ContinuationOpts::new(0.0, 1.0, dt, newton).with_dt_bounds(dt / 64.0, dt);
        let o = continuation(
            p,
            comm,
            &mut v,
            &co,
            |p| p.precond(gmg).map_err(to_lin),
            None,
            |_, _, _| Ok(()),
        )
        .map_err(pde_error)?;
        (
            o.stats.counts.newton_iters,
            o.stats.counts.inner_iters,
            o.result.accepted,
        )
    } else {
        let o = newton_krylov(
            p,
            comm,
            &mut v,
            &newton,
            |p| p.precond(gmg).map_err(to_lin),
            None,
            |_, _, _| Ok(()),
        )
        .map_err(pde_error)?;
        (o.result.iters, o.stats.counts.inner_iters.iter().sum(), 0)
    };
    // u_h = u_0 + v (no background in these cases) against u*
    let ex = spec.exact;
    let mut emax = 0.0f64;
    let mut umax = 0.0f64;
    for (&x, &vh) in p.coords().iter().zip(&v) {
        let us = ex.u(x);
        emax = emax.max((vh - us).abs());
        umax = umax.max(us.abs());
    }
    let mut m = [emax.to_bits(), umax.to_bits()];
    comm.allreduce_u64(&mut m, ReduceOp::Max)
        .map_err(PdeError::Comm)?;
    let (emax, umax) = (f64::from_bits(m[0]), f64::from_bits(m[1]));
    let conv = p.convexity(comm, &v)?;
    let mut r = CaseReport::new("monge_ampere");
    let g = spec.grid()?;
    r.value("n", spec.n as f64)
        .value("h", g.h(0))
        .value(
            "w",
            match spec.scheme {
                MaScheme::NinePoint => 0.0,
                MaScheme::Wide { w } => w as f64,
            },
        )
        .value("eps", spec.eps)
        .value("guess_iters", guess_iters as f64)
        .value("newton_iters", newton_iters as f64)
        .value("inner_iters", inner_iters as f64)
        .value("cont_steps", cont_steps as f64)
        .value("err_max", emax)
        .value("err_rel", emax / umax)
        .value("oracle", if oracle.is_some() { 1.0 } else { 0.0 });
    report_convexity(&mut r, &conv, ex.convexity_required());
    if let Some(o) = &oracle
        && let Some(tol) = o.tol
    {
        r.check(
            "err_vs_oracle_tol",
            emax / umax,
            tol,
            "the oracle's bound on |u_h - φ|_∞ / |φ|_∞",
        );
    }
    Ok((r, v))
}
