//! Entropy kernels on small Hermitian matrices (local, `f64` results, natural logarithm).
//!
//! Conventions (the S4 convention, stated once):
//!
//! - **Entropy:** `S = -sum lambda ln lambda` over `lambda > 0`, after clipping negative eigenvalues to 0 (`0 ln 0 =
//!   0`); no renormalisation.
//! - **Relative entropy** `D(rho||sigma) = tr rho ln rho - tr rho ln sigma`: with `tau = c_eig d u ||.||_2` for `rho`
//!   and for `sigma` (`u = 2^-53`, `||.||_2` the largest absolute eigenvalue), the numerical kernel of `sigma` is
//!   spanned by its eigenvectors with eigenvalues `<= tau_sigma`. The weight `w = sum_{r_i > tau_rho} r_i
//!   sum_{s_j <= tau_sigma} |<r_i|s_j>|^2`; if `w > tau_w`, `D = +inf`; otherwise the kernel of `sigma` is dropped
//!   from `tr rho ln sigma`, and the sums run over the clipped `r_i > 0`.
//! - **Bregman divergence** (unnormalised positive semidefinite inputs): `D - tr rho + tr sigma`, traces from the
//!   clipped spectra.
//! - **Sector-block split:** `rho = (+)_a B_a (x) 1_{d_a} / d_a`, `p_a = Re tr B_a`, `rho_a = B_a / p_a`,
//!   `S = H(p) + sum_a p_a S(rho_a) + sum_a p_a ln d_a`; an empty block (`p_a = 0`) has `S(rho_a) = 0`.
//!
//! Hermitian inputs are read from the lower triangle (see [`crate::dense`]).

#![forbid(unsafe_code)]

use crate::dense::{
    DenseError, MatRef, UNIT_ROUNDOFF, eigh, eigvalsh, gram_smaller_scaled, mul_pow2, pow2_exp, svd,
};
use crate::scalar::Scalar;

/// `-sum lambda ln lambda` over `lambda > 0` (negatives clipped to 0, `0 ln 0 = 0`), summed in the given order.
pub fn entropy_of_spectrum(lambda: &[f64]) -> f64 {
    let mut s = 0.0f64;
    for &x in lambda {
        if x > 0.0 {
            s -= x * x.ln();
        }
    }
    s
}

/// The von Neumann entropy `S(rho)` of a Hermitian matrix (its eigenvalues by [`eigvalsh`]).
pub fn von_neumann<S: Scalar>(rho: MatRef<'_, S>) -> Result<f64, DenseError> {
    Ok(entropy_of_spectrum(&eigvalsh(rho)?))
}

/// Options of [`relative_entropy`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct RelEntOpts {
    /// Support threshold factor: `tau = c_eig d u ||.||_2` (default 10).
    pub c_eig: f64,
    /// The kernel weight above which `D = +inf` (default `sqrt(u)`).
    pub tau_w: f64,
}

impl Default for RelEntOpts {
    fn default() -> Self {
        Self {
            c_eig: 10.0,
            tau_w: UNIT_ROUNDOFF.sqrt(),
        }
    }
}

impl RelEntOpts {
    /// The defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Set `c_eig`.
    #[must_use]
    pub fn with_c_eig(mut self, v: f64) -> Self {
        self.c_eig = v;
        self
    }
    /// Set `tau_w`.
    #[must_use]
    pub fn with_tau_w(mut self, v: f64) -> Self {
        self.tau_w = v;
        self
    }
    /// Both finite and `>= 0`.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(self.c_eig >= 0.0
            && self.c_eig.is_finite()
            && self.tau_w >= 0.0
            && self.tau_w.is_finite())
        {
            return Err("RelEntOpts: c_eig and tau_w must be finite and non-negative");
        }
        Ok(())
    }
}

/// The result of [`relative_entropy`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct RelEntropy {
    /// `D(rho||sigma)`; `f64::INFINITY` when the support of `rho` is not inside that of `sigma`.
    pub value: f64,
    /// The weight of `rho` on the numerical kernel of `sigma` (the evidence for the decision).
    pub kernel_weight: f64,
    /// The Bregman divergence `D - tr rho + tr sigma` (`+inf` with `value`).
    pub bregman: f64,
}

/// `D(rho||sigma)` and the Bregman divergence (see the [module documentation](self) for the convention).
pub fn relative_entropy<S: Scalar>(
    rho: MatRef<'_, S>,
    sigma: MatRef<'_, S>,
    opts: &RelEntOpts,
) -> Result<RelEntropy, DenseError> {
    opts.validate().map_err(DenseError::InvalidOpts)?;
    let d = rho.rows();
    if sigma.rows() != d || sigma.cols() != d || rho.cols() != d {
        return Err(DenseError::Shape {
            what: "sigma",
            expected: d as u64,
            got: sigma.rows() as u64,
        });
    }
    let (r, qr) = eigh(rho)?;
    let (s, qs) = eigh(sigma)?;
    let amax = |v: &[f64]| v.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    let tr = opts.c_eig * d as f64 * UNIT_ROUNDOFF * amax(&r);
    let ts = opts.c_eig * d as f64 * UNIT_ROUNDOFF * amax(&s);
    let r: Vec<f64> = r.iter().map(|&x| x.max(0.0)).collect();
    let s: Vec<f64> = s.iter().map(|&x| x.max(0.0)).collect();
    // O_ij = |<r_i|s_j>|^2 = |(Qr^H Qs)_ij|^2
    let mut o = vec![0.0f64; d * d];
    for i in 0..d {
        for j in 0..d {
            let mut z = S::zero();
            for k in 0..d {
                z += qr.get(k, i).conj() * qs.get(k, j);
            }
            o[i * d + j] = z.abs2();
        }
    }
    let mut w = 0.0f64;
    for i in 0..d {
        if r[i] > tr {
            for j in 0..d {
                if s[j] <= ts {
                    w += r[i] * o[i * d + j];
                }
            }
        }
    }
    let tr_rho: f64 = r.iter().sum();
    let tr_sigma: f64 = s.iter().sum();
    if w > opts.tau_w {
        return Ok(RelEntropy {
            value: f64::INFINITY,
            kernel_weight: w,
            bregman: f64::INFINITY,
        });
    }
    let mut a = 0.0f64;
    let mut b = 0.0f64;
    for i in 0..d {
        if r[i] > 0.0 {
            a += r[i] * r[i].ln();
            for j in 0..d {
                if s[j] > ts {
                    b += r[i] * o[i * d + j] * s[j].ln();
                }
            }
        }
    }
    let value = a - b;
    Ok(RelEntropy {
        value,
        kernel_weight: w,
        bregman: value - tr_rho + tr_sigma,
    })
}

