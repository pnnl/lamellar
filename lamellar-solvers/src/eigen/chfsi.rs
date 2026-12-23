//! ChFSI (Zhou and Saad 2007, Algorithm 3.2, scaled; Zhou, Saad, Tiago and Chelikowsky 2006) on a standard
//! Hermitian problem.
//!
//! One outer iteration, from a boundary state (an orthonormal `X` with Ritz values `theta`, residuals and a lock
//! mask):
//! 1. interval `[a, b_up]` with `a = theta_b` (the largest Ritz value), `a0 = theta_1`; `c = (b_up + a) / 2`,
//!    `e = (b_up - a) / 2`, `sigma_1 = e / (a0 - c)`, `sigma_j = 1 / (2 / sigma_1 - sigma_{j-1})`;
//! 2. the active (unlocked) columns are copied into `Y_0` (the one block copy of the layout choice: `X` is one
//!    allocation, so the active columns are strided) and filtered: `Y_1 = (sigma_1 / e)(A - c) Y_0`,
//!    `Y_j = (2 sigma_j / e)(A - c) Y_{j-1} - sigma_{j-1} sigma_j Y_{j-2}` in three rotating buffers;
//! 3. CGS2 of `Y` against the locked columns, then TSQR (Householder: the filtered block is ill-conditioned by
//!    design), and `Y` written back into the active columns;
//! 4. `AX` from a fresh product of the whole block (the locked columns' `AX` is re-formed, so a resumed run is
//!    bitwise the uninterrupted one), Rayleigh-Ritz on `X^H AX`, rotation of `X` and `AX` in place;
//! 5. residuals from the rotated `AX` with the orthogonality drift (`||x_j||^2 - 1`) in the same all-reduce; a drift
//!    above 1e-12 re-orthonormalises the whole block;
//! 6. a Ritz value above `b_up` proves the bound wrong: it is raised (counted); the growth guard; the convergence
//!    test at half the tolerance, then the fresh verification at the tolerance; the lock mask is recomputed from
//!    the residuals (never carried over: the rotation mixes columns within a cluster); the checkpoint boundary.

#![forbid(unsafe_code)]

use super::block;
use super::rr::{needs_growth, rayleigh_ritz, residuals};
use super::{
    ChFsiOpts, EigCounts, EigCursor, EigOpts, EigResult, EigStep, EigenFailure, Err, Method,
    NormEst, Problem, Route, Run, UpperBound, kernel_stats, tau_of, tol_of,
};
use crate::CallbackError;
use crate::comm::Comm;
use crate::dense::UNIT_ROUNDOFF;
use crate::error::{SolverError, agree};
use crate::linear::{LinearOperator, Preconditioner};
use crate::outcome::Start;
use crate::scalar::Scalar;
use crate::tsqr::DistTallMat;

/// The stream of the Lanczos bound's start vector.
const BOUND_STREAM: u64 = 1 << 41;

/// The upper bound on `lambda_max` from `steps` Lanczos steps with full reorthogonalisation (twice): the largest
/// Ritz value plus `|beta_m s_m|` plus `1e-12 |theta_max|` (N3).
pub(crate) fn lanczos_bound<S: Scalar, A: LinearOperator<S>, C: Comm + ?Sized, E2, E3>(
    run: &mut Run<'_, C>,
    a: &mut A,
    steps: usize,
    seed: u64,
) -> Result<f64, super::EigenError<A::Error, E2, E3>> {
    let n = run.n;
    let k = steps.min(run.global as usize).max(1);
    let mut v: Vec<Vec<S>> = Vec::with_capacity(k + 1);
    let mut q = vec![S::zero(); n];
    run.seed_cols(&mut q, 1, 0, 1, seed ^ BOUND_STREAM);
    let mut nn = [block::gram(n, &q, 1, &[0], &q, 1, &[0], run.par)[0].re()];
    run.allreduce(&mut nn)?;
    let nrm = nn[0].sqrt();
    if nrm.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
        return Ok(0.0);
    }
    q.iter_mut().for_each(|x| *x = x.mul_real(1.0 / nrm));
    v.push(q);
    let (mut alpha, mut beta) = (Vec::new(), Vec::new());
    let mut w = vec![S::zero(); n];
    for j in 0..k {
        run.ap(a, 1, &v[j], &mut w)?;
        let mut al = [block::gram(n, &v[j], 1, &[0], &w, 1, &[0], run.par)[0].re()];
        run.allreduce(&mut al)?;
        alpha.push(al[0]);
        for (wi, vi) in w.iter_mut().zip(&v[j]) {
            *wi -= vi.mul_real(al[0]);
        }
        if j > 0 {
            let bprev = beta[j - 1];
            for (wi, vi) in w.iter_mut().zip(&v[j - 1]) {
                *wi -= vi.mul_real(bprev);
            }
        }
        for _ in 0..2 {
            let mut c: Vec<S> = v
                .iter()
                .map(|vi| block::gram(n, vi, 1, &[0], &w, 1, &[0], run.par)[0])
                .collect();
            run.allreduce_s(&mut c)?;
            for (vi, ci) in v.iter().zip(&c) {
                for (wi, x) in w.iter_mut().zip(vi) {
                    *wi -= *x * *ci;
                }
            }
        }
        let mut bb = [block::gram(n, &w, 1, &[0], &w, 1, &[0], run.par)[0].re()];
        run.allreduce(&mut bb)?;
        let be = bb[0].max(0.0).sqrt();
        beta.push(be);
        if be.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater)
            || !be.is_finite()
            || j + 1 == k
        {
            break;
        }
        let mut nq = w.clone();
        nq.iter_mut().for_each(|x| *x = x.mul_real(1.0 / be));
        v.push(nq);
    }
    let d = alpha.len();
    let mut t = vec![0.0f64; d * d];
    for i in 0..d {
        t[i * d + i] = alpha[i];
        if i + 1 < d {
            t[i * d + i + 1] = beta[i];
            t[(i + 1) * d + i] = beta[i];
        }
    }
    let (th, z) = super::rr::eigh_rep(
        &t,
        d,
        "Lanczos bound tridiagonal",
        &mut run.counts.eigh_retries,
    )?;
    let tmax = th[d - 1];
    let last = beta[d - 1] * z[(d - 1) * d + (d - 1)];
    Ok(tmax + last.abs() + 1e-12 * tmax.abs())
}

