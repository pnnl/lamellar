//! LOBPCG (Knyazev 2001; the robust variant of Duersch, Shao, Yang and Gu, SISC 2018) with soft locking, SVQB
//! `B`-orthonormalisation done twice (Stathopoulos and Wu 2002), a standard Rayleigh-Ritz on the `B`-orthonormal
//! basis `[X | W | P]`, and implicit products (Hetmaniuk and Lehoucq 2006): each iteration applies `A` and `B` to `W`
//! only; `AX, BX, AP, BP` follow by the same small matrices.
//!
//! # Boundaries (restart, checkpoint, resume)
//!
//! At the start and every `ckpt_every` iterations the run is at a boundary: the callback sees `X`, then `AX` and
//! `BX` are formed fresh, `X` is `B`-orthonormalised by SVQB, a Rayleigh-Ritz on `X` alone rotates it, and `P` is
//! dropped. A resumed run starts from the same `X` and makes the same steps, so it is bitwise the uninterrupted run.
//!
//! # Stability of the implicit products
//!
//! - `W` is `B`-orthogonalised against `X` and normalised *before* `A` and `B` are applied to it, so `AW, BW` are
//!   exact for the stored `W`.
//! - `P` is chosen orthonormal and orthogonal to the new `X` in the coefficients of `S = [X | W | P]` (Hetmaniuk and
//!   Lehoucq 2006, through the cosine-sine form of `Z`), so no step rescales a small remainder of an implicit
//!   product.
//! - `||S^H B S - I||_max` is measured every iteration (one more all-reduce); above `1e-12` all of `S` goes through
//!   SVQB and `P` is dropped for that step (`EigCounts::reorth`).
//!
//! # Preconditioner
//!
//! The problem's, or built in: Jacobi of `A + delta B` (`1 / |d|`, so positive definite for any `delta`; entries with
//! `|d| <= u max |d|` use 1), `delta` from
//! `LobpcgOpts::shift`, or 0 for the first iteration and then `max((theta_{nev+1} - theta_nev) / 2, tol)` (1-based)
//! from the first Rayleigh-Ritz past the start, fixed for the run. Without a diagonal (or for `Which::Largest`) the identity.
//!
//! # Semidefinite `B`
//!
//! SVQB drops directions whose `B`-norm is below `svqb_drop` of the largest: `ker B` never enters the basis (route
//! (c), under the hypothesis `A(ker B) ⊆ ker B`). The returned vectors are defined modulo `ker B`.
//!
//! # Norm estimates
//!
//! `KernelTol::RelativeToMax` and `ResidualTol::Backward` need `lambda_max`: on a standard problem from the 20-step
//! Lanczos bound of ChFSI; on a pencil they are `Unsupported` (pass absolute values).

#![forbid(unsafe_code)]

use super::block;
use super::chfsi::lanczos_bound;
use super::rr::{eigh_rep, residuals};
use super::{
    EigCounts, EigCursor, EigOpts, EigResult, EigStep, EigenFailure, Err, KernelTol, LobpcgOpts,
    Method, NormEst, Problem, ResidualTol, Route, Run, kernel_stats, tau_of, tol_of,
};
use crate::CallbackError;
use crate::comm::{Comm, ReduceOp};
use crate::dense::UNIT_ROUNDOFF;
use crate::error::{SolverError, agree};
use crate::linear::{LinearOperator, Preconditioner};
use crate::outcome::Start;
use crate::scalar::Scalar;
use crate::tsqr::DistTallMat;

/// `G = V^H W` over all columns (`c x c`), summed over the PEs.
fn gram_full<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    v: &[S],
    w: &[S],
    c: usize,
) -> Result<Vec<S>, SolverError<E, EigenFailure>> {
    let cols: Vec<usize> = (0..c).collect();
    let mut g = block::gram(run.n, v, c, &cols, w, c, &cols, run.par);
    run.allreduce_s(&mut g)?;
    Ok(g)
}

/// `(G + G^H) / 2`.
fn herm<S: Scalar>(g: &mut [S], c: usize) {
    for i in 0..c {
        for j in 0..i {
            let v = (g[i * c + j] + g[j * c + i].conj()).mul_real(0.5);
            g[i * c + j] = v;
            g[j * c + i] = v.conj();
        }
        g[i * c + i] = S::from_real(g[i * c + i].re());
    }
}

