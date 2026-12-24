//! CG / PCG (classic and single-reduction), COCG, GMRES(m), FGMRES(m) and BiCGSTAB, and the reusable
//! [`LinearSolver`] workspace.

use super::{ApplyError, LinearError, LinearFailure, LinearOperator, Preconditioner};
use crate::comm::Comm;
use crate::error::{SolverError, agree, fallible};
use crate::kernels::{Host, HostWith, Kernels};
use crate::layout::agree_entry;
use crate::outcome::KernelVariant;
use crate::outcome::Outcome;
use crate::scalar::Scalar;
use std::convert::Infallible;
use std::time::Instant;

/// Gram-Schmidt variant of GMRES.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Orth {
    /// Classical Gram-Schmidt with one reorthogonalization pass (3 reductions per iteration). The default.
    #[default]
    Cgs2,
    /// Modified Gram-Schmidt (`j + 2` reductions at iteration `j`).
    Mgs,
}

/// CG recurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum CgVariant {
    /// Hestenes-Stiefel with two reductions per iteration. The default.
    #[default]
    Classic,
    /// Chronopoulos-Gear: one reduction per iteration (`<r, z>`, `<A z, z>` and `|r|^2` together) and one more
    /// vector. Different rounding from [`CgVariant::Classic`], so a separate variant (it is not bitwise equal to it).
    SingleReduction,
}

/// The method of a [`LinearSolver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Method {
    /// [`cg`]
    Cg,
    /// [`cocg`]
    Cocg,
    /// [`gmres`]
    Gmres,
    /// [`fgmres`]
    Fgmres,
    /// [`bicgstab`]
    Bicgstab,
}

/// Options of the linear solvers. `#[non_exhaustive]`: build with [`LinearOpts::new`] or `Default` and the
/// `with_*` builders.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct LinearOpts {
    /// relative tolerance: stop when `||r|| <= max(rtol ||b||, atol)` (default 1e-8)
    pub rtol: f64,
    /// absolute tolerance (default 0)
    pub atol: f64,
    /// iteration limit (default 1000); GMRES counts Arnoldi steps over all restarts
    pub max_iters: u64,
    /// GMRES restart length `m` (default 50)
    pub restart: usize,
    /// GMRES Gram-Schmidt variant
    pub orth: Orth,
    /// CG recurrence
    pub cg: CgVariant,
    /// CG / COCG: replace the recurrence residual by `b - A x` every this many iterations (0 = never; default 0)
    pub true_residual_every: u64,
    /// use the rayon pool for the local kernels (never changes results). Off by default; enable inside `pool.install` (see `TsqrOpts::par`).
    pub par: bool,
    /// GMRES and FGMRES: SIMD kernels (default true). The local dot products and norms are summed in a fixed SIMD
    /// lane order without fused multiply-adds ([`KernelVariant::Avx2`]: AVX2 code, detected at run time).
    /// Deterministic (independent of the thread count, `par` and the machine) and at least as accurate as with
    /// `false`, but not bitwise those of `false`. `false` gives the default kernels, bitwise the results of the
    /// earlier kernels. On a CPU without AVX2, and on targets other than x86_64, `true` falls back to `false` (the
    /// default kernels, [`KernelVariant::Off`]; one warning per job). CG, COCG and BiCGSTAB ignore it (default
    /// kernels). The environment variable `LAMELLAR_SOLVERS_SIMD` (`off`, `lanes`, `avx2`, `lanes-fma`, `avx2-fma`)
    /// overrides it for every solver; `lanes` selects the portable model of the same sums on any CPU (the bits of
    /// `avx2`, slower). See [`gmres_kernel_variant`](Self::gmres_kernel_variant).
    pub simd: bool,
}

impl Default for LinearOpts {
    fn default() -> Self {
        Self {
            rtol: 1e-8,
            atol: 0.0,
            max_iters: 1000,
            restart: 50,
            orth: Orth::Cgs2,
            cg: CgVariant::Classic,
            true_residual_every: 0,
            par: false,
            simd: true,
        }
    }
}

impl LinearOpts {
    /// Defaults with `rtol` and `max_iters`.
    #[must_use]
    pub fn new(rtol: f64, max_iters: u64) -> Self {
        Self {
            rtol,
            max_iters,
            ..Self::default()
        }
    }
    /// Set [`Self::rtol`].
    #[must_use]
    pub fn with_rtol(mut self, v: f64) -> Self {
        self.rtol = v;
        self
    }
    /// Set [`Self::atol`].
    #[must_use]
    pub fn with_atol(mut self, v: f64) -> Self {
        self.atol = v;
        self
    }
    /// Set [`Self::max_iters`].
    #[must_use]
    pub fn with_max_iters(mut self, v: u64) -> Self {
        self.max_iters = v;
        self
    }
    /// Set [`Self::restart`].
    #[must_use]
    pub fn with_restart(mut self, v: usize) -> Self {
        self.restart = v;
        self
    }
    /// Set [`Self::orth`].
    #[must_use]
    pub fn with_orth(mut self, v: Orth) -> Self {
        self.orth = v;
        self
    }
    /// Set [`Self::true_residual_every`].
    #[must_use]
    pub fn with_true_residual_every(mut self, v: u64) -> Self {
        self.true_residual_every = v;
        self
    }
    /// Set [`Self::par`].
    #[must_use]
    pub fn with_par(mut self, v: bool) -> Self {
        self.par = v;
        self
    }
    /// Set [`Self::simd`].
    #[must_use]
    pub fn with_simd(mut self, v: bool) -> Self {
        self.simd = v;
        self
    }
    /// The kernels GMRES and FGMRES use with these options in this process: `LAMELLAR_SOLVERS_SIMD` when set, else
    /// [`Self::simd`] (`avx2`, or `off` without AVX2), else `off`. CG, COCG and BiCGSTAB use
    /// `LAMELLAR_SOLVERS_SIMD` when set, else `off`.
    pub fn gmres_kernel_variant(&self) -> KernelVariant {
        KernelVariant::of(crate::kernels::lanes::resolve(self.simd, false, false))
    }
    /// Check the options (local).
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(self.rtol.is_finite() && self.rtol >= 0.0 && self.atol.is_finite() && self.atol >= 0.0)
        {
            return Err("rtol and atol must be finite and >= 0");
        }
        if self.rtol == 0.0 && self.atol == 0.0 {
            return Err("rtol and atol cannot both be 0");
        }
        if self.restart == 0 {
            return Err("restart must be >= 1");
        }
        Ok(())
    }
}

