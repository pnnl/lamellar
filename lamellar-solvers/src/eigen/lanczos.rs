//! Thick-restart Lanczos (Wu and Simon 2000) with full reorthogonalisation done twice (`Reorth::Full2`), locking
//! and deflation restarts: the single-vector baseline for standard Hermitian problems (S1 §6.3, §2 Q5).
//!
//! # The method
//!
//! - **Expansion.** From the basis `V` (`k` kept Ritz vectors and the residual vector), `w = A v_j` is orthogonalised
//!   twice against the locked vectors and `V` (classical Gram-Schmidt, one all-reduce per pass). Its coefficients
//!   on `V` are column `j` of `H = V^H A V`, and its norm is the next off-diagonal. Up to `ncv` vectors.
//! - **Restart.** `H` (an arrowhead plus a tridiagonal, used as a full Hermitian matrix) goes to `eigh`; the residual
//!   of Ritz pair `i` is `|beta_m s_{m,i}|`. Converged pairs in the wanted range (residual at most half the
//!   tolerance) are locked; the `ncv / 2` smallest unlocked Ritz vectors and the residual vector are kept.
//! - **Deflation restarts.** A single vector sees one direction of a degenerate eigenspace. Once `nev` pairs are
//!   locked and no unlocked Ritz pair can still hide an eigenvalue below `theta_nev` (`theta_i - rho_i <
//!   theta_nev - tol`; until then the thick restarts continue), the method restarts from a fresh seeded vector
//!   orthogonal to the locked ones. It stops after `deflation_restarts` consecutive fresh starts that lock nothing
//!   below `theta_nev`. This is a heuristic: a degenerate eigenvalue with more copies than the fresh starts can
//!   find is a known failure mode of the baseline (S1 §2 Q5); `max_iters` reached while fresh starts still find
//!   pairs is `BlockTooSmall { block: 1 }`.
//! - **Result.** The `nev` smallest locked pairs, verified with fresh products (`NotConverged` above the tolerance).
//!
//! # Checkpoints
//!
//! The boundary is right after each restart. The state is `[locked | kept | residual vector]`; `floats` holds the
//! locked values, then the kept Ritz values; `ints` is `[locked, kept, fresh starts without a find, fresh starts,
//! restarts, largest |theta| seen (bits)]`. A resumed run continues from there with the same bits.

#![forbid(unsafe_code)]

use super::rr::{eigh_rep, residuals};
use super::{
    EigCounts, EigCursor, EigOpts, EigResult, EigStep, EigenFailure, EigenMode, Err, LanczosOpts,
    Method, NormEst, Problem, Route, Run, kernel_stats, tau_of, tol_of,
};
use crate::CallbackError;
use crate::comm::Comm;
use crate::error::{SolverError, agree};
use crate::linear::{LinearOperator, Preconditioner};
use crate::outcome::Start;
use crate::scalar::Scalar;
use crate::tsqr::DistTallMat;

/// The seed stream of the fresh start vectors (start `f` uses `seed ^ (START_STREAM + f)`).
const START_STREAM: u64 = 1 << 42;

/// Local `<a, b>` (conjugating `a`).
fn dot<S: Scalar>(a: &[S], b: &[S]) -> S {
    let mut s = S::zero();
    for (x, y) in a.iter().zip(b) {
        s += x.conj() * *y;
    }
    s
}

/// `w <- w - Q (Q^H w)` twice over the vectors `q`; returns the coefficients of both passes summed.
fn orth<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    w: &mut [S],
    q: &[&[S]],
) -> Result<Vec<S>, SolverError<E, EigenFailure>> {
    let t = std::time::Instant::now();
    let mut tot = vec![S::zero(); q.len()];
    if !q.is_empty() {
        for _ in 0..2 {
            let mut c: Vec<S> = q.iter().map(|v| dot(v, w)).collect();
            run.allreduce_s(&mut c)?;
            for (v, &ci) in q.iter().zip(&c) {
                for (wi, &vi) in w.iter_mut().zip(v.iter()) {
                    *wi -= ci * vi;
                }
            }
            for (t, ci) in tot.iter_mut().zip(c) {
                *t += ci;
            }
        }
    }
    run.tm.orth += t.elapsed().as_secs_f64();
    Ok(tot)
}

/// The global 2-norm.
fn norm<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    w: &[S],
) -> Result<f64, SolverError<E, EigenFailure>> {
    let mut s = [w.iter().map(|v| v.abs2()).sum::<f64>()];
    run.allreduce(&mut s)?;
    Ok(s[0].max(0.0).sqrt())
}

