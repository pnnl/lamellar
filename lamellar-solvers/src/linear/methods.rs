//! Single-reduction CG / COCG (Chronopoulos-Gear), FGMRES(m) and BiCGSTAB. They share the context, the entry
//! checks and the workspace of [`super::solve`].

use super::solve::{Converged, Ctx, LinearOpts, Method, Orth, ensure_ws, entry, givens, nonfinite};
use super::{LinearError, LinearFailure, LinearOperator, Preconditioner};
use crate::comm::Comm;
use crate::error::SolverError;
use crate::kernels::{Host, HostWith, Kernels};
use crate::scalar::Scalar;

fn breakdown<A, M>(what: &'static str, iter: u64) -> LinearError<A, M> {
    SolverError::Method(LinearFailure::Breakdown { what, iter })
}

/// Chronopoulos-Gear PCG (`sym = false`) or COCG (`sym = true`): one all-reduce per iteration of `<r, u>`,
/// `<u, A u>` and `|r|^2` (`u = M^{-1} r`), with `p` and `s = A p` updated by recurrence.
#[allow(clippy::too_many_arguments)]
pub(super) fn cg_sr_impl<S, A, M, C>(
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
    ensure_ws(ws, 5, n);
    let [r, u, w, p, s] = match ws.get_mut(..5) {
        Some([r, u, w, p, s]) => [r, u, w, p, s],
        _ => return Err(SolverError::InvalidInput("workspace")),
    };
    let dot = |x: &[S], y: &[S]| -> S {
        if sym {
            k.local_dotu(x, y, par)
        } else {
            k.local_dot(x, y, par)
        }
    };
    // the real part for CG (Hermitian positive definite A and M): <r, u> and <u, A u> are real
    let fix = |v: S| -> S { if sym { v } else { S::from_real(v.re()) } };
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
    cx.st.counts.rel_res = rnorm / bnorm;
    if rnorm <= target {
        return Ok(Converged {
            rel_res: rnorm / bnorm,
            iters: 0,
        });
    }
    cx.precond(m, r, u)?;
    cx.apply(a, u, w)?;
    let mut v = [dot(r, u), dot(u, w)];
    cx.reduce(&mut v, &mut [])?;
    let (mut gamma, delta) = (fix(v[0]), fix(v[1]));
    if !(gamma.is_finite() && delta.is_finite()) {
        return Err(nonfinite(0));
    }
    if delta.abs2() == 0.0 {
        return Err(breakdown("u^T A u = 0", 1));
    }
    if !sym && delta.re().partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
        return Err(SolverError::Method(LinearFailure::Indefinite { iter: 1 }));
    }
    let mut alpha = gamma / delta;
    k.copy(p, u, par);
    k.copy(s, w, par);
    let mut iter = 0u64;
    while iter < opts.max_iters {
        iter += 1;
        cx.st.counts.iters = iter;
        k.axpy(alpha, p, x, par);
        if opts.true_residual_every > 0 && iter.is_multiple_of(opts.true_residual_every) {
            cx.apply(a, x, r)?;
            k.rsub(b, r, par);
        } else {
            k.axpy(-alpha, s, r, par);
        }
        cx.precond(m, r, u)?;
        cx.apply(a, u, w)?;
        let mut v = [dot(r, u), dot(u, w)];
        let mut nr = [k.local_norm2(r, par)];
        cx.reduce(&mut v, &mut nr)?;
        rnorm = nr[0].sqrt();
        let (gn, delta) = (fix(v[0]), fix(v[1]));
        if !(rnorm.is_finite() && gn.is_finite() && delta.is_finite()) {
            return Err(nonfinite(iter));
        }
        cx.st.counts.rel_res = rnorm / bnorm;
        if rnorm <= target {
            return Ok(Converged {
                rel_res: rnorm / bnorm,
                iters: iter,
            });
        }
        if gamma.abs2() == 0.0 || alpha.abs2() == 0.0 {
            return Err(breakdown("r^T z = 0", iter));
        }
        let beta = gn / gamma;
        // <p, A p> of the new direction, by the recurrence
        let den = delta - beta * gn / alpha;
        if den.abs2() == 0.0 {
            return Err(breakdown("p^T A p = 0", iter));
        }
        if !sym && den.re().partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
            return Err(SolverError::Method(LinearFailure::Indefinite { iter }));
        }
        alpha = fix(gn / den);
        gamma = gn;
        k.xpay(u, beta, p, par);
        k.xpay(w, beta, s, par);
    }
    Err(SolverError::Method(LinearFailure::NotConverged {
        iters: iter,
        rel_res: rnorm / bnorm,
    }))
}