/// `V C` for a `c x d` matrix `C` (new storage, `d` columns).
fn times<S: Scalar>(n: usize, v: &[S], c: usize, m: &[S], d: usize, par: bool) -> Vec<S> {
    let mut out = vec![S::zero(); n * d];
    let vc: Vec<usize> = (0..c).collect();
    let oc: Vec<usize> = (0..d).collect();
    block::mul_into(&mut out, d, &oc, v, c, &vc, m, par);
    out
}

/// The three blocks `V, AV, BV` that move together (`c` columns each, row-major).
struct Trio<S> {
    v: Vec<S>,
    av: Vec<S>,
    bv: Vec<S>,
    c: usize,
}

impl<S: Scalar> Trio<S> {
    fn empty() -> Self {
        Self {
            v: Vec::new(),
            av: Vec::new(),
            bv: Vec::new(),
            c: 0,
        }
    }

    fn apply(&mut self, n: usize, m: &[S], d: usize, par: bool) {
        self.v = times(n, &self.v, self.c, m, d, par);
        self.av = times(n, &self.av, self.c, m, d, par);
        self.bv = times(n, &self.bv, self.c, m, d, par);
        self.c = d;
    }

    /// `[self | o]`.
    fn concat(&self, n: usize, o: &Self, par: bool) -> Self {
        let d = self.c + o.c;
        let mut out = Self {
            v: vec![S::zero(); n * d],
            av: vec![S::zero(); n * d],
            bv: vec![S::zero(); n * d],
            c: d,
        };
        let a: Vec<usize> = (0..self.c).collect();
        let b: Vec<usize> = (self.c..d).collect();
        let bo: Vec<usize> = (0..o.c).collect();
        for (dst, x, y) in [
            (&mut out.v, &self.v, &o.v),
            (&mut out.av, &self.av, &o.av),
            (&mut out.bv, &self.bv, &o.bv),
        ] {
            block::copy_cols(dst, d, &a, x, self.c, &a, par);
            block::copy_cols(dst, d, &b, y, o.c, &bo, par);
        }
        out
    }
}

/// SVQB: `V <- V D U_k Lambda_k^{-1/2}` with `D G D = U Lambda U^H`, `G = V^H B V`, `D = diag(G)^{-1/2}`, keeping
/// `Lambda_i > drop max Lambda`. Returns the number of dropped columns.
fn svqb<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    t: &mut Trio<S>,
    drop: f64,
) -> Result<usize, SolverError<E, EigenFailure>> {
    let c = t.c;
    let _ph = crate::comm::profile::enter("lobpcg.svqb");
    if c == 0 {
        return Ok(0);
    }
    let g = gram_full(run, &t.v, &t.bv, c)?;
    svqb_with(run, t, g, drop)
}

/// SVQB of `t` with its (reduced, not yet Hermitian-symmetrised) `B`-Gram `g` given.
fn svqb_with<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    t: &mut Trio<S>,
    mut g: Vec<S>,
    drop: f64,
) -> Result<usize, SolverError<E, EigenFailure>> {
    let c = t.c;
    herm(&mut g, c);
    let dmax = (0..c).map(|i| g[i * c + i].re()).fold(0.0f64, f64::max);
    let d: Vec<f64> = (0..c)
        .map(|i| {
            let v = g[i * c + i].re();
            if v > UNIT_ROUNDOFF * dmax && v > 0.0 {
                1.0 / v.sqrt()
            } else {
                0.0
            }
        })
        .collect();
    for i in 0..c {
        for j in 0..c {
            g[i * c + j] = g[i * c + j].mul_real(d[i] * d[j]);
        }
    }
    let (lam, u) = eigh_rep::<S, E>(&g, c, "LOBPCG: SVQB Gram", &mut run.counts.eigh_retries)?;
    let lmax = lam.iter().fold(0.0f64, |m, &l| m.max(l));
    let keep: Vec<usize> = (0..c)
        .filter(|&i| lmax > 0.0 && lam[i] > drop * lmax)
        .collect();
    let k = keep.len();
    let mut m = vec![S::zero(); c * k];
    for r in 0..c {
        for (q, &i) in keep.iter().enumerate() {
            m[r * k + q] = u[r * c + i].mul_real(d[r] / lam[i].sqrt());
        }
    }
    t.apply(run.n, &m, k, run.par);
    let dropped = c - k;
    run.counts.svqb_dropped += dropped as u64;
    Ok(dropped)
}