/// `w / ||w||`, or `None` for a zero vector.
fn normalise<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    mut w: Vec<S>,
) -> Result<Option<Vec<S>>, SolverError<E, EigenFailure>> {
    let nr = norm(run, &w)?;
    if nr == 0.0 || !nr.is_finite() {
        return Ok(None);
    }
    let inv = 1.0 / nr;
    w.iter_mut().for_each(|v| *v = v.mul_real(inv));
    Ok(Some(w))
}

struct State<S> {
    /// locked vectors and values
    y: Vec<Vec<S>>,
    ly: Vec<f64>,
    /// the basis: `hk.len()` Ritz vectors with values `hk`, then the residual vector
    v: Vec<Vec<S>>,
    hk: Vec<f64>,
    since_find: u64,
    fresh: u64,
    restarts: u64,
    amax: f64,
}

/// The `nev`-th smallest locked value (infinite with fewer).
fn kth(ly: &[f64], nev: usize) -> f64 {
    if ly.len() >= nev && nev > 0 {
        let mut v = ly.to_vec();
        v.sort_by(f64::total_cmp);
        v[nev - 1]
    } else {
        f64::INFINITY
    }
}

#[allow(clippy::type_complexity)]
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
    if nev == 0 || nev > glob {
        return Err(SolverError::InvalidOpts(
            "eigen: nev must be in 1..=global length",
        ));
    }
    let lo = match &opts.method {
        Method::Lanczos(l) => l.clone(),
        _ => LanczosOpts::default(),
    };
    let ncv = match lo.mode {
        EigenMode::ThickRestart { ncv } if ncv > 0 => ncv,
        _ => (2 * nev + 10).max(30),
    }
    .min(glob)
    .max(nev.min(glob));
    let keep = (ncv / 2).max(1);
    let mut st = match start {
        Some(s) => {
            run.counts = s.counts;
            let c = s.cursor;
            if c.route != Route::Lanczos || c.ints.len() != 6 {
                return Err(SolverError::InvalidInput(
                    "Lanczos: the cursor does not match",
                ));
            }
            let (nl, kk) = (c.ints[0] as usize, c.ints[1] as usize);
            let w = nl + kk + 1;
            if c.state.len() != n * w || c.floats.len() != nl + kk || c.block != w {
                return Err(SolverError::InvalidInput(
                    "Lanczos: the cursor does not match",
                ));
            }
            let col = |j: usize| -> Vec<S> { (0..n).map(|i| c.state[i * w + j]).collect() };
            State {
                y: (0..nl).map(col).collect(),
                ly: c.floats[..nl].to_vec(),
                v: (nl..w).map(col).collect(),
                hk: c.floats[nl..].to_vec(),
                since_find: c.ints[2],
                fresh: c.ints[3],
                restarts: c.ints[4],
                amax: f64::from_bits(c.ints[5]),
            }
        }
        None => {
            let mut x = vec![S::zero(); n];
            run.seed_cols(&mut x, 1, 0, 1, opts.seed ^ START_STREAM);
            let Some(x) = normalise(run, x)? else {
                return Err(SolverError::InvalidInput(
                    "Lanczos: the start vector is zero",
                ));
            };
            State {
                y: Vec::new(),
                ly: Vec::new(),
                v: vec![x],
                hk: Vec::new(),
                since_find: 0,
                fresh: 0,
                restarts: 0,
                amax: 0.0,
            }
        }
    };
    loop {
        // ---- expansion from column kk
        let kk = st.hk.len();
        let nl = st.y.len();
        let limit = ncv.min(glob - nl).max(kk);
        let mut h = vec![S::zero(); limit * limit];
        for (i, &t) in st.hk.iter().enumerate() {
            h[i * limit + i] = S::from_real(t);
        }
        st.v.truncate(kk + 1);
        let mut beta = 0.0f64;
        let mut m = kk;
        while m < limit {
            let j = m;
            let mut w = vec![S::zero(); n];
            run.ap(&mut *p.a, 1, &st.v[j], &mut w)?;
            run.counts.iterations += 1;
            let c = {
                let q: Vec<&[S]> =
                    st.y.iter()
                        .chain(st.v.iter())
                        .map(|v| v.as_slice())
                        .collect();
                orth(run, &mut w, &q)?
            };
            for i in 0..=j {
                h[i * limit + j] = c[nl + i];
            }
            beta = norm(run, &w)?;
            if !beta.is_finite() {
                return Err(SolverError::Method(EigenFailure::NonFinite {
                    what: "Lanczos vector",
                }));
            }
            m = j + 1;
            st.amax = st.amax.max(h[j * limit + j].abs());
            // an invariant subspace: the Ritz pairs are exact
            if beta <= 64.0 * f64::EPSILON * st.amax.max(f64::MIN_POSITIVE) {
                beta = 0.0;
                st.v.push(vec![S::zero(); n]);
                break;
            }
            let inv = 1.0 / beta;
            w.iter_mut().for_each(|v| *v = v.mul_real(inv));
            st.v.push(w);
        }
        // ---- Rayleigh-Ritz on H (m x m), Hermitian from its upper part
        let mut hm = vec![S::zero(); m * m];
        for i in 0..m {
            hm[i * m + i] = S::from_real(h[i * limit + i].re());
            for j in i + 1..m {
                let v = h[i * limit + j];
                hm[i * m + j] = v;
                hm[j * m + i] = v.conj();
            }
        }
        let (theta, s) = eigh_rep::<S, _>(
            &hm,
            m,
            "Lanczos projected matrix",
            &mut run.counts.eigh_retries,
        )?;
        st.amax = theta.iter().fold(st.amax, |a, t| a.max(t.abs()));
        let ne = NormEst { a: st.amax, b: 1.0 };
        let rho: Vec<f64> = (0..m).map(|i| beta * s[(m - 1) * m + i].abs()).collect();
        // ---- locking: converged pairs in the wanted range
        let need = nev.saturating_sub(nl);
        let old_kth = kth(&st.ly, nev);
        let lock: Vec<usize> = (0..m)
            .filter(|&i| {
                let tol = tol_of(opts.tol, theta[i], ne);
                (i < need || theta[i] < old_kth - tol) && rho[i] <= 0.5 * tol
            })
            .collect();
        let ritz = |i: usize, v: &[Vec<S>]| -> Vec<S> {
            let mut u = vec![S::zero(); n];
            for (k, vk) in v.iter().take(m).enumerate() {
                let c = s[k * m + i];
                for (ui, &x) in u.iter_mut().zip(vk.iter()) {
                    *ui += c * x;
                }
            }
            u
        };
        let mut found = false;
        for &i in &lock {
            found |= theta[i] < old_kth;
            let u = ritz(i, &st.v);
            st.y.push(u);
            st.ly.push(theta[i]);
        }
        if found {
            st.since_find = 0;
        }
        let new_kth = kth(&st.ly, nev);
        let unlocked: Vec<usize> = (0..m).filter(|i| !lock.contains(i)).collect();
        let pending = unlocked
            .iter()
            .any(|&i| theta[i] - rho[i] < new_kth - tol_of(opts.tol, theta[i], ne));
        st.restarts += 1;
        run.counts.restarts = st.restarts;
        if st.y.len() >= glob {
            return finish(run, p, opts, st, ne);
        }
        if st.restarts > opts.max_iters {
            if st.y.len() >= nev && st.fresh > 0 && st.since_find == 0 {
                return Err(SolverError::Method(EigenFailure::BlockTooSmall {
                    kernel_or_cluster: st.y.len(),
                    block: 1,
                }));
            }
            return Err(SolverError::Method(EigenFailure::NotConverged {
                iterations: run.counts.iterations,
                converged: st.y.len().min(nev),
                max_residual: unlocked.iter().map(|&i| rho[i]).fold(0.0, f64::max),
            }));
        }
        let fresh_needed = (st.y.len() >= nev && !pending) || beta == 0.0 || unlocked.is_empty();
        if fresh_needed {
            if st.y.len() >= nev {
                if st.since_find >= u64::from(lo.deflation_restarts) {
                    return finish(run, p, opts, st, ne);
                }
                st.since_find += 1;
            }
            // a fresh start vector orthogonal to the locked ones
            st.fresh += 1;
            run.counts.deflation_restarts = st.fresh;
            let mut x = vec![S::zero(); n];
            run.seed_cols(&mut x, 1, 0, 1, opts.seed ^ (START_STREAM + st.fresh));
            let q: Vec<&[S]> = st.y.iter().map(|v| v.as_slice()).collect();
            orth(run, &mut x, &q)?;
            let Some(x) = normalise(run, x)? else {
                return finish(run, p, opts, st, ne);
            };
            st.v = vec![x];
            st.hk = Vec::new();
        } else {
            // thick restart: the smallest unlocked Ritz vectors and the residual vector
            let kept: Vec<usize> = unlocked
                .iter()
                .copied()
                .take(keep.min(m - 1).max(1))
                .collect();
            let mut nv: Vec<Vec<S>> = kept.iter().map(|&i| ritz(i, &st.v)).collect();
            nv.push(std::mem::take(&mut st.v[m]));
            st.hk = kept.iter().map(|&i| theta[i]).collect();
            st.v = nv;
        }
        // ---- the checkpoint boundary
        let t0 = std::time::Instant::now();
        let (nl2, kk2) = (st.y.len(), st.hk.len());
        let w = nl2 + kk2 + 1;
        let mut state = vec![S::zero(); n * w];
        for (j, v) in st.y.iter().chain(st.v.iter()).enumerate() {
            for (i, &x) in v.iter().enumerate() {
                state[i * w + j] = x;
            }
        }
        let cursor = EigCursor {
            route: Route::Lanczos,
            iteration: run.counts.iterations,
            block: w,
            theta: st.hk.clone(),
            residuals: Vec::new(),
            locked: Vec::new(),
            bounds: (0.0, 0.0),
            delta: 0.0,
            ints: vec![
                nl2 as u64,
                kk2 as u64,
                st.since_find,
                st.fresh,
                st.restarts,
                st.amax.to_bits(),
            ],
            floats: st.ly.iter().chain(&st.hk).copied().collect(),
            state,
        };
        let r = ckpt(
            p,
            &mut *run.comm,
            EigStep {
                cursor: &cursor,
                counts: &run.counts,
            },
        );
        agree(&mut *run.comm, r.map_err(SolverError::Callback), false)?;
        run.tm.ckpt += t0.elapsed().as_secs_f64();
    }
}