/// The result of a converged solve.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Converged {
    /// `||r|| / ||b||` at the end (0 for `b = 0`): CG / COCG the recurrence residual (or the true residual after a
    /// replacement), GMRES the true residual
    pub rel_res: f64,
    /// iterations
    pub iters: u64,
}

/// Statistics of a solve.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct LinearStats {
    /// deterministic counters (identical on every PE, bitwise reproducible at tier 1)
    pub counts: LinearCounts,
    /// this PE's seconds (informational)
    pub timings: LinearTimings,
    /// the local kernels of the solve ([`LinearOpts::simd`])
    pub kernels: KernelVariant,
}

/// Deterministic counters of a solve.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct LinearCounts {
    /// iterations (GMRES: Arnoldi steps)
    pub iters: u64,
    /// operator applications
    pub matvecs: u64,
    /// preconditioner applications
    pub precond_applies: u64,
    /// GMRES restarts (cycles after the first)
    pub restarts: u64,
    /// all-reduces
    pub reductions: u64,
    /// `||r|| / ||b||` at the end
    pub rel_res: f64,
}

impl LinearCounts {
    /// Whether every field is bitwise equal.
    pub fn bitwise_eq(&self, o: &Self) -> bool {
        self.iters == o.iters
            && self.matvecs == o.matvecs
            && self.precond_applies == o.precond_applies
            && self.restarts == o.restarts
            && self.reductions == o.reductions
            && self.rel_res.to_bits() == o.rel_res.to_bits()
    }
}

/// Seconds on this PE.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct LinearTimings {
    /// operator applications
    pub apply: f64,
    /// preconditioner applications
    pub precond: f64,
    /// all-reduces
    pub reduce: f64,
    /// the whole solve
    pub total: f64,
}

/// A reusable workspace: the vectors are kept across solves, so a time or Newton loop does not allocate per solve.
#[derive(Debug)]
pub struct LinearSolver<S> {
    method: Method,
    opts: LinearOpts,
    ws: Vec<Vec<S>>,
}

impl<S: Scalar> LinearSolver<S> {
    /// A solver of `method` with `opts` (checked; local).
    pub fn new(
        method: Method,
        opts: LinearOpts,
    ) -> Result<Self, SolverError<Infallible, LinearFailure>> {
        opts.validate().map_err(SolverError::InvalidOpts)?;
        Ok(Self {
            method,
            opts,
            ws: Vec::new(),
        })
    }

    /// The method.
    pub fn method(&self) -> Method {
        self.method
    }

    /// The options.
    pub fn opts(&self) -> &LinearOpts {
        &self.opts
    }

    /// Set the relative tolerance of the next solves (forcing terms, a CN tolerance tied to the step).
    pub fn set_rtol(&mut self, rtol: f64) {
        self.opts.rtol = rtol;
    }

    /// Solve `A x = b` from the initial guess in `x`. **Collective.** See the [module documentation](super).
    pub fn solve<A, M, C>(
        &mut self,
        a: &mut A,
        m: &mut M,
        comm: &mut C,
        b: &[S],
        x: &mut [S],
    ) -> Result<Outcome<Converged, LinearStats>, LinearError<A::Error, M::Error>>
    where
        A: LinearOperator<S> + ?Sized,
        M: Preconditioner<S> + ?Sized,
        C: Comm + ?Sized,
    {
        let t0 = Instant::now();
        let mut ws = std::mem::take(&mut self.ws);
        let sel = match self.method {
            Method::Gmres | Method::Fgmres => {
                crate::kernels::lanes::resolve(self.opts.simd, false, comm.rank() == 0)
            }
            _ => crate::kernels::env_sel(),
        };
        let mut st = LinearStats {
            kernels: KernelVariant::of(sel),
            ..LinearStats::default()
        };
        let r = {
            let mut cx = Ctx {
                comm,
                st: &mut st,
                sel,
                par: self.opts.par,
                skip_a: !fallible::<A::Error>(),
                skip_m: !fallible::<M::Error>(),
            };
            match self.method {
                Method::Cg | Method::Cocg => {
                    let sym = self.method == Method::Cocg;
                    match self.opts.cg {
                        CgVariant::Classic => {
                            cg_impl(&mut cx, a, m, b, x, &self.opts, &mut ws, sym)
                        }
                        CgVariant::SingleReduction => super::methods::cg_sr_impl(
                            &mut cx, a, m, b, x, &self.opts, &mut ws, sym,
                        ),
                    }
                }
                Method::Gmres => gmres_impl(&mut cx, a, m, b, x, &self.opts, &mut ws),
                Method::Fgmres => {
                    super::methods::fgmres_impl(&mut cx, a, m, b, x, &self.opts, &mut ws)
                }
                Method::Bicgstab => {
                    super::methods::bicgstab_impl(&mut cx, a, m, b, x, &self.opts, &mut ws)
                }
            }
        };
        self.ws = ws;
        st.timings.total = t0.elapsed().as_secs_f64();
        r.map(|c| Outcome::new(c, st, false))
    }
}

/// CG / PCG (classic) for Hermitian positive definite `A` and `M`. **Collective.** See the
/// [module documentation](super). The operator must declare `properties().hermitian`; the preconditioner
/// `is_hpd()`.
pub fn cg<S, A, M, C>(
    a: &mut A,
    m: &mut M,
    comm: &mut C,
    b: &[S],
    x: &mut [S],
    opts: &LinearOpts,
) -> Result<Outcome<Converged, LinearStats>, LinearError<A::Error, M::Error>>
where
    S: Scalar,
    A: LinearOperator<S> + ?Sized,
    M: Preconditioner<S> + ?Sized,
    C: Comm + ?Sized,
{
    run_once(Method::Cg, a, m, comm, b, x, opts)
}

