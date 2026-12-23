//! Rayleigh-Ritz, residuals, clusters and the growth guard, shared by the methods.

#![forbid(unsafe_code)]

use super::block;
use super::{EigenFailure, Run};
use crate::comm::Comm;
use crate::dense::{DenseError, MatRef, eigh};
use crate::error::SolverError;
use crate::scalar::Scalar;

/// The cluster rule (N8): consecutive values with `|theta_{i+1} - theta_i| <= CLUSTER * max(rho_i, tol_i)` are one
/// cluster (the oracle's `CLUSTER * eta_std`).
pub(crate) const CLUSTER: f64 = 10.0;

/// `eigh` of a replicated Hermitian `d x d` matrix (row-major): ascending values and the eigenvectors as the columns
/// of a row-major `d x d` matrix. A non-finite input is `NonFinite` (every PE alike: the input is replicated).
/// `retries` counts the `H + sigma I` retries (`EigCounts::eigh_retries` inside a solve).
pub(crate) fn eigh_rep<S: Scalar, E>(
    h: &[S],
    d: usize,
    what: &'static str,
    retries: &mut u64,
) -> Result<(Vec<f64>, Vec<S>), SolverError<E, EigenFailure>> {
    if !h.iter().all(|v| v.is_finite()) {
        return Err(SolverError::Method(EigenFailure::NonFinite { what }));
    }
    if d == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let m = MatRef::from_slice(d, d, h).map_err(|e| SolverError::Method(EigenFailure::Dense(e)))?;
    let (v, z) = match eigh(m) {
        Ok(r) => r,
        // Last-resort guard, not expected to fire: since the xSTEQR port with its Jacobi fallback (S4-EIGH2) the S1
        // oracle needs no retry (eigh_retries 0 on every case, syn_degkernel_r16k included). A debug build asserts
        // that; a release build retries once on `H + sigma I` (`sigma` the max absolute row sum; the values move by
        // O(u sigma), the accuracy `eigh` gives anyway) and counts it in `EigCounts::eigh_retries`. Deterministic:
        // every PE has the same `H`, so every PE takes this path. A second failure is returned.
        Err(DenseError::Tridiag(e)) => {
            debug_assert!(
                false,
                "{what}: dense::eigh failed ({e:?}); H + sigma I retry"
            );
            *retries += 1;
            let sigma = (0..d)
                .map(|r| h[r * d..(r + 1) * d].iter().map(|x| x.abs()).sum::<f64>())
                .fold(0.0f64, f64::max);
            let mut hs = h.to_vec();
            for r in 0..d {
                hs[r * d + r] += S::from_real(sigma);
            }
            let ms = MatRef::from_slice(d, d, &hs)
                .map_err(|e| SolverError::Method(EigenFailure::Dense(e)))?;
            let (v, z) = eigh(ms).map_err(|e| SolverError::Method(EigenFailure::Dense(e)))?;
            (v.into_iter().map(|x| x - sigma).collect(), z)
        }
        Err(e) => return Err(SolverError::Method(EigenFailure::Dense(e))),
    };
    Ok((v, z.into_vec()))
}

/// The Rayleigh-Ritz of an orthonormal block: `H = X^H (AX)` (packed lower triangle, one all-reduce), `eigh`
/// redundantly on every PE, then `X <- X Z` and `AX <- (AX) Z` in place (and `others`, rotated alike). Returns the
/// Ritz values (ascending).
pub(crate) fn rayleigh_ritz<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    x: &mut [S],
    ax: &mut [S],
    b: usize,
) -> Result<Vec<f64>, SolverError<E, EigenFailure>> {
    let _ph = crate::comm::profile::enter("rr");
    let t = std::time::Instant::now();
    let mut h = block::gram_lower(run.n, x, ax, b, run.par);
    run.allreduce_s(&mut h)?;
    let full = block::unpack_lower(&h, b);
    let (theta, z) = eigh_rep(
        &full,
        b,
        "Rayleigh-Ritz matrix",
        &mut run.counts.eigh_retries,
    )?;
    block::rotate(x, b, &z, b, run.par);
    block::rotate(ax, b, &z, b, run.par);
    run.tm.rr += t.elapsed().as_secs_f64();
    Ok(theta)
}

/// Column residual norms `||A x_j - theta_j (B) x_j||` and the drift `max_j | ||x_j||^2 - 1 |` (Euclidean; `None`
/// for `B`-orthonormal blocks, where the caller monitors the `B`-Gram instead), in one all-reduce of `2 b` words. A
/// non-finite value is `NonFinite` on every PE.
pub(crate) fn residuals<S: Scalar, C: Comm + ?Sized, E>(
    run: &mut Run<'_, C>,
    ax: &[S],
    x: &[S],
    bx: Option<&[S]>,
    theta: &[f64],
    b: usize,
) -> Result<(Vec<f64>, f64), SolverError<E, EigenFailure>> {
    let _ph = crate::comm::profile::enter("residuals");
    let mut w = block::resid_norms(run.n, ax, x, bx, theta, b, run.par);
    run.allreduce(&mut w)?;
    if !w.iter().all(|v| v.is_finite()) {
        return Err(SolverError::Method(EigenFailure::NonFinite {
            what: "residual norms",
        }));
    }
    let res: Vec<f64> = w[..b].iter().map(|v| v.max(0.0).sqrt()).collect();
    let drift = w[b..].iter().map(|v| (v - 1.0).abs()).fold(0.0, f64::max);
    Ok((res, drift))
}

/// The last index of the cluster that contains index `i` (N8 rule).
pub(crate) fn cluster_end(theta: &[f64], rho: &[f64], tols: &[f64], i: usize) -> usize {
    let mut e = i;
    while e + 1 < theta.len() {
        let sep = CLUSTER * rho[e].max(tols[e]).max(rho[e + 1]);
        if (theta[e + 1] - theta[e]).abs() <= sep {
            e += 1;
        } else {
            break;
        }
    }
    e
}

/// The first index of the cluster that contains index `i`.
pub(crate) fn cluster_start(theta: &[f64], rho: &[f64], tols: &[f64], i: usize) -> usize {
    let mut s = i;
    while s > 0 {
        let sep = CLUSTER * rho[s].max(tols[s]).max(rho[s - 1]);
        if (theta[s] - theta[s - 1]).abs() <= sep {
            s -= 1;
        } else {
            break;
        }
    }
    s
}

/// The growth guard (§2 Q5): `Some(size)` when the kernel (`#{theta <= tau}`) or the cluster that contains
/// `theta_nev` reaches `b - g / 2` (the block can no longer separate it from the unwanted part with a margin). The
/// cluster here is the tolerance-level one (`|theta_{i+1} - theta_i| <= CLUSTER tol_i`): unconverged Ritz values
/// with large residuals do not trigger growth.
pub(crate) fn needs_growth(
    theta: &[f64],
    tols: &[f64],
    nev: usize,
    b: usize,
    g: usize,
    tau: Option<f64>,
) -> Option<usize> {
    let lim = b.saturating_sub(g / 2).max(nev + 1);
    if let Some(t) = tau {
        let k = theta.iter().filter(|&&v| v <= t).count();
        if k >= lim {
            return Some(k);
        }
    }
    let e = cluster_end(theta, tols, tols, nev - 1);
    if e + 1 >= lim {
        let s = cluster_start(theta, tols, tols, nev - 1);
        return Some(e + 1 - s);
    }
    None
}