/// The result of [`block_split`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct BlockSplit {
    /// The sector weights `p_a = Re tr B_a`.
    pub p: Vec<f64>,
    /// `S(rho_a)` (0 for an empty block).
    pub s_blocks: Vec<f64>,
    /// `H(p)`.
    pub h_p: f64,
    /// `sum_a p_a ln d_a`.
    pub a_mean: f64,
    /// `sum_a p_a S(rho_a)`.
    pub s_within: f64,
    /// `H(p) + S_within + A_mean`.
    pub s_total: f64,
}

/// The entropy of a block-diagonal state `(+)_a B_a (x) 1_{d_a} / d_a` (see the [module documentation](self)).
pub fn block_split<S: Scalar>(
    blocks: &[MatRef<'_, S>],
    d: &[u64],
) -> Result<BlockSplit, DenseError> {
    if blocks.len() != d.len() {
        return Err(DenseError::Shape {
            what: "degeneracies",
            expected: blocks.len() as u64,
            got: d.len() as u64,
        });
    }
    if d.contains(&0) {
        return Err(DenseError::InvalidInput("block_split: a degeneracy of 0"));
    }
    let mut p = Vec::with_capacity(blocks.len());
    let mut s_blocks = Vec::with_capacity(blocks.len());
    for b in blocks {
        if b.rows() != b.cols() {
            return Err(DenseError::Shape {
                what: "block columns",
                expected: b.rows() as u64,
                got: b.cols() as u64,
            });
        }
        // before the trace: a NaN on the diagonal would otherwise give p_a = NaN (the `pa < 0` test is false)
        if !b.is_finite() {
            return Err(DenseError::NonFinite {
                what: "block_split block",
            });
        }
        let mut pa = 0.0f64;
        for i in 0..b.rows() {
            pa += b.get(i, i).re();
        }
        if pa < 0.0 {
            return Err(DenseError::InvalidInput(
                "block_split: a block with a negative trace",
            ));
        }
        let sa = if pa > 0.0 {
            let ev: Vec<f64> = eigvalsh(*b)?.iter().map(|&x| x.max(0.0) / pa).collect();
            entropy_of_spectrum(&ev)
        } else {
            0.0
        };
        p.push(pa);
        s_blocks.push(sa);
    }
    let h_p = entropy_of_spectrum(&p);
    let mut a_mean = 0.0f64;
    let mut s_within = 0.0f64;
    for ((&pa, &da), &sa) in p.iter().zip(d).zip(&s_blocks) {
        a_mean += pa * (da as f64).ln();
        s_within += pa * sa;
    }
    Ok(BlockSplit {
        p,
        s_blocks,
        h_p,
        a_mean,
        s_within,
        s_total: h_p + s_within + a_mean,
    })
}

/// How [`state_spectrum`] computes the spectrum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SpectrumMethod {
    /// The eigenvalues of the Gram matrix on the smaller side (as the paper code; default).
    #[default]
    Gram,
    /// The squared singular values of the matrix (one-sided Jacobi): more accurate for tiny eigenvalues.
    Svd,
}

/// The entanglement spectrum of a bipartite pure state given as a matrix `M`: the eigenvalues of `M M^H` or `M^H M`
/// (the smaller side), clipped at 0, **descending**. `M` is scaled by a power of two first (exact; an all-zero `M`
/// gives exact zeros).
pub fn state_spectrum<S: Scalar>(
    m: MatRef<'_, S>,
    method: SpectrumMethod,
) -> Result<Vec<f64>, DenseError> {
    if !m.is_finite() {
        return Err(DenseError::NonFinite {
            what: "state matrix",
        });
    }
    let p = m.rows().min(m.cols());
    let Some(k) = pow2_exp(m.max_word()) else {
        return Ok(vec![0.0; p]);
    };
    // no scaled copy of M: the Gram scales the entries as it reads them; the SVD scales its own working copy
    let mut ev: Vec<f64> = match method {
        SpectrumMethod::Gram => {
            let g = gram_smaller_scaled(m, Some(k));
            let mut v = eigvalsh(g.as_ref())?;
            v.reverse();
            v
        }
        SpectrumMethod::Svd => {
            let opts = crate::dense::SvdOpts::new()
                .with_compute_u(false)
                .with_compute_v(false);
            // sigma(M) = 2^k sigma(2^-k M); square in the scaled range
            svd(m, &opts)?
                .sigma
                .iter()
                .map(|&s| {
                    let t = mul_pow2(s, -k);
                    t * t
                })
                .collect()
        }
    };
    for v in ev.iter_mut() {
        *v = mul_pow2(v.max(0.0), 2 * k);
    }
    Ok(ev)
}