/// COCG (conjugate orthogonal CG, van der Vorst and Melissen 1990) for complex symmetric `A` (`A^T = A`): CG with
/// the unconjugated bilinear form `x^T y`. **Collective.** The operator must declare
/// [`OpProps::is_symmetric`](super::OpProps::is_symmetric); the preconditioner `is_symmetric()`. For `f64` it is CG
/// without the positivity check.
pub fn cocg<S, A, M, C>(
    a: &mut A,
    m: &mut M,
    comm: &mut C,
    b: &[S],
    x: &mut [S],
    opts: &LinearOpts,
) -> Result<Outcome<Converged, LinearStats>, LinearError<A::Error, M::Error>>
where
    S: Scalar,
    A: LinearOperator<S> + ?Sized,
    M: Preconditioner<S> + ?Sized,
    C: Comm + ?Sized,
{
    run_once(Method::Cocg, a, m, comm, b, x, opts)
}

/// Right-preconditioned restarted GMRES(m) (Saad and Schultz 1986), `m = opts.restart`, with CGS2 or MGS and
/// complex Givens rotations. **Collective.** The preconditioner must be fixed (`is_fixed()`).
pub fn gmres<S, A, M, C>(
    a: &mut A,
    m: &mut M,
    comm: &mut C,
    b: &[S],
    x: &mut [S],
    opts: &LinearOpts,
) -> Result<Outcome<Converged, LinearStats>, LinearError<A::Error, M::Error>>
where
    S: Scalar,
    A: LinearOperator<S> + ?Sized,
    M: Preconditioner<S> + ?Sized,
    C: Comm + ?Sized,
{
    run_once(Method::Gmres, a, m, comm, b, x, opts)
}

/// Right-preconditioned flexible GMRES(m) (Saad 1993): the preconditioner may change between iterations (an inner
/// iteration, a nonlinear smoother); it keeps `M^{-1} v_j` for every basis vector (`2 m + 1` vectors).
/// **Collective.**
pub fn fgmres<S, A, M, C>(
    a: &mut A,
    m: &mut M,
    comm: &mut C,
    b: &[S],
    x: &mut [S],
    opts: &LinearOpts,
) -> Result<Outcome<Converged, LinearStats>, LinearError<A::Error, M::Error>>
where
    S: Scalar,
    A: LinearOperator<S> + ?Sized,
    M: Preconditioner<S> + ?Sized,
    C: Comm + ?Sized,
{
    run_once(Method::Fgmres, a, m, comm, b, x, opts)
}

/// Right-preconditioned BiCGSTAB (van der Vorst 1992) for general `A`, with the conjugated inner product. Three
/// reductions per iteration; 8 vectors. The preconditioner must be fixed. **Collective.**
pub fn bicgstab<S, A, M, C>(
    a: &mut A,
    m: &mut M,
    comm: &mut C,
    b: &[S],
    x: &mut [S],
    opts: &LinearOpts,
) -> Result<Outcome<Converged, LinearStats>, LinearError<A::Error, M::Error>>
where
    S: Scalar,
    A: LinearOperator<S> + ?Sized,
    M: Preconditioner<S> + ?Sized,
    C: Comm + ?Sized,
{
    run_once(Method::Bicgstab, a, m, comm, b, x, opts)
}

fn run_once<S, A, M, C>(
    method: Method,
    a: &mut A,
    m: &mut M,
    comm: &mut C,
    b: &[S],
    x: &mut [S],
    opts: &LinearOpts,
) -> Result<Outcome<Converged, LinearStats>, LinearError<A::Error, M::Error>>
where
    S: Scalar,
    A: LinearOperator<S> + ?Sized,
    M: Preconditioner<S> + ?Sized,
    C: Comm + ?Sized,
{
    // an invalid option is reported by the entry agreement (all PEs), so build the solver unchecked here
    let mut s = LinearSolver {
        method,
        opts: opts.clone(),
        ws: Vec::new(),
    };
    s.solve(a, m, comm, b, x)
}

// ------------------------------------------------------------------------------------------------ internals

pub(super) struct Ctx<'a, C: ?Sized> {
    pub(super) comm: &'a mut C,
    pub(super) st: &'a mut LinearStats,
    /// the reduction kernels of GMRES / FGMRES
    pub(super) sel: crate::kernels::Simd,
    pub(super) par: bool,
    pub(super) skip_a: bool,
    pub(super) skip_m: bool,
}

impl<C: Comm + ?Sized> Ctx<'_, C> {
    /// All-reduce `vals` (scalars) and `reals` together; one call.
    pub(super) fn reduce<S: Scalar>(
        &mut self,
        vals: &mut [S],
        reals: &mut [f64],
    ) -> Result<(), crate::comm::CommError> {
        let t0 = Instant::now();
        let mut buf = Vec::with_capacity(vals.len() * S::WORDS + reals.len());
        crate::scalar::push_words(vals, &mut buf);
        buf.extend_from_slice(reals);
        let r = self.comm.allreduce_sum(&mut buf);
        let nv = vals.len() * S::WORDS;
        crate::scalar::from_words_into(&buf[..nv], vals);
        reals.copy_from_slice(&buf[nv..]);
        self.st.counts.reductions += 1;
        self.st.timings.reduce += t0.elapsed().as_secs_f64();
        r
    }

    pub(super) fn apply<S: Scalar, A: LinearOperator<S> + ?Sized, ME>(
        &mut self,
        a: &mut A,
        x: &[S],
        y: &mut [S],
    ) -> Result<(), LinearError<A::Error, ME>> {
        let t0 = Instant::now();
        let r = a
            .apply(x, y)
            .map_err(|e| SolverError::Operator(ApplyError::Operator(e)));
        self.st.counts.matvecs += 1;
        self.st.timings.apply += t0.elapsed().as_secs_f64();
        agree(self.comm, r, self.skip_a)
    }

    pub(super) fn precond<S: Scalar, M: Preconditioner<S> + ?Sized, AE>(
        &mut self,
        m: &mut M,
        r: &[S],
        z: &mut [S],
    ) -> Result<(), LinearError<AE, M::Error>> {
        let t0 = Instant::now();
        let res = m
            .apply_inv(r, z)
            .map_err(|e| SolverError::Operator(ApplyError::Precond(e)));
        self.st.counts.precond_applies += 1;
        self.st.timings.precond += t0.elapsed().as_secs_f64();
        agree(self.comm, res, self.skip_m)
    }
}