/// `Q <- Q - X (X^H B Q)` (with `AQ`, `BQ` alike), twice.
fn orth_against<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    q: &mut Trio<S>,
    x: &Trio<S>,
) -> Result<(), SolverError<E, EigenFailure>> {
    if q.c == 0 || x.c == 0 {
        return Ok(());
    }
    let _ph = crate::comm::profile::enter("lobpcg.orth_against");
    let xc: Vec<usize> = (0..x.c).collect();
    let qc: Vec<usize> = (0..q.c).collect();
    for _ in 0..2 {
        let mut g = block::gram(run.n, &x.v, x.c, &xc, &q.bv, q.c, &qc, run.par);
        run.allreduce_s(&mut g)?;
        block::sub_mul(&mut q.v, q.c, &qc, &x.v, x.c, &xc, &g, run.par);
        block::sub_mul(&mut q.av, q.c, &qc, &x.av, x.c, &xc, &g, run.par);
        block::sub_mul(&mut q.bv, q.c, &qc, &x.bv, x.c, &xc, &g, run.par);
    }
    Ok(())
}

/// Fused [`orth_against`] (one pass) and [`svqb`] (S1-PERF-GRAM1, `LobpcgOpts::fused`): one all-reduce of
/// `[X^H B Q ; Q^H B Q]`, then `Q <- Q - X G` and SVQB with the Gram `Q^H B Q - G^H G` of the updated block (exact
/// in exact arithmetic for a `B`-orthonormal `X`). LOBPCG's `Q = [W | P]` is already `B`-orthogonal to `X` up to
/// round-off (W by [`pre_orth`], P by construction), so `G` is small and the correction does not cancel; the measured
/// orthonormality check before the Rayleigh-Ritz stays as the guard. Returns the number of dropped columns.
fn orth_svqb_fused<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    q: &mut Trio<S>,
    x: &Trio<S>,
    drop: f64,
) -> Result<usize, SolverError<E, EigenFailure>> {
    if x.c == 0 {
        return svqb(run, q, drop);
    }
    let _ph = crate::comm::profile::enter("lobpcg.orth_svqb");
    let c = q.c;
    if c == 0 {
        return Ok(0);
    }
    let xc: Vec<usize> = (0..x.c).collect();
    let qc: Vec<usize> = (0..c).collect();
    let mut buf = block::gram(run.n, &x.v, x.c, &xc, &q.bv, c, &qc, run.par);
    let nx = buf.len();
    buf.extend(block::gram(run.n, &q.v, c, &qc, &q.bv, c, &qc, run.par));
    run.allreduce_s(&mut buf)?;
    let mut gq = buf.split_off(nx);
    let gx = buf;
    block::sub_mul(&mut q.v, c, &qc, &x.v, x.c, &xc, &gx, run.par);
    block::sub_mul(&mut q.av, c, &qc, &x.av, x.c, &xc, &gx, run.par);
    block::sub_mul(&mut q.bv, c, &qc, &x.bv, x.c, &xc, &gx, run.par);
    for i in 0..c {
        for j in 0..c {
            let mut s0 = S::zero();
            for k in 0..x.c {
                s0 += gx[k * c + i].conj() * gx[k * c + j];
            }
            gq[i * c + j] -= s0;
        }
    }
    svqb_with(run, q, gq, drop)
}