/// The boundary state of a ChFSI run.
struct State<S> {
    x: Vec<S>,
    b: usize,
    theta: Vec<f64>,
    res: Vec<f64>,
    locked: Vec<bool>,
    bup: f64,
    it: u64,
}

/// ChFSI on `p.a` (a standard problem).
pub(crate) fn run<S, A, B, T, C, F>(
    run: &mut Run<'_, C>,
    p: &mut Problem<'_, S, A, B, T>,
    opts: &EigOpts,
    start: Option<Start<EigCursor<S>, EigCounts>>,
    ckpt: &mut F,
) -> Result<EigResult<S>, Err<S, A, B, T>>
where
    S: Scalar,
    A: LinearOperator<S>,
    B: LinearOperator<S>,
    T: Preconditioner<S>,
    C: Comm + ?Sized,
    F: FnMut(&mut Problem<'_, S, A, B, T>, &mut C, EigStep<'_, S>) -> Result<(), CallbackError>,
{
    let nev = opts.nev;
    let n = run.n;
    let glob = usize::try_from(run.global).unwrap_or(usize::MAX);
    if nev > glob {
        return Err(SolverError::InvalidOpts(
            "eigen: nev exceeds the global length",
        ));
    }
    let ch = match &opts.method {
        Method::ChFsi(c) => c.clone(),
        _ => ChFsiOpts::default(),
    };
    let m = ch.degree as usize;
    let g = 8usize.max(nev.div_ceil(4));
    let b0 = opts.block_for().min(glob);
    let maxb = if opts.max_block == 0 {
        (4 * b0).min(glob)
    } else {
        opts.max_block.min(glob)
    };
    run.counts.degree = ch.degree;
    let resumed = start.is_some();
    let mut st = match start {
        Some(s) => {
            run.counts = s.counts;
            let c = s.cursor;
            State {
                b: c.block,
                x: c.state,
                theta: c.theta,
                res: c.residuals,
                locked: c.locked,
                bup: c.bounds.1,
                it: c.iteration,
            }
        }
        None => {
            let b = b0;
            let mut x = vec![S::zero(); n * b];
            run.seed_cols(&mut x, b, 0, b, opts.seed);
            run.tsqr(&mut x, b)?;
            let bup = match ch.upper {
                UpperBound::Lanczos { steps } => {
                    lanczos_bound(run, &mut *p.a, steps as usize, opts.seed)?
                }
                UpperBound::Given(v) => {
                    if run.neg {
                        -v
                    } else {
                        v
                    }
                }
            };
            let mut ax = vec![S::zero(); n * b];
            run.ap(&mut *p.a, b, &x, &mut ax)?;
            let theta = rayleigh_ritz(run, &mut x, &mut ax, b)?;
            let (res, _) = residuals(run, &ax, &x, None, &theta, b)?;
            State {
                x,
                b,
                theta,
                locked: vec![false; b],
                res,
                bup,
                it: 0,
            }
        }
    };
    let mut ax = vec![S::zero(); n * st.b];
    // a resumed run continues right after its boundary (the checks before it were made by the run that wrote it)
    let mut skip_checks = resumed;
    let mut fresh_boundary = true;
    loop {
        let b = st.b;
        if skip_checks {
            skip_checks = false;
            fresh_boundary = false;
            st.it += 1;
            run.counts.iterations = st.it;
            filter_step(run, &mut *p.a, &mut st, m)?;
            continue;
        }
        if !fresh_boundary {
            // after a filter step: AX (fresh product), Rayleigh-Ritz, residuals and the drift
            ax.resize(n * b, S::zero());
            run.ap(&mut *p.a, b, &st.x, &mut ax)?;
            st.theta = rayleigh_ritz(run, &mut st.x, &mut ax, b)?;
            let (res, drift) = residuals(run, &ax, &st.x, None, &st.theta, b)?;
            st.res = res;
            if drift > 1e-12 {
                run.counts.reorth += 1;
                run.tsqr(&mut st.x, b)?;
                continue;
            }
            // N3: a Ritz value above the bound proves the bound wrong
            let top = st.theta[b - 1];
            if top > st.bup {
                let span = (top - st.theta[0])
                    .max(top.abs() * 1e-3)
                    .max(f64::MIN_POSITIVE);
                st.bup = top + span;
                run.counts.bound_raises += 1;
            }
        }
        fresh_boundary = false;
        let ne = NormEst {
            a: st.bup.abs().max(st.theta[0].abs()),
            b: 1.0,
        };
        let tols: Vec<f64> = st.theta.iter().map(|&t| tol_of(opts.tol, t, ne)).collect();
        let tau = tau_of(opts.kernel, st.bup);
        // the growth guard (a block spanning the whole space is exact and never grows)
        if let Some(size) = needs_growth(&st.theta, &tols, nev, b, g, tau).filter(|_| b < glob) {
            if !opts.grow || b >= maxb {
                return Err(SolverError::Method(EigenFailure::BlockTooSmall {
                    kernel_or_cluster: size,
                    block: b,
                }));
            }
            let nb = (b + g).min(maxb);
            let mut x2 = vec![S::zero(); n * nb];
            block::copy_cols(
                &mut x2,
                nb,
                &(0..b).collect::<Vec<_>>(),
                &st.x,
                b,
                &(0..b).collect::<Vec<_>>(),
                run.par,
            );
            run.seed_cols(&mut x2, nb, b, nb - b, opts.seed);
            run.tsqr(&mut x2, nb)?;
            st.x = x2;
            st.b = nb;
            st.locked = vec![false; nb];
            run.counts.growths += 1;
            continue;
        }
        // convergence at half the tolerance (T2), then the fresh verification at the tolerance
        if (0..nev).all(|j| st.res[j] <= 0.5 * tols[j]) {
            let t0 = std::time::Instant::now();
            ax.resize(n * b, S::zero());
            run.ap(&mut *p.a, b, &st.x, &mut ax)?;
            let (resf, _) = residuals(run, &ax, &st.x, None, &st.theta, b)?;
            run.tm.verify += t0.elapsed().as_secs_f64();
            if (0..nev).all(|j| resf[j] <= tols[j]) {
                return finish(run, opts, st, resf, tau, ne);
            }
            st.res = resf;
        }
        if st.it >= opts.max_iters {
            let conv = (0..nev).filter(|&j| st.res[j] <= tols[j]).count();
            return Err(SolverError::Method(EigenFailure::NotConverged {
                iterations: st.it,
                converged: conv,
                max_residual: st.res[..nev].iter().copied().fold(0.0, f64::max),
            }));
        }
        st.locked = (0..b)
            .map(|j| j < nev && opts.lock_frac > 0.0 && st.res[j] <= opts.lock_frac * tols[j])
            .collect();
        // the checkpoint boundary
        {
            let t0 = std::time::Instant::now();
            let cursor = EigCursor {
                route: Route::ChFsi,
                iteration: st.it,
                block: b,
                theta: st.theta.clone(),
                residuals: st.res.clone(),
                locked: st.locked.clone(),
                bounds: (st.theta[b - 1], st.bup),
                delta: 0.0,
                ints: Vec::new(),
                floats: Vec::new(),
                state: std::mem::take(&mut st.x),
            };
            let r = ckpt(
                p,
                &mut *run.comm,
                EigStep {
                    cursor: &cursor,
                    counts: &run.counts,
                },
            );
            st.x = cursor.state;
            agree(&mut *run.comm, r.map_err(SolverError::Callback), false)?;
            run.tm.ckpt += t0.elapsed().as_secs_f64();
        }
        st.it += 1;
        run.counts.iterations = st.it;
        filter_step(run, &mut *p.a, &mut st, m)?;
    }
}