/// Flexible GMRES(m): `Z_j = M^{-1} V_j` kept, `x += Z y`.
pub(super) fn fgmres_impl<S, A, M, C>(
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
    entry(cx, a, m, b, x, opts, Method::Fgmres)?;
    let (n, par, mm) = (a.local_len(), cx.par, opts.restart);
    let k = HostWith(cx.sel);
    // V_0 .. V_m, Z_0 .. Z_{m-1}; the new direction is built and orthogonalized in V_{j+1} itself
    ensure_ws(ws, 2 * mm + 1, n);
    let (v, zs) = ws.split_at_mut(mm + 1);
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
        let mut kk = 0usize;
        for j in 0..mm {
            if iters >= opts.max_iters {
                break;
            }
            iters += 1;
            cx.st.counts.iters = iters;
            cx.precond(m, &v[j], &mut zs[j])?;
            let (vb, vn) = v.split_at_mut(j + 1);
            let Some(w) = vn.first_mut() else {
                return Err(SolverError::InvalidInput("workspace"));
            };
            cx.apply(a, &zs[j], w)?;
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
            if hn == 0.0 || g[j + 1].abs() <= target {
                break;
            }
            k.scale_real(1.0 / hn, w, par);
        }
        for i in (0..kk).rev() {
            let mut s = g[i];
            for l in i + 1..kk {
                s -= h[hix(i, l)] * y[l];
            }
            let d = h[hix(i, i)];
            if d.abs2() == 0.0 {
                return Err(breakdown("singular Hessenberg matrix", iters));
            }
            y[i] = s / d;
        }
        let basis: Vec<&[S]> = zs[..kk].iter().map(|x| x.as_slice()).collect();
        k.add_comb(&basis, &y[..kk], x, par);
    }
}