/// Before its products: `W <- W - X ((BX)^H W)` twice (`B`-orthogonal to `X`, coefficients from the stored `BX`), then
/// unit Euclidean columns. `A` and `B` are then applied to this `W` explicitly, so the later orthogonalisation of
/// `[W | P]` against `X` only removes round-off and SVQB never rescales a small remainder of the implicit products
/// (the instability of Hetmaniuk and Lehoucq 2006, Duersch et al. 2018 §3).
fn pre_orth<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    w: &mut [S],
    na: usize,
    x: &Trio<S>,
    fused: bool,
) -> Result<(), SolverError<E, EigenFailure>> {
    let xc: Vec<usize> = (0..x.c).collect();
    let wc: Vec<usize> = (0..na).collect();
    let _ph = crate::comm::profile::enter("lobpcg.pre_orth");
    let nr = if fused && x.c > 0 {
        // B = I: pass 2 reduces X^H w and |w|^2 together and |w - X g|^2 = |w|^2 - |g|^2 (X orthonormal); a
        // column that loses more than half its digits to the subtraction is re-normed with one more all-reduce
        let mut g = block::gram(run.n, &x.bv, x.c, &xc, w, na, &wc, run.par);
        run.allreduce_s(&mut g)?;
        block::sub_mul(w, na, &wc, &x.v, x.c, &xc, &g, run.par);
        let mut g = block::gram(run.n, &x.bv, x.c, &xc, w, na, &wc, run.par);
        let ng = g.len();
        let mut buf: Vec<S> = std::mem::take(&mut g);
        buf.extend(
            block::col_norms2(run.n, w, na, run.par)
                .into_iter()
                .map(S::from_real),
        );
        run.allreduce_s(&mut buf)?;
        let n1: Vec<f64> = buf[ng..].iter().map(|v| v.re()).collect();
        buf.truncate(ng);
        block::sub_mul(w, na, &wc, &x.v, x.c, &xc, &buf, run.par);
        let mut nr: Vec<f64> = (0..na)
            .map(|j| n1[j] - (0..x.c).map(|k| buf[k * na + j].abs2()).sum::<f64>())
            .collect();
        if nr
            .iter()
            .zip(&n1)
            .any(|(&v, &u)| v.is_nan() || v <= 1e-8 * u)
        {
            nr = block::col_norms2(run.n, w, na, run.par);
            run.allreduce(&mut nr)?;
        }
        nr
    } else {
        for _ in 0..2 {
            let mut g = block::gram(run.n, &x.bv, x.c, &xc, w, na, &wc, run.par);
            run.allreduce_s(&mut g)?;
            block::sub_mul(w, na, &wc, &x.v, x.c, &xc, &g, run.par);
        }
        let mut nr = block::col_norms2(run.n, w, na, run.par);
        run.allreduce(&mut nr)?;
        nr
    };
    let inv: Vec<f64> = nr
        .iter()
        .map(|&v| {
            if v > 0.0 && v.is_finite() {
                1.0 / v.sqrt()
            } else {
                0.0
            }
        })
        .collect();
    block::for_rows(w, na, run.par, |_, row| {
        for (v, &s) in row.iter_mut().zip(&inv) {
            *v = v.mul_real(s);
        }
    });
    Ok(())
}

/// Rayleigh-Ritz of a `B`-orthonormal block alone: `H = X^H AX`, `eigh`, rotate `X, AX, BX`.
fn rayleigh_ritz_trio<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    x: &mut Trio<S>,
) -> Result<Vec<f64>, SolverError<E, EigenFailure>> {
    let t = std::time::Instant::now();
    let c = x.c;
    let _ph = crate::comm::profile::enter("lobpcg.rr_x");
    let mut h = gram_full(run, &x.v, &x.av, c)?;
    herm(&mut h, c);
    let (lam, z) = eigh_rep::<S, E>(&h, c, "LOBPCG: Rayleigh-Ritz", &mut run.counts.eigh_retries)?;
    x.apply(run.n, &z, c, run.par);
    run.tm.rr += t.elapsed().as_secs_f64();
    Ok(lam)
}