/// The filter, CGS2 against the locked columns, TSQR, and the write-back (steps 1-3).
fn filter_step<S: Scalar, A: LinearOperator<S>, C: Comm + ?Sized, E2, E3>(
    run: &mut Run<'_, C>,
    a: &mut A,
    st: &mut State<S>,
    m: usize,
) -> Result<(), super::EigenError<A::Error, E2, E3>> {
    let (n, b) = (run.n, st.b);
    let mut lo = st.theta[b - 1];
    let a0 = st.theta[0];
    // N2: an invariant block or a degenerate interval: raise the bound instead of dividing by zero
    let tiny = 64.0 * UNIT_ROUNDOFF * st.bup.abs().max(lo.abs());
    if (st.bup - lo).partial_cmp(&tiny) != Some(std::cmp::Ordering::Greater) {
        let span = (lo - a0).max(lo.abs() * 1e-3).max(f64::MIN_POSITIVE);
        st.bup = lo + span;
        run.counts.bound_raises += 1;
        if (st.bup - lo).partial_cmp(&tiny) != Some(std::cmp::Ordering::Greater) {
            lo = st.bup - 2.0 * tiny.max(f64::MIN_POSITIVE);
        }
    }
    let e = (st.bup - lo) / 2.0;
    let c = (st.bup + lo) / 2.0;
    run.counts.bounds = (lo, st.bup);
    let act: Vec<usize> = (0..b).filter(|&j| !st.locked[j]).collect();
    let lk: Vec<usize> = (0..b).filter(|&j| st.locked[j]).collect();
    let ba = act.len();
    let all: Vec<usize> = (0..ba).collect();
    let mut y0 = vec![S::zero(); n * ba];
    block::copy_cols(&mut y0, ba, &all, &st.x, b, &act, run.par);
    let denom = a0 - c;
    let sigma1 = if denom != 0.0 { e / denom } else { -1.0 };
    let tau2 = 2.0 / sigma1;
    let mut cur = vec![S::zero(); n * ba];
    run.ap(a, ba, &y0, &mut cur)?;
    block::cheb_step(&mut cur, &y0, None, c, sigma1 / e, 0.0, run.par);
    let mut prev = y0;
    let mut out = vec![S::zero(); n * ba];
    let mut sigma = sigma1;
    for _ in 2..=m {
        let s1 = 1.0 / (tau2 - sigma);
        run.ap(a, ba, &cur, &mut out)?;
        block::cheb_step(
            &mut out,
            &cur,
            Some(&prev),
            c,
            2.0 * s1 / e,
            sigma * s1,
            run.par,
        );
        std::mem::swap(&mut prev, &mut cur);
        std::mem::swap(&mut cur, &mut out);
        sigma = s1;
    }
    drop(prev);
    drop(out);
    let mut y = cur;
    let ph = crate::comm::profile::enter("chfsi.orth");
    let t0 = std::time::Instant::now();
    if !lk.is_empty() {
        for _ in 0..2 {
            let mut cm = block::gram(n, &st.x, b, &lk, &y, ba, &all, run.par);
            run.allreduce_s(&mut cm)?;
            block::sub_mul(&mut y, ba, &all, &st.x, b, &lk, &cm, run.par);
        }
    }
    run.tm.orth += t0.elapsed().as_secs_f64();
    drop(ph);
    run.tsqr(&mut y, ba)?;
    block::copy_cols(&mut st.x, b, &act, &y, ba, &all, run.par);
    Ok(())
}