/// Right-preconditioned BiCGSTAB: `x = M^{-1} x'`, with the shadow residual `r^ = r_0`.
pub(super) fn bicgstab_impl<S, A, M, C>(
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
    entry(cx, a, m, b, x, opts, Method::Bicgstab)?;
    let (n, par) = (a.local_len(), cx.par);
    let k = Host;
    ensure_ws(ws, 7, n);
    let [r, rh, p, v, ph, sh, t] = match ws.get_mut(..7) {
        Some([r, rh, p, v, ph, sh, t]) => [r, rh, p, v, ph, sh, t],
        _ => return Err(SolverError::InvalidInput("workspace")),
    };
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
    cx.st.counts.rel_res = rnorm / bnorm;
    if rnorm <= target {
        return Ok(Converged {
            rel_res: rnorm / bnorm,
            iters: 0,
        });
    }
    k.copy(rh, r, par);
    // <r^, r_0> = |r_0|^2
    let mut rho_new = S::from_real(rnorm * rnorm);
    let (mut rho, mut alpha, mut omega) = (S::one(), S::one(), S::one());
    let mut iter = 0u64;
    while iter < opts.max_iters {
        iter += 1;
        cx.st.counts.iters = iter;
        if rho_new.abs2() == 0.0 {
            return Err(breakdown("<r^, r> = 0", iter));
        }
        if iter == 1 {
            k.copy(p, r, par);
        } else {
            let beta = (rho_new / rho) * (alpha / omega);
            // p = r + beta (p - omega v)
            k.axpy(-omega, v, p, par);
            k.xpay(r, beta, p, par);
        }
        rho = rho_new;
        cx.precond(m, p, ph)?;
        cx.apply(a, ph, v)?;
        let mut sg = [k.local_dot(rh, v, par)];
        cx.reduce(&mut sg, &mut [])?;
        if !sg[0].is_finite() {
            return Err(nonfinite(iter));
        }
        if sg[0].abs2() == 0.0 {
            return Err(breakdown("<r^, A p> = 0", iter));
        }
        alpha = rho / sg[0];
        // s = r - alpha v (in r)
        k.axpy(-alpha, v, r, par);
        cx.precond(m, r, sh)?;
        cx.apply(a, sh, t)?;
        let mut d = [k.local_dot(t, r, par), k.local_dot(t, t, par)];
        let mut ns = [k.local_norm2(r, par)];
        cx.reduce(&mut d, &mut ns)?;
        let snorm = ns[0].sqrt();
        if !(snorm.is_finite() && d[0].is_finite() && d[1].is_finite()) {
            return Err(nonfinite(iter));
        }
        if snorm <= target {
            k.axpy(alpha, ph, x, par);
            cx.st.counts.rel_res = snorm / bnorm;
            return Ok(Converged {
                rel_res: snorm / bnorm,
                iters: iter,
            });
        }
        if d[1].abs2() == 0.0 {
            return Err(breakdown("<t, t> = 0", iter));
        }
        omega = d[0] / d[1];
        k.axpy(alpha, ph, x, par);
        k.axpy(omega, sh, x, par);
        // r = s - omega t
        k.axpy(-omega, t, r, par);
        let mut rr = [k.local_dot(rh, r, par)];
        let mut nr = [k.local_norm2(r, par)];
        cx.reduce(&mut rr, &mut nr)?;
        rnorm = nr[0].sqrt();
        rho_new = rr[0];
        if !(rnorm.is_finite() && rho_new.is_finite()) {
            return Err(nonfinite(iter));
        }
        cx.st.counts.rel_res = rnorm / bnorm;
        if rnorm <= target {
            return Ok(Converged {
                rel_res: rnorm / bnorm,
                iters: iter,
            });
        }
        if omega.abs2() == 0.0 {
            return Err(breakdown("omega = 0", iter));
        }
    }
    Err(SolverError::Method(LinearFailure::NotConverged {
        iters: iter,
        rel_res: rnorm / bnorm,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::solve::LinearSolver;
    use super::*;
    use crate::c64;
    use crate::comm::SerialComm;
    use crate::layout::DistOperator;
    use crate::linear::{CgVariant, Identity, Jacobi, OpProps};
    use std::convert::Infallible;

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
        crate::seed::uniform(43, 0, i) - 0.5
    }

    /// tridiag(-1, 2 + d_i, -1) with a seeded d_i in [0, 0.5]: SPD, kappa below 4 (n + 1)^2 / pi^2.
    fn spd(n: usize) -> Vec<f64> {
        let mut a = vec![0.0; n * n];
        for i in 0..n {
            a[i * n + i] = 2.0 + 0.5 * (u(i as u64) + 0.5);
            if i > 0 {
                a[i * n + i - 1] = -1.0;
                a[(i - 1) * n + i] = -1.0;
            }
        }
        a
    }

    fn rel_err<S: Scalar>(x: &[S], xs: &[S]) -> f64 {
        let e: f64 = x.iter().zip(xs).map(|(a, b)| (*a - *b).abs2()).sum();
        let n: f64 = xs.iter().map(|a| a.abs2()).sum();
        (e / n).sqrt()
    }

    /// Single-reduction CG against the known solution of an SPD system, plain and Jacobi-preconditioned: the error is
    /// below 2 kappa rtol (the factor 2 for the recurrence residual's drift from the true one). One reduction per
    /// iteration, against two for classic CG; the iteration counts agree to within 2 (the same Krylov space, other
    /// rounding).
    #[test]
    fn single_reduction_cg_against_known_solution() {
        let n = 60;
        let mut op = Dense {
            n,
            a: spd(n),
            props: OpProps::SPD,
        };
        let xs: Vec<f64> = (0..n as u64).map(u).collect();
        let mut b = vec![0.0; n];
        op.apply(&xs, &mut b).unwrap();
        let kappa = 4.0 * (n as f64 + 1.0).powi(2) / std::f64::consts::PI.powi(2);
        for jac in [false, true] {
            let mut its = Vec::new();
            for v in [CgVariant::Classic, CgVariant::SingleReduction] {
                let mut opts = LinearOpts::new(1e-12, 500);
                opts.cg = v;
                let mut x = vec![0.0; n];
                let o = if jac {
                    let mut m = Jacobi::new(&op).unwrap();
                    LinearSolver::new(Method::Cg, opts).unwrap().solve(
                        &mut op,
                        &mut m,
                        &mut SerialComm,
                        &b,
                        &mut x,
                    )
                } else {
                    let mut m = Identity::new(&op);
                    LinearSolver::new(Method::Cg, opts).unwrap().solve(
                        &mut op,
                        &mut m,
                        &mut SerialComm,
                        &b,
                        &mut x,
                    )
                }
                .unwrap();
                let err = rel_err(&x, &xs);
                assert!(err <= 2.0 * kappa * 1e-12, "{v:?} jacobi={jac}: {err:e}");
                let c = &o.stats.counts;
                if v == CgVariant::SingleReduction {
                    // the initial norms, the initial <r,u>,<u,Au>, then one per iteration
                    assert_eq!(c.reductions, 2 + c.iters, "{v:?}");
                }
                its.push(c.iters);
            }
            assert!(its[0].abs_diff(its[1]) <= 2, "{its:?}");
        }
    }

    /// FGMRES with a preconditioner that changes every application (a damped Jacobi whose weight cycles), which
    /// GMRES refuses, against the known solution of a nonsymmetric system; bound kappa rtol with kappa < 2000 (the
    /// matrix is close to the SPD one, as in the GMRES test). BiCGSTAB on the same system with fixed Jacobi.
    #[test]
    fn fgmres_and_bicgstab_nonsymmetric() {
        let n = 50;
        let mut a = spd(n);
        for i in 1..n {
            a[i * n + i - 1] -= 0.4;
            a[(i - 1) * n + i] += 0.4;
        }
        let mut op = Dense {
            n,
            a,
            props: OpProps::GENERAL.with_real(true),
        };
        let xs: Vec<f64> = (0..n as u64).map(|i| u(i + 7)).collect();
        let mut b = vec![0.0; n];
        op.apply(&xs, &mut b).unwrap();
        struct Varying {
            d: Vec<f64>,
            calls: u64,
        }
        impl DistOperator for Varying {
            fn global_len(&self) -> u64 {
                self.d.len() as u64
            }
            fn local_range(&self) -> std::ops::Range<u64> {
                0..self.d.len() as u64
            }
        }
        impl Preconditioner<f64> for Varying {
            type Error = Infallible;
            fn apply_inv(&mut self, r: &[f64], z: &mut [f64]) -> Result<(), Infallible> {
                self.calls += 1;
                let w = 0.5 + 0.25 * (self.calls % 3) as f64;
                for i in 0..r.len() {
                    z[i] = w * r[i] / self.d[i];
                }
                Ok(())
            }
            fn is_fixed(&self) -> bool {
                false
            }
        }
        let d: Vec<f64> = (0..n).map(|i| op.a[i * n + i]).collect();
        for restart in [5, 50] {
            let opts = LinearOpts::new(1e-11, 5000).with_restart(restart);
            let mut m = Varying {
                d: d.clone(),
                calls: 0,
            };
            let mut x = vec![0.0; n];
            let o =
                crate::linear::fgmres(&mut op, &mut m, &mut SerialComm, &b, &mut x, &opts).unwrap();
            assert!(rel_err(&x, &xs) <= 2000.0 * 1e-11, "fgmres m={restart}");
            assert!(o.result.rel_res <= 1e-11);
            let mut x = vec![0.0; n];
            assert!(matches!(
                crate::linear::gmres(&mut op, &mut m, &mut SerialComm, &b, &mut x, &opts),
                Err(SolverError::InvalidInput(_))
            ));
        }
        for jac in [false, true] {
            let opts = LinearOpts::new(1e-11, 500);
            let mut x = vec![0.0; n];
            let o = if jac {
                let mut m = Jacobi::new(&op).unwrap();
                crate::linear::bicgstab(&mut op, &mut m, &mut SerialComm, &b, &mut x, &opts)
            } else {
                let mut m = Identity::new(&op);
                crate::linear::bicgstab(&mut op, &mut m, &mut SerialComm, &b, &mut x, &opts)
            }
            .unwrap();
            // BiCGSTAB's stopping test is on the recurrence residual: factor 2 as for CG
            assert!(
                rel_err(&x, &xs) <= 2.0 * 2000.0 * 1e-11,
                "bicgstab jacobi={jac}"
            );
            assert!(o.result.iters > 0);
        }
    }

    /// BiCGSTAB and FGMRES on a complex non-Hermitian system (I + i tau H plus a skew part) against a dense solve
    /// computed by GMRES at rtol 1e-14; bound 10 kappa rtol with kappa below 10 (|tau H| <= 3.2).
    #[test]
    fn complex_general() {
        let n = 40;
        let h = spd(n);
        let tau = 0.7;
        let a: Vec<c64> = (0..n * n)
            .map(|k| {
                let (i, j) = (k / n, k % n);
                let skew = if j == i + 1 {
                    0.2
                } else if i == j + 1 {
                    -0.2
                } else {
                    0.0
                };
                c64::new(if i == j { 1.0 } else { skew }, tau * h[k])
            })
            .collect();
        let mut op = Dense {
            n,
            a,
            props: OpProps::GENERAL,
        };
        let b: Vec<c64> = (0..n as u64).map(|i| c64::new(u(i), u(i + 500))).collect();
        let mut xref = vec![c64::new(0.0, 0.0); n];
        let mut m = Identity::new(&op);
        let _ = crate::linear::gmres(
            &mut op,
            &mut m,
            &mut SerialComm,
            &b,
            &mut xref,
            &LinearOpts::new(1e-14, 400),
        )
        .unwrap();
        for method in [Method::Bicgstab, Method::Fgmres] {
            let mut x = vec![c64::new(0.0, 0.0); n];
            let mut m = Jacobi::new(&op).unwrap();
            let _ = LinearSolver::new(method, LinearOpts::new(1e-12, 400))
                .unwrap()
                .solve(&mut op, &mut m, &mut SerialComm, &b, &mut x)
                .unwrap();
            let err = rel_err(&x, &xref);
            assert!(err <= 10.0 * 10.0 * 1e-12, "{method:?}: {err:e}");
        }
    }
}