/// The coefficients (`cs x kp`, row-major) of the new `P` in `S = [X | Q]` for the active columns `act`
/// (Hetmaniuk and Lehoucq 2006): an orthonormal basis of `span{[Z_X; 0], [0; Z_Q]}` (columns `act`; `Z_X`, `Z_Q` the
/// `X` and `Q` rows of `Zb = Z[:, :b]`) orthogonal to `Zb`. With `Z_Q^H Z_Q = V diag(s^2) V^H`, direction `i` is
/// `[Z_X v_i (s_i / c_i); -Z_Q v_i (c_i / s_i)]` with `s_i = ||Z_Q v_i||`, `c_i = ||Z_X v_i||`: unit norm and
/// orthogonal to `Zb` by construction, computed without the squared Gram of the complement, so a converging column
/// (a small update `s_i`) keeps an accurate direction. Then projected against all of `Zb` twice and normalised.
/// Directions with `s_i^2 <= max(64 u max s^2, 1e-20)` (noise) are left out, so `kp <= act.len()`. The implicit
/// products of `P = S C` carry no amplified error: `C` is orthonormal and `S` is `B`-orthonormal. `retries` counts
/// the eigh retries.
fn p_coefficients<S: Scalar>(
    zb: &[S],
    cs: usize,
    b: usize,
    act: &[usize],
    retries: &mut u64,
) -> (Vec<S>, usize) {
    let na = act.len();
    let qn = cs.saturating_sub(b);
    if na == 0 || qn == 0 {
        return (Vec::new(), 0);
    }
    // G_Q = Z_Q[:, act]^H Z_Q[:, act]
    let mut gq = vec![S::zero(); na * na];
    for r in b..cs {
        for (p, &i) in act.iter().enumerate() {
            let zi = zb[r * b + i].conj();
            for (q, &j) in act.iter().enumerate() {
                gq[p * na + q] += zi * zb[r * b + j];
            }
        }
    }
    herm(&mut gq, na);
    let Ok((s2, v)) = eigh_rep::<S, std::convert::Infallible>(&gq, na, "LOBPCG: P basis", retries)
    else {
        return (Vec::new(), 0);
    };
    let smax2 = s2.iter().copied().fold(0.0f64, f64::max);
    let floor = (64.0 * UNIT_ROUNDOFF * smax2).max(1e-20);
    let mut out: Vec<Vec<S>> = Vec::new();
    for k in 0..na {
        if s2[k].is_nan() || s2[k] <= floor {
            continue;
        }
        // y = [Z_X v_k; Z_Q v_k]
        let mut y = vec![S::zero(); cs];
        for (r, yr) in y.iter_mut().enumerate() {
            let mut acc = S::zero();
            for (p, &i) in act.iter().enumerate() {
                acc += zb[r * b + i] * v[p * na + k];
            }
            *yr = acc;
        }
        let cn = y[..b].iter().map(|x| x.abs2()).sum::<f64>().sqrt();
        let sn = y[b..].iter().map(|x| x.abs2()).sum::<f64>().sqrt();
        if sn == 0.0 {
            continue;
        }
        let (fx, fq) = if cn > 0.0 {
            (sn / cn, -cn / sn)
        } else {
            (0.0, -1.0 / sn)
        };
        for (r, yr) in y.iter_mut().enumerate() {
            *yr = yr.mul_real(if r < b { fx } else { fq });
        }
        // project out Zb (all columns) twice, then normalise
        for _ in 0..2 {
            let mut g = vec![S::zero(); b];
            for r in 0..cs {
                for (i, gi) in g.iter_mut().enumerate() {
                    *gi += zb[r * b + i].conj() * y[r];
                }
            }
            for (r, yr) in y.iter_mut().enumerate() {
                let mut acc = S::zero();
                for (i, gi) in g.iter().enumerate() {
                    acc += zb[r * b + i] * *gi;
                }
                *yr -= acc;
            }
        }
        let nr = y.iter().map(|x| x.abs2()).sum::<f64>().sqrt();
        if nr.is_nan() || nr <= 0.5 {
            continue;
        }
        y.iter_mut().for_each(|x| *x = x.mul_real(1.0 / nr));
        out.push(y);
    }
    let kp = out.len();
    let mut c = vec![S::zero(); cs * kp];
    for (q, y) in out.iter().enumerate() {
        for r in 0..cs {
            c[r * kp + q] = y[r];
        }
    }
    (c, kp)
}