/// The `nev` smallest locked pairs, verified with fresh products.
#[allow(clippy::type_complexity)]
fn finish<S, A, B, T, C>(
    run: &mut Run<'_, C>,
    p: &mut Problem<'_, S, A, B, T>,
    opts: &EigOpts,
    st: State<S>,
    ne: NormEst,
) -> Result<EigResult<S>, Err<S, A, B, T>>
where
    S: Scalar,
    A: LinearOperator<S>,
    B: LinearOperator<S>,
    T: Preconditioner<S>,
    C: Comm + ?Sized,
{
    let nev = opts.nev;
    let n = run.n;
    if st.y.len() < nev {
        return Err(SolverError::Method(EigenFailure::NotConverged {
            iterations: run.counts.iterations,
            converged: st.y.len(),
            max_residual: f64::NAN,
        }));
    }
    let mut idx: Vec<usize> = (0..st.y.len()).collect();
    idx.sort_by(|&a, &b| st.ly[a].total_cmp(&st.ly[b]));
    idx.truncate(nev);
    let mut x = vec![S::zero(); n * nev];
    for (c, &i) in idx.iter().enumerate() {
        for (r, &v) in st.y[i].iter().enumerate() {
            x[r * nev + c] = v;
        }
    }
    let theta: Vec<f64> = idx.iter().map(|&i| st.ly[i]).collect();
    let mut ax = vec![S::zero(); n * nev];
    run.ap(&mut *p.a, nev, &x, &mut ax)?;
    let (res, _) = residuals(run, &ax, &x, None, &theta, nev)?;
    let tols: Vec<f64> = theta.iter().map(|&t| tol_of(opts.tol, t, ne)).collect();
    run.counts.max_residual = res.iter().copied().fold(0.0, f64::max);
    if (0..nev).any(|j| res[j] > tols[j]) {
        return Err(SolverError::Method(EigenFailure::NotConverged {
            iterations: run.counts.iterations,
            converged: (0..nev).filter(|&j| res[j] <= tols[j]).count(),
            max_residual: run.counts.max_residual,
        }));
    }
    let sgn = if run.neg { -1.0 } else { 1.0 };
    let values: Vec<f64> = theta.iter().map(|v| sgn * v).collect();
    let tau = tau_of(opts.kernel, ne.a);
    let (kernel_dim, kernel_margin) = kernel_stats(&values, &res, tau);
    run.counts.locked = st.y.len() as u64;
    run.counts.block = 1;
    let vectors = if opts.want_vectors {
        Some(
            DistTallMat::from_local(run.global, run.range.clone(), nev, x)
                .map_err(|e| SolverError::Method(EigenFailure::Dense(e)))?,
        )
    } else {
        None
    };
    Ok(EigResult {
        values,
        residuals: res,
        vectors,
        kernel_dim,
        kernel_margin,
        tau,
        norm_est: ne,
        route: Route::Lanczos,
        block_ranks: None,
    })
}