pub(super) fn ensure_ws<S: Scalar>(ws: &mut Vec<Vec<S>>, k: usize, n: usize) {
    if ws.len() < k {
        ws.resize_with(k, Vec::new);
    }
    for v in ws.iter_mut().take(k) {
        if v.len() != n {
            *v = Host.alloc(n);
        }
    }
}

/// Argument checks, agreed with the layout check in one all-reduce.
pub(super) fn entry<S, A, M, C>(
    cx: &mut Ctx<'_, C>,
    a: &A,
    m: &M,
    b: &[S],
    x: &[S],
    opts: &LinearOpts,
    method: Method,
) -> Result<(), LinearError<A::Error, M::Error>>
where
    S: Scalar,
    A: LinearOperator<S> + ?Sized,
    M: Preconditioner<S> + ?Sized,
    C: Comm + ?Sized,
{
    let n = a.local_len();
    let local: Result<(), LinearError<A::Error, M::Error>> = (|| {
        opts.validate().map_err(SolverError::InvalidOpts)?;
        for (what, len) in [("b", b.len()), ("x", x.len())] {
            if len != n {
                return Err(SolverError::Shape {
                    what,
                    expected: n as u64,
                    got: len as u64,
                });
            }
        }
        if m.local_range() != a.local_range() || m.global_len() != a.global_len() {
            return Err(SolverError::Shape {
                what: "preconditioner layout",
                expected: a.local_range().start,
                got: m.local_range().start,
            });
        }
        let p = a.properties();
        match method {
            Method::Cg => {
                if !p.hermitian {
                    return Err(SolverError::InvalidInput(
                        "cg: the operator does not declare itself Hermitian",
                    ));
                }
                if !m.is_hpd() {
                    return Err(SolverError::InvalidInput(
                        "cg: the preconditioner is not Hermitian positive definite",
                    ));
                }
            }
            Method::Cocg => {
                if !p.is_symmetric() {
                    return Err(SolverError::InvalidInput(
                        "cocg: the operator does not declare itself complex symmetric",
                    ));
                }
                if !m.is_symmetric() {
                    return Err(SolverError::InvalidInput(
                        "cocg: the preconditioner is not symmetric",
                    ));
                }
            }
            Method::Gmres => {
                if !m.is_fixed() {
                    return Err(SolverError::InvalidInput(
                        "gmres: the preconditioner is not fixed (a flexible method is needed)",
                    ));
                }
            }
            Method::Bicgstab => {
                if !m.is_fixed() {
                    return Err(SolverError::InvalidInput(
                        "bicgstab: the preconditioner is not fixed",
                    ));
                }
            }
            Method::Fgmres => {}
        }
        Ok(())
    })();
    agree_entry(cx.comm, local, a).map(|_| ())
}

pub(super) fn nonfinite<A, M>(iter: u64) -> LinearError<A, M> {
    SolverError::Method(LinearFailure::NonFinite { iter })
}

/// CG (`sym = false`: conjugated inner products, positivity check) or COCG (`sym = true`: `x^T y`).
#[allow(clippy::too_many_arguments)]
fn cg_impl<S, A, M, C>(
    cx: &mut Ctx<'_, C>,
    a: &mut A,
    m: &mut M,
    b: &[S],
    x: &mut [S],
    opts: &LinearOpts,
    ws: &mut Vec<Vec<S>>,
    sym: bool,
) -> Result<Converged, LinearError<A::Error, M::Error>>
where
    S: Scalar,
    A: LinearOperator<S> + ?Sized,
    M: Preconditioner<S> + ?Sized,
    C: Comm + ?Sized,
{
    let method = if sym { Method::Cocg } else { Method::Cg };
    entry(cx, a, m, b, x, opts, method)?;
    let (n, par) = (a.local_len(), cx.par);
    let k = Host;
    ensure_ws(ws, 4, n);
    let [r, p, q, z] = match ws.get_mut(..4) {
        Some([r, p, q, z]) => [r, p, q, z],
        _ => return Err(SolverError::InvalidInput("workspace")),
    };
    let dot = |u: &[S], v: &[S]| -> S {
        if sym {
            k.local_dotu(u, v, par)
        } else {
            k.local_dot(u, v, par)
        }
    };
    // r = b - A x, and the norms of b and r
    cx.apply(a, x, r)?;
    k.rsub(b, r, par);
    let mut nr = [k.local_norm2(b, par), k.local_norm2(r, par)];
    cx.reduce::<S>(&mut [], &mut nr)?;
    let bnorm = nr[0].sqrt();
    let mut rnorm = nr[1].sqrt();
    if !(bnorm.is_finite() && rnorm.is_finite()) {
        return Err(nonfinite(0));
    }
    if bnorm == 0.0 {
        k.fill(x, S::zero(), par);
        cx.st.counts.rel_res = 0.0;
        return Ok(Converged {
            rel_res: 0.0,
            iters: 0,
        });
    }
    let target = (opts.rtol * bnorm).max(opts.atol);
    let rel = |rn: f64| rn / bnorm;
    if rnorm <= target {
        cx.st.counts.rel_res = rel(rnorm);
        return Ok(Converged {
            rel_res: rel(rnorm),
            iters: 0,
        });
    }
    cx.precond(m, r, z)?;
    let mut rho = [dot(r, z)];
    cx.reduce(&mut rho, &mut [])?;
    let mut rho = rho[0];
    k.copy(p, z, par);
    let mut iter = 0u64;
    while iter < opts.max_iters {
        iter += 1;
        cx.st.counts.iters = iter;
        cx.apply(a, p, q)?;
        let mut pq = [dot(p, q)];
        cx.reduce(&mut pq, &mut [])?;
        let pq = pq[0];
        if !pq.is_finite() || !rho.is_finite() {
            return Err(nonfinite(iter));
        }
        // an exact zero is a breakdown (a null direction), reported as such before the sign test
        if pq.abs2() == 0.0 {
            return Err(SolverError::Method(LinearFailure::Breakdown {
                what: "p^T A p = 0",
                iter,
            }));
        }
        if !sym && pq.re().partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
            return Err(SolverError::Method(LinearFailure::Indefinite { iter }));
        }
        // CG: rho and <p, A p> are real for Hermitian positive definite A and M; use their real parts
        let alpha = if sym {
            rho / pq
        } else {
            S::from_real(rho.re() / pq.re())
        };
        k.axpy(alpha, p, x, par);
        let replace = opts.true_residual_every > 0 && iter.is_multiple_of(opts.true_residual_every);
        if replace {
            cx.apply(a, x, r)?;
            k.rsub(b, r, par);
        } else {
            k.axpy(-alpha, q, r, par);
        }
        cx.precond(m, r, z)?;
        let mut v = [dot(r, z)];
        let mut nr = [k.local_norm2(r, par)];
        cx.reduce(&mut v, &mut nr)?;
        let rho_new = v[0];
        rnorm = nr[0].sqrt();
        if !rnorm.is_finite() || !rho_new.is_finite() {
            return Err(nonfinite(iter));
        }
        cx.st.counts.rel_res = rel(rnorm);
        if rnorm <= target {
            return Ok(Converged {
                rel_res: rel(rnorm),
                iters: iter,
            });
        }
        if rho.abs2() == 0.0 {
            return Err(SolverError::Method(LinearFailure::Breakdown {
                what: "r^T z = 0",
                iter,
            }));
        }
        let beta = if sym {
            rho_new / rho
        } else {
            S::from_real(rho_new.re() / rho.re())
        };
        rho = rho_new;
        k.xpay(z, beta, p, par);
    }
    Err(SolverError::Method(LinearFailure::NotConverged {
        iters: iter,
        rel_res: rel(rnorm),
    }))
}