struct State<S> {
    x: Trio<S>,
    p: Trio<S>,
    theta: Vec<f64>,
    res: Vec<f64>,
    locked: Vec<bool>,
    delta: f64,
    delta_fixed: bool,
    it: u64,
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
    if nev > glob {
        return Err(SolverError::InvalidOpts(
            "eigen: nev exceeds the global length",
        ));
    }
    if p.b_null.is_some() {
        return Err(SolverError::Unsupported(
            "LOBPCG: a null basis of B (with_b_null) is not supported yet; SVQB drops ker B",
        ));
    }
    let needs_lmax = matches!(opts.kernel, Some(KernelTol::RelativeToMax(_)))
        || matches!(opts.tol, ResidualTol::Backward(_));
    if needs_lmax && p.b.is_some() {
        return Err(SolverError::Unsupported(
            "LOBPCG on a pencil: give the kernel threshold and the tolerance as absolute values",
        ));
    }
    let lo = match &opts.method {
        Method::Lobpcg(l) => l.clone(),
        _ => LobpcgOpts::default(),
    };
    let b = opts.block_for().min(glob);
    // lambda_max for the relative forms (standard problems): the Lanczos bound
    let lmax = if needs_lmax {
        Some(lanczos_bound(run, &mut *p.a, 20, opts.seed)?)
    } else {
        None
    };
    // the built-in preconditioner's diagonals
    let mut da = vec![S::zero(); n];
    let mut has_da = p.precond.is_none() && !run.neg && p.a.diagonal(&mut da).is_some();
    let mut db = vec![S::one(); n];
    if has_da
        && let Some(bo) = p.b.as_deref()
        && bo.diagonal(&mut db).is_none()
    {
        has_da = false;
    }
    // every PE needs both diagonals (`Or` of the misses)
    let mut missing = [u64::from(!has_da)];
    run.comm.allreduce_u64(&mut missing, ReduceOp::Or)?;
    let has_da = missing[0] == 0;
    let resumed = start.is_some();
    let (mut st, x0) = match start {
        Some(s) => {
            run.counts = s.counts;
            let c = s.cursor;
            if c.block != b || c.state.len() != n * b {
                return Err(SolverError::InvalidInput(
                    "LOBPCG: the cursor's block does not match the options",
                ));
            }
            (
                State {
                    x: Trio::empty(),
                    p: Trio::empty(),
                    theta: c.theta,
                    res: c.residuals,
                    locked: c.locked,
                    delta: c.delta,
                    delta_fixed: c.ints.first().copied().unwrap_or(0) == 1,
                    it: c.iteration,
                },
                c.state,
            )
        }
        None => {
            let mut x = vec![S::zero(); n * b];
            run.seed_cols(&mut x, b, 0, b, opts.seed);
            (
                State {
                    x: Trio::empty(),
                    p: Trio::empty(),
                    theta: vec![0.0; b],
                    res: vec![f64::INFINITY; b],
                    locked: vec![false; b],
                    delta: lo.shift.unwrap_or(0.0),
                    delta_fixed: lo.shift.is_some(),
                    it: 0,
                },
                x,
            )
        }
    };
    let mut xstate = Some(x0);
    // the global Jacobi maximum for the current delta (its bits, the value): one all-reduce per delta, not per
    // iteration
    let mut dcache: Option<(u64, f64)> = None;
    // a resumed run was at a boundary: its callback ran there already
    let mut skip_ckpt = resumed;
    loop {
        // the boundary: callback (on the X before the refresh), fresh products, SVQB, Rayleigh-Ritz on X, P dropped
        if let Some(x) = xstate.take() {
            let x = if skip_ckpt {
                skip_ckpt = false;
                x
            } else {
                let t0 = std::time::Instant::now();
                let cursor = EigCursor {
                    route: Route::Lobpcg,
                    iteration: st.it,
                    block: b,
                    theta: st.theta.clone(),
                    residuals: st.res.clone(),
                    locked: st.locked.clone(),
                    bounds: (0.0, 0.0),
                    delta: st.delta,
                    ints: vec![st.delta_fixed as u64],
                    floats: Vec::new(),
                    state: x,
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
                cursor.state
            };
            let mut ax = vec![S::zero(); n * b];
            run.ap(&mut *p.a, b, &x, &mut ax)?;
            let bx = match p.b.as_deref_mut() {
                Some(bo) => {
                    let mut y = vec![S::zero(); n * b];
                    run.bp(bo, b, &x, &mut y)?;
                    y
                }
                None => x.clone(),
            };
            st.x = Trio {
                v: x,
                av: ax,
                bv: bx,
                c: b,
            };
            let t0 = std::time::Instant::now();
            let dropped = svqb(run, &mut st.x, lo.svqb_drop)?;
            run.tm.orth += t0.elapsed().as_secs_f64();
            if dropped > 0 {
                return Err(SolverError::Method(EigenFailure::BNotPositive {
                    what: "LOBPCG: the block is B-rank deficient at a boundary",
                }));
            }
            st.theta = rayleigh_ritz_trio(run, &mut st.x)?;
            st.p = Trio::empty();
            if st.it > 0 {
                run.counts.restarts += 1;
            }
        }
        let ne = NormEst {
            a: lmax.unwrap_or_else(|| st.theta.iter().fold(0.0f64, |m, t| m.max(t.abs()))),
            b: 1.0,
        };
        let tols: Vec<f64> = st.theta.iter().map(|&t| tol_of(opts.tol, t, ne)).collect();
        let (res, _) = residuals(run, &st.x.av, &st.x.v, Some(&st.x.bv), &st.theta, b)?;
        st.res = res;
        // the built-in shift, fixed after the first Rayleigh-Ritz past the start
        if !st.delta_fixed && st.it >= 1 {
            // half the gap above the wanted pairs, (theta_{nev+1} - theta_nev) / 2 (1-based)
            let gap = if b > nev {
                (st.theta[nev] - st.theta[nev - 1]) / 2.0
            } else {
                0.0
            };
            st.delta = gap.max(tols[0]);
            st.delta_fixed = true;
        }
        // convergence at half the tolerance (T2), then the fresh verification at the tolerance
        if (0..nev).all(|j| st.res[j] <= 0.5 * tols[j]) {
            let t0 = std::time::Instant::now();
            let mut ax = vec![S::zero(); n * b];
            run.ap(&mut *p.a, b, &st.x.v, &mut ax)?;
            let bx = match p.b.as_deref_mut() {
                Some(bo) => {
                    let mut y = vec![S::zero(); n * b];
                    run.bp(bo, b, &st.x.v, &mut y)?;
                    Some(y)
                }
                None => None,
            };
            let (resf, _) = residuals(run, &ax, &st.x.v, bx.as_deref(), &st.theta, b)?;
            run.tm.verify += t0.elapsed().as_secs_f64();
            if (0..nev).all(|j| resf[j] <= tols[j]) {
                let tau = tau_of(opts.kernel, lmax.unwrap_or(0.0));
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
        // soft locking: converged columns leave W and P
        st.locked = (0..b)
            .map(|j| j < nev && opts.lock_frac > 0.0 && st.res[j] <= opts.lock_frac * tols[j])
            .collect();
        let mut active: Vec<usize> = (0..b).filter(|&j| !st.locked[j]).collect();
        if active.is_empty() {
            active = (0..b).collect();
        }
        let na = active.len();
        // W = T^{-1} (AX - BX Theta) on the active columns
        let mut r = vec![S::zero(); n * na];
        {
            let (ax, bx, th, act) = (&st.x.av, &st.x.bv, &st.theta, &active);
            block::for_rows(&mut r, na, run.par, |i, row| {
                for (q, &j) in act.iter().enumerate() {
                    row[q] = ax[i * b + j] - bx[i * b + j].mul_real(th[j]);
                }
            });
        }
        let mut w = vec![S::zero(); n * na];
        match p.precond.as_deref_mut() {
            Some(t) => run.tp(t, na, &r, &mut w)?,
            None if has_da => {
                let delta = st.delta;
                let dm0 = match dcache {
                    Some((d, m)) if d == delta.to_bits() => m,
                    _ => {
                        let dmax = da
                            .iter()
                            .zip(&db)
                            .map(|(a, b)| (a.re() + delta * b.re()).abs())
                            .fold(0.0f64, f64::max);
                        let mut dm = [dmax];
                        let _ph = crate::comm::profile::enter("precond");
                        super::pencil::max_nonneg(&mut *run.comm, &mut dm)
                            .map_err(SolverError::widen)?;
                        dcache = Some((delta.to_bits(), dm[0]));
                        dm[0]
                    }
                };
                let floor = UNIT_ROUNDOFF * dm0;
                let (dar, dbr, rr) = (&da, &db, &r);
                block::for_rows(&mut w, na, run.par, |i, row| {
                    let d = dar[i].re() + delta * dbr[i].re();
                    let inv = if d.abs() > floor { 1.0 / d.abs() } else { 1.0 };
                    for (q, v) in row.iter_mut().enumerate() {
                        *v = rr[i * na + q].mul_real(inv);
                    }
                });
                run.counts.precond_applies += na as u64;
            }
            None => w.copy_from_slice(&r),
        }
        let t0 = std::time::Instant::now();
        pre_orth(run, &mut w, na, &st.x, lo.fused && p.b.is_none())?;
        run.tm.orth += t0.elapsed().as_secs_f64();
        // A W and B W: the only products of the iteration
        let mut aw = vec![S::zero(); n * na];
        run.ap(&mut *p.a, na, &w, &mut aw)?;
        let bw = match p.b.as_deref_mut() {
            Some(bo) => {
                let mut y = vec![S::zero(); n * na];
                run.bp(bo, na, &w, &mut y)?;
                y
            }
            None => w.clone(),
        };
        let wt = Trio {
            v: w,
            av: aw,
            bv: bw,
            c: na,
        };
        // P on the active columns
        // P (built for this iteration's active columns at the previous one)
        let pa = std::mem::replace(&mut st.p, Trio::empty());
        let t0 = std::time::Instant::now();
        let mut q = wt.concat(n, &pa, run.par);
        if lo.fused {
            orth_svqb_fused(run, &mut q, &st.x, lo.svqb_drop)?;
            orth_svqb_fused(run, &mut q, &st.x, lo.svqb_drop)?;
        } else {
            orth_against(run, &mut q, &st.x)?;
            svqb(run, &mut q, lo.svqb_drop)?;
            orth_against(run, &mut q, &st.x)?;
            svqb(run, &mut q, lo.svqb_drop)?;
        }
        run.tm.orth += t0.elapsed().as_secs_f64();
        // Rayleigh-Ritz on S = [X | Q] (B-orthonormal): the standard eigh of S^H A S
        let t0 = std::time::Instant::now();
        let mut s = st.x.concat(n, &q, run.par);
        // the measured B-orthonormality of S (N5): above 1e-12, SVQB on all of S (the Rayleigh-Ritz depends on the
        // span only) and P is dropped for this step (its coefficients need the X | Q split)
        // S^H B S and S^H A S in one all-reduce (the same bits as two); the A-Gram is dropped if the check
        // re-orthogonalises S
        let mut h_pre: Option<Vec<S>>;
        let split = {
            let _ph = crate::comm::profile::enter("lobpcg.rr_check");
            let c0 = s.c;
            let cols: Vec<usize> = (0..c0).collect();
            let mut gs = block::gram(n, &s.v, c0, &cols, &s.bv, c0, &cols, run.par);
            let ns = gs.len();
            gs.extend(block::gram(n, &s.v, c0, &cols, &s.av, c0, &cols, run.par));
            run.allreduce_s(&mut gs)?;
            h_pre = Some(gs.split_off(ns));
            herm(&mut gs, c0);
            let mut dev = 0.0f64;
            for i in 0..c0 {
                for j in 0..c0 {
                    let id = if i == j { S::one() } else { S::zero() };
                    dev = dev.max((gs[i * c0 + j] - id).abs());
                }
            }
            if dev > 1e-12 {
                run.counts.reorth += 1;
                h_pre = None;
                svqb(run, &mut s, lo.svqb_drop)?;
                svqb(run, &mut s, lo.svqb_drop)?;
                if s.c < b {
                    return Err(SolverError::Method(EigenFailure::BNotPositive {
                        what: "LOBPCG: the search space lost rank below the block size",
                    }));
                }
                false
            } else {
                true
            }
        };
        let cs = s.c;
        let ph_rr = crate::comm::profile::enter("lobpcg.rr");
        let mut h = match h_pre.take() {
            Some(h) => h,
            None => gram_full(run, &s.v, &s.av, cs)?,
        };
        herm(&mut h, cs);
        let (lam, z) = eigh_rep::<S, _>(
            &h,
            cs,
            "LOBPCG: Rayleigh-Ritz",
            &mut run.counts.eigh_retries,
        )?;
        // X <- S Z[:, :b]; P <- S C_P with C_P an orthonormal basis of span{[Z_X; 0], [0; Z_Q]} orthogonal to
        // Z[:, :b] (Hetmaniuk and Lehoucq 2006): P is B-orthonormal and B-orthogonal to the new X by construction,
        // so the next orthogonalisation removes only round-off from the implicit AP, BP.
        let mut zb = vec![S::zero(); cs * b];
        for r in 0..cs {
            zb[r * b..(r + 1) * b].copy_from_slice(&z[r * cs..r * cs + b]);
        }
        let (cp, kp) = if split {
            p_coefficients(&zb, cs, b, &active, &mut run.counts.eigh_retries)
        } else {
            (Vec::new(), 0)
        };
        let pt = Trio {
            v: times(n, &s.v, cs, &cp, kp, run.par),
            av: times(n, &s.av, cs, &cp, kp, run.par),
            bv: times(n, &s.bv, cs, &cp, kp, run.par),
            c: kp,
        };
        drop(q);
        s.apply(n, &zb, b, run.par);
        st.x = s;
        st.p = pt;
        st.theta = lam[..b].to_vec();
        drop(ph_rr);
        run.tm.rr += t0.elapsed().as_secs_f64();
        st.it += 1;
        run.counts.iterations = st.it;
        if st.it % lo.ckpt_every == 0 {
            xstate = Some(std::mem::take(&mut st.x.v));
        }
    }
}

fn finish<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    opts: &EigOpts,
    st: State<S>,
    resf: Vec<f64>,
    tau: Option<f64>,
    ne: NormEst,
) -> Result<EigResult<S>, SolverError<E, EigenFailure>> {
    let nev = opts.nev;
    let b = st.x.c;
    let sgn = if run.neg { -1.0 } else { 1.0 };
    let values: Vec<f64> = st.theta[..nev].iter().map(|v| sgn * v).collect();
    let residuals = resf[..nev].to_vec();
    let (kernel_dim, kernel_margin) = kernel_stats(&values, &residuals, tau);
    run.counts.locked = st.locked.iter().filter(|&&l| l).count() as u64;
    run.counts.block = b as u64;
    run.counts.delta = st.delta;
    run.counts.max_residual = residuals.iter().copied().fold(0.0, f64::max);
    let vectors = if opts.want_vectors {
        let mut v = vec![S::zero(); run.n * nev];
        let cols: Vec<usize> = (0..nev).collect();
        block::copy_cols(&mut v, nev, &cols, &st.x.v, b, &cols, run.par);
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
        route: Route::Lobpcg,
        block_ranks: None,
    })
}