/// The result from a verified boundary state.
fn finish<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    opts: &EigOpts,
    st: State<S>,
    resf: Vec<f64>,
    tau: Option<f64>,
    ne: NormEst,
) -> Result<EigResult<S>, SolverError<E, EigenFailure>> {
    let nev = opts.nev;
    let sgn = if run.neg { -1.0 } else { 1.0 };
    let values: Vec<f64> = st.theta[..nev].iter().map(|v| sgn * v).collect();
    let residuals = resf[..nev].to_vec();
    let (kernel_dim, kernel_margin) = kernel_stats(&values, &residuals, tau);
    run.counts.locked = st.locked.iter().filter(|&&l| l).count() as u64;
    run.counts.block = st.b as u64;
    run.counts.max_residual = residuals.iter().copied().fold(0.0, f64::max);
    let vectors = if opts.want_vectors {
        let mut v = vec![S::zero(); run.n * nev];
        let cols: Vec<usize> = (0..nev).collect();
        block::copy_cols(&mut v, nev, &cols, &st.x, st.b, &cols, run.par);
        Some(
            DistTallMat::from_local(run.global, run.range.clone(), nev, v)
                .map_err(|e| SolverError::Method(EigenFailure::Dense(e)))?,
        )
    } else {
        None
    };
    Ok(EigResult {
        values,
        residuals,
        vectors,
        kernel_dim,
        kernel_margin,
        tau,
        norm_est: ne,
        route: Route::ChFsi,
        block_ranks: None,
    })
}