/// A Givens rotation `(c, s)` with `c` real, mapping `(a, b)` to `(r, 0)`: `r = c a + s b`, `0 = -conj(s) a + c b`.
pub(super) fn givens<S: Scalar>(a: S, b: S) -> (f64, S) {
    let (aa, bb) = (a.abs(), b.abs());
    if bb == 0.0 {
        return (1.0, S::zero());
    }
    if aa == 0.0 {
        return (0.0, b.conj().mul_real(1.0 / bb));
    }
    let t = aa.hypot(bb);
    (aa / t, a.mul_real(1.0 / aa) * b.conj().mul_real(1.0 / t))
}

fn gmres_impl<S, A, M, C>(
    cx: &mut Ctx<'_, C>,
    a: &mut A,
    m: &mut M,
    b: &[S],
    x: &mut [S],
    opts: &LinearOpts,
    ws: &mut Vec<Vec<S>>,
) -> Result<Converged, LinearError<A::Error, M::Error>>
where
    S: Scalar,
    A: LinearOperator<S> + ?Sized,
    M: Preconditioner<S> + ?Sized,
    C: Comm + ?Sized,
{
    entry(cx, a, m, b, x, opts, Method::Gmres)?;
    let (n, par, mm) = (a.local_len(), cx.par, opts.restart);
    let k = HostWith(cx.sel);
    // V_0 .. V_m, z: the new direction is built and orthogonalized in V_{j+1} itself, and the correction V y is
    // summed in the first unused basis vector
    ensure_ws(ws, mm + 2, n);
    let (v, rest) = ws.split_at_mut(mm + 1);
    let Some(z) = rest.first_mut() else {
        return Err(SolverError::InvalidInput("workspace"));
    };
    // column-major (m + 1) x m Hessenberg matrix
    let mut h = vec![S::zero(); (mm + 1) * mm];
    let hix = |i: usize, j: usize| i + j * (mm + 1);
    let mut cs = vec![0.0f64; mm];
    let mut sn = vec![S::zero(); mm];
    let mut g = vec![S::zero(); mm + 1];
    let mut y = vec![S::zero(); mm];
    let mut bnorm = None;
    let mut iters = 0u64;
    let mut cycles = 0u64;
    loop {
        // true residual r = b - A x into V_0
        cx.apply(a, x, &mut v[0])?;
        k.rsub(b, &mut v[0], par);
        let rn = k.local_norm2(&v[0], par);
        let beta = match bnorm {
            None => {
                let mut nr = [k.local_norm2(b, par), rn];
                cx.reduce::<S>(&mut [], &mut nr)?;
                bnorm = Some(nr[0].sqrt());
                nr[1].sqrt()
            }
            Some(_) => {
                let mut nr = [rn];
                cx.reduce::<S>(&mut [], &mut nr)?;
                nr[0].sqrt()
            }
        };
        let bn = bnorm.unwrap_or(0.0);
        if !(bn.is_finite() && beta.is_finite()) {
            return Err(nonfinite(iters));
        }
        if bn == 0.0 {
            k.fill(x, S::zero(), par);
            cx.st.counts.rel_res = 0.0;
            return Ok(Converged {
                rel_res: 0.0,
                iters: 0,
            });
        }
        let target = (opts.rtol * bn).max(opts.atol);
        cx.st.counts.rel_res = beta / bn;
        if beta <= target {
            return Ok(Converged {
                rel_res: beta / bn,
                iters,
            });
        }
        if iters >= opts.max_iters {
            return Err(SolverError::Method(LinearFailure::NotConverged {
                iters,
                rel_res: beta / bn,
            }));
        }
        if cycles > 0 {
            cx.st.counts.restarts += 1;
        }
        cycles += 1;
        k.scale_real(1.0 / beta, &mut v[0], par);
        g.iter_mut().for_each(|e| *e = S::zero());
        g[0] = S::from_real(beta);
        h.iter_mut().for_each(|e| *e = S::zero());
        let mut kk = 0usize; // columns built in this cycle
        for j in 0..mm {
            if iters >= opts.max_iters {
                break;
            }
            iters += 1;
            cx.st.counts.iters = iters;
            cx.precond(m, &v[j], z)?;
            let (vb, vn) = v.split_at_mut(j + 1);
            let Some(w) = vn.first_mut() else {
                return Err(SolverError::InvalidInput("workspace"));
            };
            cx.apply(a, z, w)?;
            // orthogonalize w = V_{j+1} against V_0 .. V_j
            let mut hc = vec![S::zero(); j + 1];
            match opts.orth {
                Orth::Cgs2 => {
                    let basis: Vec<&[S]> = vb.iter().map(|x| x.as_slice()).collect();
                    k.local_dots(&basis, w, par, &mut hc);
                    cx.reduce(&mut hc, &mut [])?;
                    k.sub_comb(&basis, &hc, w, par);
                    let mut h2 = vec![S::zero(); j + 1];
                    k.local_dots(&basis, w, par, &mut h2);
                    cx.reduce(&mut h2, &mut [])?;
                    k.sub_comb(&basis, &h2, w, par);
                    hc.iter_mut().zip(&h2).for_each(|(a, b)| *a += *b);
                }
                Orth::Mgs => {
                    for (i, vi) in vb.iter().enumerate() {
                        let mut d = [k.local_dot(vi, w, par)];
                        cx.reduce(&mut d, &mut [])?;
                        hc[i] = d[0];
                        k.axpy(-d[0], vi, w, par);
                    }
                }
            }
            let mut nw = [k.local_norm2(w, par)];
            cx.reduce::<S>(&mut [], &mut nw)?;
            let hn = nw[0].sqrt();
            if !hn.is_finite() || hc.iter().any(|e| !e.is_finite()) {
                return Err(nonfinite(iters));
            }
            for (i, e) in hc.iter().enumerate() {
                h[hix(i, j)] = *e;
            }
            h[hix(j + 1, j)] = S::from_real(hn);
            // previous rotations on column j
            for i in 0..j {
                let (c, s) = (cs[i], sn[i]);
                let (hi, hi1) = (h[hix(i, j)], h[hix(i + 1, j)]);
                h[hix(i, j)] = hi.mul_real(c) + s * hi1;
                h[hix(i + 1, j)] = -(s.conj() * hi) + hi1.mul_real(c);
            }
            let (c, s) = givens(h[hix(j, j)], h[hix(j + 1, j)]);
            cs[j] = c;
            sn[j] = s;
            h[hix(j, j)] = h[hix(j, j)].mul_real(c) + s * h[hix(j + 1, j)];
            h[hix(j + 1, j)] = S::zero();
            g[j + 1] = -(s.conj() * g[j]);
            g[j] = g[j].mul_real(c);
            kk = j + 1;
            let est = g[j + 1].abs();
            if hn == 0.0 || est <= target {
                break;
            }
            k.scale_real(1.0 / hn, w, par);
        }
        // y = H^{-1} g (upper triangular kk x kk), x += M^{-1} V y
        for i in (0..kk).rev() {
            let mut s = g[i];
            for l in i + 1..kk {
                s -= h[hix(i, l)] * y[l];
            }
            let d = h[hix(i, i)];
            if d.abs2() == 0.0 {
                return Err(SolverError::Method(LinearFailure::Breakdown {
                    what: "singular Hessenberg matrix",
                    iter: iters,
                }));
            }
            y[i] = s / d;
        }
        let (vb, vn) = v.split_at_mut(kk);
        let Some(w) = vn.first_mut() else {
            return Err(SolverError::InvalidInput("workspace"));
        };
        k.fill(w, S::zero(), par);
        let basis: Vec<&[S]> = vb.iter().map(|x| x.as_slice()).collect();
        k.add_comb(&basis, &y[..kk], w, par);
        cx.precond(m, w, z)?;
        k.axpy(S::one(), z, x, par);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c64;
    use crate::comm::SerialComm;
    use crate::layout::DistOperator;
    use crate::linear::{Identity, Jacobi, OpProps};

    /// A dense matrix as an operator (row-major).
    struct Dense<S> {
        n: usize,
        a: Vec<S>,
        props: OpProps,
    }
    impl<S: Scalar> DistOperator for Dense<S> {
        fn global_len(&self) -> u64 {
            self.n as u64
        }
        fn local_range(&self) -> std::ops::Range<u64> {
            0..self.n as u64
        }
    }
    impl<S: Scalar> LinearOperator<S> for Dense<S> {
        type Error = Infallible;
        fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Infallible> {
            for i in 0..self.n {
                let mut s = S::zero();
                for j in 0..self.n {
                    s += self.a[i * self.n + j] * x[j];
                }
                y[i] = s;
            }
            Ok(())
        }
        fn properties(&self) -> OpProps {
            self.props
        }
        fn diagonal(&self, d: &mut [S]) -> Option<()> {
            for i in 0..self.n {
                d[i] = self.a[i * self.n + i];
            }
            Some(())
        }
    }

    fn u(i: u64) -> f64 {
        crate::seed::uniform(42, 0, i) - 0.5
    }

    /// The 1D Laplacian tridiag(-1, 2, -1) plus a seeded diagonal: SPD, kappa ~ 4 n^2 / pi^2.
    fn spd(n: usize) -> Dense<f64> {
        let mut a = vec![0.0; n * n];
        for i in 0..n {
            a[i * n + i] = 2.0 + 0.5 * (u(i as u64) + 0.5);
            if i > 0 {
                a[i * n + i - 1] = -1.0;
                a[(i - 1) * n + i] = -1.0;
            }
        }
        Dense {
            n,
            a,
            props: OpProps::SPD,
        }
    }

    #[test]
    fn givens_zeros_the_second_entry() {
        for (a, b) in [
            (c64::new(3.0, -1.0), c64::new(0.5, 2.0)),
            (c64::new(0.0, 0.0), c64::new(1.0, 1.0)),
            (c64::new(2.0, 0.0), c64::new(0.0, 0.0)),
        ] {
            let (c, s) = givens(a, b);
            let r = a.mul_real(c) + s * b;
            let z = -(s.conj() * a) + b.mul_real(c);
            assert!(z.norm() <= 1e-15 * (a.norm() + b.norm()), "{z}");
            assert!((r.norm() - a.norm().hypot(b.norm())).abs() <= 1e-15 * r.norm());
            assert!((c * c + s.abs2() - 1.0).abs() <= 1e-15);
        }
    }

    /// CG, PCG (Jacobi) and GMRES on an SPD system against the exact solution x* (b = A x*). The error bound is
    /// kappa(A) * rtol with a factor 2 for the recurrence residual's drift from the true one.
    #[test]
    fn spd_against_known_solution() {
        let n = 60;
        let mut a = spd(n);
        let xs: Vec<f64> = (0..n as u64).map(u).collect();
        let mut b = vec![0.0; n];
        a.apply(&xs, &mut b).unwrap();
        let kappa = 4.0 * (n as f64 + 1.0).powi(2) / std::f64::consts::PI.powi(2);
        let opts = LinearOpts::new(1e-12, 500);
        let xn = xs.iter().map(|v| v * v).sum::<f64>().sqrt();
        for method in [Method::Cg, Method::Gmres] {
            for jac in [false, true] {
                let mut x = vec![0.0; n];
                let out = if jac {
                    let mut m = Jacobi::new(&a).unwrap();
                    LinearSolver::new(method, opts.clone()).unwrap().solve(
                        &mut a,
                        &mut m,
                        &mut SerialComm,
                        &b,
                        &mut x,
                    )
                } else {
                    let mut m = Identity::new(&a);
                    LinearSolver::new(method, opts.clone()).unwrap().solve(
                        &mut a,
                        &mut m,
                        &mut SerialComm,
                        &b,
                        &mut x,
                    )
                }
                .unwrap();
                let err = xs
                    .iter()
                    .zip(&x)
                    .map(|(p, q)| (p - q).powi(2))
                    .sum::<f64>()
                    .sqrt()
                    / xn;
                assert!(
                    err <= 2.0 * kappa * 1e-12,
                    "{method:?} jacobi={jac}: err {err:e}"
                );
                assert!(out.result.rel_res <= 1e-12);
            }
        }
    }

    /// COCG and GMRES on the complex symmetric I + i tau H (H real symmetric), the Crank-Nicolson matrix, against a
    /// dense Gaussian elimination. kappa(I + i tau H) <= sqrt(1 + (tau ||H||)^2); bound 10 * kappa * rtol.
    #[test]
    fn complex_symmetric_against_dense_solve() {
        let n = 40;
        let h = spd(n);
        let tau = 0.7;
        let a: Vec<c64> = (0..n * n)
            .map(|k| {
                let (i, j) = (k / n, k % n);
                c64::new(if i == j { 1.0 } else { 0.0 }, tau * h.a[k])
            })
            .collect();
        let mut op = Dense {
            n,
            a: a.clone(),
            props: OpProps::GENERAL.with_complex_symmetric(true),
        };
        let b: Vec<c64> = (0..n as u64).map(|i| c64::new(u(i), u(i + 1000))).collect();
        // dense reference: Gaussian elimination with partial pivoting
        let xref = dense_solve(n, a, b.clone());
        let opts = LinearOpts::new(1e-13, 400);
        let kappa = (1.0 + (tau * 4.5f64).powi(2)).sqrt();
        let rn = xref.iter().map(|v| v.norm_sqr()).sum::<f64>().sqrt();
        for method in [Method::Cocg, Method::Gmres] {
            let mut x = vec![c64::new(0.0, 0.0); n];
            let mut m = Jacobi::new(&op).unwrap();
            let out = LinearSolver::new(method, opts.clone())
                .unwrap()
                .solve(&mut op, &mut m, &mut SerialComm, &b, &mut x)
                .unwrap();
            let err = xref
                .iter()
                .zip(&x)
                .map(|(p, q)| (p - q).norm_sqr())
                .sum::<f64>()
                .sqrt()
                / rn;
            assert!(
                err <= 10.0 * kappa * 1e-13,
                "{method:?}: err {err:e} iters {}",
                out.result.iters
            );
        }
        // COCG refuses an operator that does not declare symmetry; CG refuses a non-Hermitian one
        let mut general = Dense {
            n,
            a: op.a.clone(),
            props: OpProps::GENERAL,
        };
        let mut m = Identity::new(&general);
        let mut x = vec![c64::new(0.0, 0.0); n];
        assert!(matches!(
            cocg(&mut general, &mut m, &mut SerialComm, &b, &mut x, &opts),
            Err(SolverError::InvalidInput(_))
        ));
        assert!(matches!(
            cg(&mut general, &mut m, &mut SerialComm, &b, &mut x, &opts),
            Err(SolverError::InvalidInput(_))
        ));
    }

    /// GMRES on a nonsymmetric (convection-diffusion-like) matrix with small restarts, both orthogonalizations.
    #[test]
    fn gmres_nonsymmetric_restarted() {
        let n = 50;
        let mut a = spd(n).a;
        for i in 1..n {
            a[i * n + i - 1] -= 0.4;
            a[(i - 1) * n + i] += 0.4;
        }
        let mut op = Dense {
            n,
            a: a.clone(),
            props: OpProps::GENERAL.with_real(true),
        };
        let xs: Vec<f64> = (0..n as u64).map(|i| u(i + 7)).collect();
        let mut b = vec![0.0; n];
        op.apply(&xs, &mut b).unwrap();
        let xn = xs.iter().map(|v| v * v).sum::<f64>().sqrt();
        for orth in [Orth::Cgs2, Orth::Mgs] {
            for restart in [5, 50] {
                let opts = LinearOpts::new(1e-11, 5000)
                    .with_restart(restart)
                    .with_orth(orth);
                let mut x = vec![0.0; n];
                let mut m = Identity::new(&op);
                let out = gmres(&mut op, &mut m, &mut SerialComm, &b, &mut x, &opts).unwrap();
                let err = xs
                    .iter()
                    .zip(&x)
                    .map(|(p, q)| (p - q).powi(2))
                    .sum::<f64>()
                    .sqrt()
                    / xn;
                // kappa of this matrix is below 2000 (it is close to the SPD one above)
                assert!(err <= 2000.0 * 1e-11, "{orth:?} m={restart}: {err:e}");
                assert!(out.result.rel_res <= 1e-11);
                if restart == 5 {
                    assert!(out.stats.counts.restarts > 0);
                }
                // `simd = false`: the default kernels, the same iterations, the same solution within rounding
                let mut x0 = vec![0.0; n];
                let o0 = gmres(
                    &mut op,
                    &mut m,
                    &mut SerialComm,
                    &b,
                    &mut x0,
                    &opts.clone().with_simd(false),
                )
                .unwrap();
                assert_eq!(out.stats.kernels, opts.gmres_kernel_variant());
                assert_eq!(
                    o0.stats.kernels,
                    opts.clone().with_simd(false).gmres_kernel_variant()
                );
                assert_eq!(o0.stats.counts.iters, out.stats.counts.iters);
                let d = x
                    .iter()
                    .zip(&x0)
                    .map(|(p, q)| (p - q).abs())
                    .fold(0.0, f64::max);
                assert!(
                    d <= 2000.0 * 1e-11 * xn,
                    "{orth:?} m={restart} simd vs off: {d:e}"
                );
            }
        }
        // not converged: iteration limit
        let opts = LinearOpts::new(1e-14, 3).with_restart(2);
        let mut x = vec![0.0; n];
        let mut m = Identity::new(&op);
        assert!(matches!(
            gmres(&mut op, &mut m, &mut SerialComm, &b, &mut x, &opts),
            Err(SolverError::Method(LinearFailure::NotConverged {
                iters: 3,
                ..
            }))
        ));
    }

    #[test]
    fn zero_rhs_and_bad_options() {
        let mut a = spd(10);
        let mut m = Identity::new(&a);
        let mut x = vec![1.0; 10];
        let out = cg(
            &mut a,
            &mut m,
            &mut SerialComm,
            &[0.0; 10],
            &mut x,
            &LinearOpts::default(),
        )
        .unwrap();
        assert_eq!(out.result.iters, 0);
        assert!(x.iter().all(|v| *v == 0.0));
        assert!(matches!(
            cg(
                &mut a,
                &mut m,
                &mut SerialComm,
                &[0.0; 9],
                &mut x,
                &LinearOpts::default()
            ),
            Err(SolverError::Shape { what: "b", .. })
        ));
        assert!(matches!(
            cg(
                &mut a,
                &mut m,
                &mut SerialComm,
                &[0.0; 10],
                &mut x,
                &LinearOpts::default().with_restart(0)
            ),
            Err(SolverError::InvalidOpts(_))
        ));
        // an indefinite matrix is reported by CG
        let mut ind = spd(10);
        ind.a[0] = -50.0;
        let b: Vec<f64> = (0..10).map(|i| 1.0 + i as f64).collect();
        let mut x = vec![0.0; 10];
        let mut m = Identity::new(&ind);
        assert!(matches!(
            cg(
                &mut ind,
                &mut m,
                &mut SerialComm,
                &b,
                &mut x,
                &LinearOpts::new(1e-10, 100)
            ),
            Err(SolverError::Method(LinearFailure::Indefinite { .. }))
        ));
        // p^T A p = 0 exactly (the zero matrix) is a breakdown, not an indefinite matrix
        let mut zero = spd(10);
        zero.a.iter_mut().for_each(|v| *v = 0.0);
        let mut x = vec![0.0; 10];
        let mut m = Identity::new(&zero);
        assert!(matches!(
            cg(
                &mut zero,
                &mut m,
                &mut SerialComm,
                &b,
                &mut x,
                &LinearOpts::new(1e-10, 100)
            ),
            Err(SolverError::Method(LinearFailure::Breakdown {
                what: "p^T A p = 0",
                ..
            }))
        ));
    }

    /// Workspace reuse gives the same bits as a fresh solver; par on/off gives the same bits.
    #[test]
    fn reuse_and_par_are_bitwise() {
        let n = 3 * crate::VCHUNK + 5;
        // a diagonal-dominant tridiagonal on a long vector (several chunks)
        struct Tri(usize);
        impl DistOperator for Tri {
            fn global_len(&self) -> u64 {
                self.0 as u64
            }
            fn local_range(&self) -> std::ops::Range<u64> {
                0..self.0 as u64
            }
        }
        impl LinearOperator<c64> for Tri {
            type Error = Infallible;
            fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
                for i in 0..self.0 {
                    let l = if i > 0 { x[i - 1] } else { c64::new(0.0, 0.0) };
                    let r = if i + 1 < self.0 {
                        x[i + 1]
                    } else {
                        c64::new(0.0, 0.0)
                    };
                    y[i] = x[i].mul_real(3.0) - l - r;
                }
                Ok(())
            }
            fn properties(&self) -> OpProps {
                OpProps::SPD
            }
        }
        let b: Vec<c64> = (0..n as u64).map(|i| c64::new(u(i), u(i + 99))).collect();
        let mut runs = Vec::new();
        let mut s = LinearSolver::new(Method::Cg, LinearOpts::new(1e-12, 200)).unwrap();
        for par in [true, false] {
            for _rep in 0..2 {
                let mut x = vec![c64::new(0.0, 0.0); n];
                let mut op = Tri(n);
                let mut m = Identity::new(&op);
                let mut s2 =
                    LinearSolver::new(Method::Cg, LinearOpts::new(1e-12, 200).with_par(par))
                        .unwrap();
                let o = s2
                    .solve(&mut op, &mut m, &mut SerialComm, &b, &mut x)
                    .unwrap();
                // the long-lived workspace (reused across iterations of this loop)
                let mut x2 = vec![c64::new(0.0, 0.0); n];
                let o2 = s
                    .solve(&mut op, &mut m, &mut SerialComm, &b, &mut x2)
                    .unwrap();
                assert!(crate::scalar::slices_bits_eq(&x, &x2));
                assert!(o.stats.counts.bitwise_eq(&o2.stats.counts));
                runs.push((x, o.stats.counts));
            }
        }
        for (x, c) in &runs[1..] {
            assert!(crate::scalar::slices_bits_eq(x, &runs[0].0));
            assert!(c.bitwise_eq(&runs[0].1));
        }
    }

    fn dense_solve(n: usize, mut a: Vec<c64>, mut b: Vec<c64>) -> Vec<c64> {
        for col in 0..n {
            let piv = (col..n)
                .max_by(|&i, &j| a[i * n + col].norm().total_cmp(&a[j * n + col].norm()))
                .unwrap();
            for j in 0..n {
                a.swap(col * n + j, piv * n + j);
            }
            b.swap(col, piv);
            for i in col + 1..n {
                let f = a[i * n + col] / a[col * n + col];
                for j in col..n {
                    let v = a[col * n + j];
                    a[i * n + j] -= f * v;
                }
                let v = b[col];
                b[i] -= f * v;
            }
        }
        let mut x = vec![c64::new(0.0, 0.0); n];
        for i in (0..n).rev() {
            let mut s = b[i];
            for j in i + 1..n {
                s -= a[i * n + j] * x[j];
            }
            x[i] = s / a[i * n + i];
        }
        x
    }
}
