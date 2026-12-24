//! Krylov (Lanczos) propagation of `psi(t) = exp(-i t H) psi(0)` and `psi(t) = exp(-t A) psi(0)`.
//!
//! # Method
//!
//! One step from time `t`, with `beta_0 = |psi|` and `V_0 = psi / beta_0`:
//!
//! 1. Lanczos with reorthogonalization ([`Reorth`]) builds `V_0 .. V_{mm-1}` and the tridiagonal `T` (`alpha_j` on
//!    the diagonal, `beta_j` off it), `mm <= m`. `beta_m` is the norm of the last residual (0 after a lucky
//!    breakdown, which ends the basis early: the step is then exact).
//! 2. `T = U diag(lambda) U^T` by a [`SymTridiagEigen`] (default [`ImplicitQl`]).
//! 3. Coefficients for a sub-step `tau`: `c(tau) = U f(tau, lambda) U^T e_1`, with `f = exp(-i tau lambda)`
//!    ([`Evolution::Unitary`]) or `exp(-tau lambda)` ([`Evolution::Diffusive`]).
//! 4. Error estimate `err(tau) = beta_0 * beta_m * |c_{mm-1}(tau)|`, the leading term of the error expansion (Saad,
//!    SIAM J. Numer. Anal. 29 (1992); the estimate behind Expokit, Sidje, ACM TOMS 24 (1998)). It is an
//!    **estimate, not a bound**: `tol` is a target per step. In the unitary case `c_{mm-1}(tau)` oscillates and can
//!    have isolated zeros; [`ErrorEstimate::Guarded`] also requires the estimate at `0.9 tau` and `0.75 tau`.
//! 5. Step size: the whole remaining interval if it passes, else bisection on `[0, rem]` keeping the largest `tau`
//!    that passed ([`KrylovOpts::bisect_iters`] halvings, fewer once the midpoint is no longer strictly inside the
//!    bracket). The accepted `tau` must make progress: `t + tau > t` and `tau >= 64 eps max(t, 1)`; otherwise the
//!    step fails with [`KrylovFailure::StepUnderflow`] (for example an unreachable `tol`, or `m = 1`, where the
//!    estimate does not depend on `tau`).
//! 6. Dense output: every requested time in `(t, t + tau]` (within [`KrylovOpts::out_rtol`]) is formed from the same
//!    basis as `beta_0 sum_j c_j(times[i] - t) V_j`.
//! 7. The new `psi` is formed in place in the buffer holding `V_0`.
//!
//! The global error after `N` steps is about `N * tol` plus rounding. The library does not renormalize in the unitary
//! case; [`KrylovCounts::max_norm_drift`] reports the drift instead.
//!
//! # Contract of [`Evolver::evolve_resumable`]
//!
//! - **Collective.** Every PE calls it with the same `times`, options, `start` cursor and statistics; `psi` is this
//!   PE's block. All control decisions (step size, breakdown, output times, adaptive reorthogonalization) depend only
//!   on globally reduced values, which [`Comm::allreduce_sum`] makes bitwise identical on every PE, so every PE takes
//!   the same branches. [`KrylovOpts::check_agreement`] verifies this every step (useful when bringing up a new
//!   [`Comm`] or operator).
//! - **Times.** `times` is non-decreasing, finite and `>= 0`; the run starts at `t = 0`. Outputs at `times[i] <= 0`
//!   are produced before the first step, on a fresh start (`start = None`) only. On return `psi` holds
//!   `psi(times.last())`.
//! - **Callbacks.** `out(op, comm, t_i, psi_i)` is called once per requested time, in order; `psi_i` is a borrowed
//!   workspace vector, valid during the call only. `ckpt(op, comm, StepEnd)` is called on every PE after every
//!   completed step. Both may make collective calls if every PE makes the same ones, and both obey the all-or-none
//!   rule (crate documentation). Their errors are agreed collectively: the failing PE returns
//!   [`KrylovError::Callback`], the others [`KrylovError::Remote`].
//! - **Resumability.** The step taken from a cursor depends only on `psi` at `cursor.t`, the cursor, the remaining
//!   times, the options and the eigensolver. So `evolve_resumable(start = Some(saved))` takes exactly the steps an
//!   uninterrupted run takes after that point, and its outputs are bitwise identical (tier 1 below).
//!   `evolve_resumable(start = None, ckpt = no-op)` is `evolve`. The statistics continue from the saved ones.
//! - **Memory.** The library allocates `m` vectors of the local length `L`: `V_1 .. V_{m-1}` and the residual `w`
//!   (which also carries the dense outputs); `psi` holds `V_0` during a step. With the caller's `psi` that is
//!   `16 (m + 1) L` bytes per PE, plus `16 L` if the operator uses the default
//!   [`HermitianOperator::local_energy`], plus the operator's own memory (for a `dist::Halo`, its publish array of
//!   `16 L` bytes: `16 (m + 2) L` in all).
//! - **Errors.** Option, length and time errors are detected before the first collective call and agreed in one
//!   all-reduce. On `Err`, `psi` is unspecified (it may hold `V_0`); to continue, reload a checkpoint.
//!
//! # Determinism
//!
//! Given a deterministic operator (the same `x` gives the same `y` bitwise, whatever the thread schedule):
//!
//! | Varies | Bitwise identical? | Why |
//! |---|---|---|
//! | rayon thread count, schedule, `par` | yes | every local reduction sums chunks of [`VCHUNK`](crate::VCHUNK) elements in chunk order |
//! | kill and resume (same binary, PE count, layout) | yes | resumability above, plus an exact checkpoint of `psi`, the cursor and the deterministic statistics ([`crate::checkpoint`]) |
//! | Lamellar backend at the same PE count | yes, with `TeamComm` | its all-reduce is a left fold in PE order on every backend |
//! | PE count, block layout | no (tier 2) | local partial sums depend on the block boundaries; results agree to rounding |
//! | machine, OS, compiler, `target-cpu` | not promised | `sin`, `cos`, `exp` come from the platform's libm; codegen may differ |
//! | `m`, `tol`, [`Reorth`], [`ErrorEstimate`], eigensolver | no | different algorithms |
//!
//! Tier 1 is "bitwise for a fixed configuration" (the first three rows); tier 2 is "agreement within a documented
//! tolerance across PE counts and machines"; tier 3 (bitwise across PE counts, by binned or reproducible summation)
//! is not offered in 0.1.

#![forbid(unsafe_code)]

pub use crate::comm::{Comm, CommError, SerialComm};
pub use crate::layout::{DistOperator, check_layout};
pub use crate::linalg::tridiag::{ImplicitQl, SymTridiagEigen, TridiagError};

use crate::comm::check_agreement;
pub use crate::error::SolverError;
use crate::error::{agree, fallible};
use crate::kernels;
pub use crate::outcome::{KernelVariant, Outcome, Start};
use crate::{CallbackError, c64};
use std::convert::Infallible;
use std::time::Instant;

const ZERO: c64 = c64::new(0.0, 0.0);

/// A Hermitian operator on a vector split into one block per PE (one block in total when serial).
///
/// Invariants the library cannot check (the tests of an application should): `H` is Hermitian on the global vector;
/// `apply` reads `x` only (any halo exchange happens inside it); the number and order of collective calls inside
/// `apply`, `apply_block` and `local_energy` are the same on every PE; the accumulation order inside `apply` does
/// not depend on how the PE's rows are cut into parts or on the thread schedule.
///
/// `apply` is required; `apply_block` and `local_energy` are provided. The same pair (`apply` required,
/// `apply_block` the column loop over it) is on `modp::wiedemann::ModpOperator` (feature `modp`).
///
/// The layout (`global_len`, `local_range`, `local_len`) comes from the supertrait [`DistOperator`]; a serial
/// operator owns `0..N`.
pub trait HermitianOperator: DistOperator {
    /// The operator's error. Use [`std::convert::Infallible`] for an operator that cannot fail: the library then
    /// skips the per-product error agreement (one all-reduce per product).
    type Error: std::error::Error + Send + Sync + 'static;

    /// `y = H x` on this PE's block. **Collective.** `x.len() == y.len() == local_len()`; `y` is fully overwritten.
    /// Must be deterministic. On error it must obey the all-or-none rule (crate documentation): a failure seen on
    /// this PE only is returned after every collective call a successful `apply` makes (for a `dist::Halo`: after
    /// `with_published` returns); making none is only allowed when every PE fails identically. Required.
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error>;

    /// `Y = H X` for `b` vectors, row-major `local_len x b` (`x[i * b + j]` is row `i` of column `j`).
    /// **Collective.**
    ///
    /// Provided: the column loop over [`apply`](Self::apply), which makes `b` sets of `apply`'s collective calls in
    /// column order, applies every column even after one fails, and returns the first error (all or none). It
    /// allocates two vectors of `local_len()` elements per call. Lengths: `x.len() == y.len() == local_len() * b`;
    /// with other lengths the result in `y` is unspecified (the default pads and truncates so that the collective
    /// calls still match, and debug builds assert); the library checks the lengths before it calls. Every PE passes
    /// the same `b`; `b == 0` makes no call in the default (the library never passes it).
    ///
    /// Override it with a native block kernel (one halo exchange of width `b`, for example). An override must give
    /// **the same bits** as the column loop (each column accumulated in `apply`'s order) and make the same
    /// collective calls on every PE for the same `b`; [`check_apply_block`] tests that. The Lanczos propagator
    /// itself calls `apply` (one product per iteration).
    fn apply_block(&mut self, b: usize, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        let n = self.local_len();
        crate::layout::column_loop(n, b, ZERO, x, y, |xc, yc| self.apply(xc, yc))
    }

    /// This PE's part of `Re <x, H x>`. **Collective**, like [`apply`](Self::apply). The default applies `H` into a
    /// scratch vector (one more vector of the local length) and sums in [`VCHUNK`](crate::VCHUNK) chunks; operators
    /// that can sum row by row should override it.
    fn local_energy(&mut self, x: &[c64]) -> Result<f64, Self::Error> {
        let mut y = vec![ZERO; x.len()];
        self.apply(x, &mut y)?;
        Ok(kernels::local_re_dot(x, &y))
    }
}

impl<O: HermitianOperator + ?Sized> HermitianOperator for &mut O {
    type Error = O::Error;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        (**self).apply(x, y)
    }
    fn apply_block(&mut self, b: usize, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        (**self).apply_block(b, x, y)
    }
    fn local_energy(&mut self, x: &[c64]) -> Result<f64, Self::Error> {
        (**self).local_energy(x)
    }
}

/// `y = H x` through `op.apply_block(w, ..)`: `x` as column 0 of an otherwise zero `local_len x w` block (`w`
/// products' worth of work). For an operator whose natural kernel is a fixed-width block: write `apply` with this
/// and override `apply_block` (the default `apply_block` calls `apply`, so calling this from `apply` without the
/// override recurses). **Collective**, like `apply_block`.
pub fn apply_via_block<Op: HermitianOperator + ?Sized>(
    op: &mut Op,
    w: usize,
    x: &[c64],
    y: &mut [c64],
) -> Result<(), Op::Error> {
    crate::layout::embed_column(w, ZERO, x, y, |w, xb, yb| op.apply_block(w, xb, yb))
}

/// **Collective.** Whether `op.apply_block(b, x, ..)` gives the same bits as the column loop over `op.apply` (the
/// definition of `apply_block`), on every PE: `Ok(true)` on every PE if so. `x` is this PE's row-major
/// `local_len x b` block (`Shape` otherwise, agreed). For an application's test suite: it makes the collective calls
/// of one `apply_block(b)` and of `b` `apply`s.
#[must_use = "`Ok(false)` means apply_block disagrees with the column loop over apply"]
pub fn check_apply_block<Op: HermitianOperator, C: Comm + ?Sized>(
    op: &mut Op,
    comm: &mut C,
    b: usize,
    x: &[c64],
) -> Result<bool, KrylovError<Op::Error>> {
    let n = op.local_len();
    let shape = if x.len() == n * b {
        Ok(())
    } else {
        Err(KrylovError::Shape {
            what: "x block",
            expected: (n * b) as u64,
            got: x.len() as u64,
        })
    };
    agree(comm, shape, false)?;
    let mut y1 = vec![ZERO; n * b];
    let r = op.apply_block(b, x, &mut y1);
    agree(comm, r.map_err(KrylovError::Operator), false)?;
    let mut y2 = vec![ZERO; n * b];
    let r = crate::layout::column_loop(n, b, ZERO, x, &mut y2, |xc, yc| op.apply(xc, yc));
    agree(comm, r.map_err(KrylovError::Operator), false)?;
    let same = y1
        .iter()
        .zip(&y2)
        .all(|(a, c)| a.re.to_bits() == c.re.to_bits() && a.im.to_bits() == c.im.to_bits());
    Ok(!crate::comm::any_failed(comm, !same)?)
}

/// Which exponential.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evolution {
    /// `psi(t) = exp(-i t H) psi(0)` (`H` Hermitian; norm-preserving).
    Unitary,
    /// `psi(t) = exp(-t A) psi(0)` (`A` Hermitian positive semidefinite, e.g. a discrete Laplacian). The vectors are
    /// complex; a real problem has zero imaginary parts (twice the memory of real vectors).
    Diffusive,
}

/// Reorthogonalization of each new Lanczos vector against the basis.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Reorth {
    /// Two classical Gram-Schmidt passes against all basis vectors, every iteration ("twice is enough"; three
    /// all-reduces per iteration). The default.
    Full2,
    /// One pass, and a second only when the norm drops below `eta` times its value before the pass (Kahan-Parlett;
    /// `eta = 1/sqrt(2)` is the textbook value). The norm before the pass is fused into the first pass's all-reduce,
    /// the norm after it into the second's, so a skipped pass saves one all-reduce and one vector update. The test
    /// uses globally reduced norms, so every PE takes the same branch. Changes results at the rounding level relative
    /// to `Full2`.
    Adaptive {
        /// threshold in (0, 1]
        eta: f64,
    },
}

/// How a trial step is accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorEstimate {
    /// `err(tau) <= tol` (the leading-term estimate). The default; it reproduces the results of the code this crate
    /// was extracted from.
    Leading,
    /// `err(s tau) <= tol` for `s` in {1, 0.9, 0.75}: guards against accepting a `tau` at an isolated zero of the
    /// oscillating estimate. Changes step sizes (and so results) only where the estimate is not monotone.
    Guarded,
}

/// Options of the propagator. Build with [`KrylovOpts::new`] and the `with_` methods (one per field). Passed by
/// reference to functions (`evolve(.., &opts, ..)`) and by value to the constructor that keeps them
/// ([`Evolver::new`]); not `Copy`, so that a field that is not `Copy` can be added later.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
#[must_use]
pub struct KrylovOpts {
    /// Krylov dimension `m` (>= 1; useful range about 14-30).
    pub m: usize,
    /// Error target per step, absolute, in the 2-norm of the global vector (> 0).
    pub tol: f64,
    /// Run the local vector kernels on the caller's current rayon pool. A no-op without the `rayon` feature; never
    /// changes results. Off by default; enable inside `pool.install` (see `TsqrOpts::par`).
    pub par: bool,
    /// Which exponential.
    pub evolution: Evolution,
    /// Reorthogonalization.
    pub reorth: Reorth,
    /// Step acceptance.
    pub estimate: ErrorEstimate,
    /// Lucky breakdown: a residual norm `<= breakdown_rtol * max(1, max |alpha_j|)` ends the basis (default 1e-13).
    pub breakdown_rtol: f64,
    /// An output time within `t + tau + out_rtol * max(t, 1)` is produced from the current step (default 1e-12;
    /// at least `64 eps`).
    pub out_rtol: f64,
    /// Bisection halvings for the step size (default 60).
    pub bisect_iters: u32,
    /// Verify every step, by one extra all-reduce, that all PEs agree on the step size, the basis size, the number of
    /// outputs and `beta_0`; a mismatch returns [`KrylovFailure::Disagreement`] on every PE (default false).
    pub check_agreement: bool,
    /// SIMD kernels (default true): the local dot products and norms of the Lanczos basis are summed in a fixed SIMD
    /// lane order with fused multiply-adds (variant [`KernelVariant::Avx2Fma`]: AVX2 + FMA code, detected at run
    /// time). The results are deterministic (independent of the thread count, `par` and the machine) and at least
    /// as accurate as with `false`, but not bitwise those of `false`. `false` gives the default kernels, bitwise the
    /// results of the earlier kernels. On a CPU without AVX2 or FMA the same sums run in a portable model
    /// ([`KernelVariant::LanesFma`]: the same bits, slower, one warning per process). On x86_64 that model calls
    /// `mul_add` per term (a library call, a software emulation without hardware FMA) and ran 2.5-3.5x slower than
    /// `false`, so set `false` on an x86 CPU without AVX2 + FMA. The environment variable
    /// `LAMELLAR_SOLVERS_SIMD` (`off`, `lanes`, `avx2`, `lanes-fma`, `avx2-fma`) overrides this option for every
    /// solver; see [`kernel_variant`](Self::kernel_variant).
    pub simd: bool,
}

impl KrylovOpts {
    /// `Unitary`, `Full2`, `Leading`, `par = false`, `breakdown_rtol = 1e-13`, `out_rtol = 1e-12`, `bisect_iters = 60`,
    /// `check_agreement = false`.
    pub fn new(m: usize, tol: f64) -> Self {
        Self {
            m,
            tol,
            par: false,
            evolution: Evolution::Unitary,
            reorth: Reorth::Full2,
            estimate: ErrorEstimate::Leading,
            breakdown_rtol: 1e-13,
            out_rtol: 1e-12,
            bisect_iters: 60,
            check_agreement: false,
            simd: true,
        }
    }
    /// Set [`Self::m`].
    pub fn with_m(mut self, m: usize) -> Self {
        self.m = m;
        self
    }
    /// Set [`Self::tol`].
    pub fn with_tol(mut self, tol: f64) -> Self {
        self.tol = tol;
        self
    }
    /// Set [`Self::par`].
    pub fn with_par(mut self, par: bool) -> Self {
        self.par = par;
        self
    }
    /// Set [`Self::evolution`].
    pub fn with_evolution(mut self, e: Evolution) -> Self {
        self.evolution = e;
        self
    }
    /// Set [`Self::reorth`].
    pub fn with_reorth(mut self, r: Reorth) -> Self {
        self.reorth = r;
        self
    }
    /// Set [`Self::estimate`].
    pub fn with_estimate(mut self, e: ErrorEstimate) -> Self {
        self.estimate = e;
        self
    }
    /// Set [`Self::breakdown_rtol`].
    pub fn with_breakdown_rtol(mut self, r: f64) -> Self {
        self.breakdown_rtol = r;
        self
    }
    /// Set [`Self::out_rtol`].
    pub fn with_out_rtol(mut self, r: f64) -> Self {
        self.out_rtol = r;
        self
    }
    /// Set [`Self::bisect_iters`].
    pub fn with_bisect_iters(mut self, n: u32) -> Self {
        self.bisect_iters = n;
        self
    }
    /// Set [`Self::check_agreement`].
    pub fn with_check_agreement(mut self, on: bool) -> Self {
        self.check_agreement = on;
        self
    }
    /// Set [`Self::simd`].
    pub fn with_simd(mut self, on: bool) -> Self {
        self.simd = on;
        self
    }
    /// The kernels a run with these options uses in this process: `LAMELLAR_SOLVERS_SIMD` when set, else
    /// [`Self::simd`] (`avx2-fma`, or `lanes-fma` without AVX2 + FMA), else `off`.
    pub fn kernel_variant(&self) -> KernelVariant {
        KernelVariant::of(kernels::lanes::resolve(self.simd, true, false))
    }

    /// Check the options (the same answer on every PE, since every PE passes the same options). Every collective
    /// entry point calls it and agrees the result before its first communicating call.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.m == 0 {
            return Err("m must be >= 1");
        }
        if !(self.tol.is_finite() && self.tol > 0.0) {
            return Err("tol must be finite and > 0");
        }
        if !(self.breakdown_rtol.is_finite() && self.breakdown_rtol >= 0.0) {
            return Err("breakdown_rtol must be finite and >= 0");
        }
        if !(self.out_rtol.is_finite() && self.out_rtol >= 64.0 * f64::EPSILON) {
            return Err("out_rtol must be finite and >= 64 eps");
        }
        if let Reorth::Adaptive { eta } = self.reorth
            && !(eta > 0.0 && eta <= 1.0)
        {
            return Err("Reorth::Adaptive eta must be in (0, 1]");
        }
        Ok(())
    }
}

/// Statistics of a run: the deterministic [`KrylovCounts`] and this PE's [`KrylovTimings`].
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct KrylovStats {
    /// deterministic: identical on every PE, checkpointed and restored exactly
    pub counts: KrylovCounts,
    /// seconds on this PE (informational)
    pub timings: KrylovTimings,
    /// the local kernels of the run ([`KrylovOpts::simd`])
    pub kernels: KernelVariant,
}

/// The deterministic counters of a run: identical on every PE and bitwise reproducible at tier 1; part of a
/// checkpoint and restored exactly ([`Start`]). Compare with [`KrylovCounts::bitwise_eq`] (there is no
/// `PartialEq`: `f64` equality is not bitwise for NaN and `-0.0`).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct KrylovCounts {
    /// Krylov bases built (one per step)
    pub builds: u64,
    /// operator applications by the propagator (not counting the callbacks')
    pub matvecs: u64,
    /// bases ended early by a lucky breakdown
    pub breakdowns: u64,
    /// second Gram-Schmidt passes taken ([`Reorth::Adaptive`] only)
    pub second_passes: u64,
    /// maximum over the steps of the accepted `err(tau)`
    pub max_err: f64,
    /// accepted step sizes, in order
    pub steps: Vec<f64>,
    /// `|psi(0)|` as seen by the first step
    pub norm0: Option<f64>,
    /// [`Evolution::Unitary`]: maximum over the steps of `| |psi| - norm0 |`, absolute (the relative drift is
    /// `max_norm_drift / norm0`)
    pub max_norm_drift: f64,
}

impl KrylovCounts {
    /// Whether every field is bitwise equal (`f64` fields compared by their bits).
    pub fn bitwise_eq(&self, other: &Self) -> bool {
        let fb = |x: f64| x.to_bits();
        self.builds == other.builds
            && self.matvecs == other.matvecs
            && self.breakdowns == other.breakdowns
            && self.second_passes == other.second_passes
            && fb(self.max_err) == fb(other.max_err)
            && self.steps.len() == other.steps.len()
            && self
                .steps
                .iter()
                .zip(&other.steps)
                .all(|(a, b)| fb(*a) == fb(*b))
            && self.norm0.map(fb) == other.norm0.map(fb)
            && fb(self.max_norm_drift) == fb(other.max_norm_drift)
    }
}

/// Seconds on this PE; informational, never compared, and restarted at zero on resume.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct KrylovTimings {
    /// operator applications
    pub matvec: f64,
    /// reorthogonalization and norms, including their all-reduces
    pub orth: f64,
    /// the propagator's all-reduces alone
    pub allreduce: f64,
    /// the tridiagonal eigensolver and the step-size search
    pub eigen: f64,
    /// forming the dense outputs and the new `psi`
    pub combine: f64,
}

/// Where a run stands between two steps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cursor {
    /// time reached
    pub t: f64,
    /// index into `times` of the next output not yet produced
    pub ti: usize,
}

/// Passed to the checkpoint callback after every completed step.
#[derive(Debug)]
#[non_exhaustive]
pub struct StepEnd<'a> {
    /// the cursor after the step
    pub cursor: Cursor,
    /// this PE's block of `psi` at `cursor.t`
    pub psi: &'a [c64],
    /// the statistics so far
    pub stats: &'a KrylovStats,
}

impl StepEnd<'_> {
    /// The cursor after the step.
    pub fn cursor(&self) -> Cursor {
        self.cursor
    }
    /// The deterministic counters so far.
    pub fn counts(&self) -> &KrylovCounts {
        &self.stats.counts
    }
    /// This PE's block of `psi` at the cursor.
    pub fn psi(&self) -> &[c64] {
        self.psi
    }
}

/// Errors of the propagator: the shared [`SolverError`] with the Krylov failures. `E` is the operator's error type.
/// The common variants are named through the alias (`KrylovError::Remote`, `KrylovError::Shape { .. }`); the
/// method's own failures nest one level (`KrylovError::Method(KrylovFailure::StepUnderflow { .. })`).
pub type KrylovError<E> = SolverError<E, KrylovFailure>;

/// The failures of the Krylov method ([`SolverError::Method`]).
#[derive(Debug)]
#[non_exhaustive]
pub enum KrylovFailure {
    /// A zero or non-finite norm, or non-finite Lanczos coefficients (`what` says which).
    ZeroOrNonFinite {
        /// `"psi"` (the norm at the start of a step) or `"lanczos"` (alpha, beta)
        what: &'static str,
    },
    /// No step size that makes progress meets the tolerance (a limit: raise `m` or `tol`).
    StepUnderflow {
        /// time reached
        t: f64,
        /// the tolerance
        tol: f64,
    },
    /// The tridiagonal eigensolver failed.
    Eigen(TridiagError),
    /// [`KrylovOpts::check_agreement`] found PEs that disagree.
    Disagreement {
        /// the step (0-based, counted in this call) at which it was found
        step: u64,
    },
}

impl std::fmt::Display for KrylovFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KrylovFailure::ZeroOrNonFinite { what } => {
                write!(f, "zero or non-finite value in {what}")
            }
            KrylovFailure::StepUnderflow { t, tol } => {
                write!(
                    f,
                    "no Krylov step that makes progress meets tol = {tol:e} at t = {t} (raise m or tol)"
                )
            }
            KrylovFailure::Eigen(e) => write!(f, "{e}"),
            KrylovFailure::Disagreement { step } => {
                write!(f, "PEs disagree on the control decisions at step {step}")
            }
        }
    }
}

impl std::error::Error for KrylovFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            KrylovFailure::Eigen(e) => Some(e),
            _ => None,
        }
    }
}

impl<E> From<KrylovFailure> for KrylovError<E> {
    fn from(k: KrylovFailure) -> Self {
        SolverError::Method(k)
    }
}

/// All-reduce with timing.
fn reduce<C: Comm + ?Sized>(
    comm: &mut C,
    buf: &mut [f64],
    st: &mut KrylovStats,
) -> Result<(), CommError> {
    let t0 = Instant::now();
    let r = comm.allreduce_sum(buf);
    st.timings.allreduce += t0.elapsed().as_secs_f64();
    r
}

/// Global squared norm of a distributed vector. **Collective** (one all-reduce).
pub fn norm2<C: Comm + ?Sized>(comm: &mut C, x: &[c64], par: bool) -> Result<f64, CommError> {
    let mut b = [kernels::local_norm2(kernels::env_sel(), x, par)];
    comm.allreduce_sum(&mut b)?;
    Ok(b[0])
}

/// Global `(Re <x, H x>, |x|^2)` with one call of [`HermitianOperator::local_energy`] and one all-reduce (plus the
/// error agreement for a fallible operator). **Collective.**
pub fn energy<Op: HermitianOperator, C: Comm + ?Sized>(
    op: &mut Op,
    comm: &mut C,
    x: &[c64],
    par: bool,
) -> Result<(f64, f64), KrylovError<Op::Error>> {
    let e = op.local_energy(x);
    let e = agree(
        comm,
        e.map_err(KrylovError::Operator),
        !fallible::<Op::Error>(),
    )?;
    let mut b = [e, kernels::local_norm2(kernels::env_sel(), x, par)];
    comm.allreduce_sum(&mut b)?;
    Ok((b[0], b[1]))
}

/// Holds the options, the eigensolver and the workspace (`m` vectors of the local length), so that repeated calls do
/// not reallocate.
#[derive(Debug)]
pub struct Evolver<E: SymTridiagEigen = ImplicitQl> {
    opts: KrylovOpts,
    eig: E,
    /// V_1 .. V_{m-1}, allocated as needed
    vr: Vec<Vec<c64>>,
    /// the residual and the dense outputs
    w: Vec<c64>,
}

impl Evolver<ImplicitQl> {
    /// An evolver with the default eigensolver; keeps the options (by value). Fails if the options are invalid
    /// (local: no communication).
    pub fn new(opts: KrylovOpts) -> Result<Self, KrylovError<Infallible>> {
        opts.validate().map_err(KrylovError::InvalidOpts)?;
        Ok(Self {
            opts,
            eig: ImplicitQl::default(),
            vr: Vec::new(),
            w: Vec::new(),
        })
    }
}

/// The step-size search of one Krylov basis.
struct Coefs<'a> {
    lam: &'a [f64],
    u: &'a [f64],
    mm: usize,
    unitary: bool,
}

impl Coefs<'_> {
    /// `f(tau, lambda_i) * U[0, i]`
    fn head(&self, tau: f64) -> Vec<c64> {
        let mm = self.mm;
        if self.unitary {
            (0..mm)
                .map(|i| c64::cis(-tau * self.lam[i]) * self.u[mm * i])
                .collect()
        } else {
            (0..mm)
                .map(|i| c64::new((-tau * self.lam[i]).exp() * self.u[mm * i], 0.0))
                .collect()
        }
    }
    /// `c_r(tau) = sum_i f(tau, lambda_i) U[0, i] U[r, i]`
    fn row(&self, e: &[c64], r: usize) -> c64 {
        let mm = self.mm;
        if self.unitary {
            (0..mm).map(|i| e[i] * self.u[r + mm * i]).sum()
        } else {
            c64::new((0..mm).map(|i| e[i].re * self.u[r + mm * i]).sum(), 0.0)
        }
    }
    fn all(&self, tau: f64) -> Vec<c64> {
        let e = self.head(tau);
        (0..self.mm).map(|r| self.row(&e, r)).collect()
    }
    /// `|c_{mm-1}(tau)|`
    fn last_abs(&self, tau: f64) -> f64 {
        let e = self.head(tau);
        self.row(&e, self.mm - 1).norm()
    }
}

impl<E: SymTridiagEigen> Evolver<E> {
    /// Replace the eigensolver (keeps the options; the workspace is dropped).
    pub fn with_eigensolver<E2: SymTridiagEigen>(self, eig: E2) -> Evolver<E2> {
        Evolver {
            opts: self.opts,
            eig,
            vr: Vec::new(),
            w: Vec::new(),
        }
    }

    /// The options.
    pub fn opts(&self) -> &KrylovOpts {
        &self.opts
    }

    /// Evolve `psi` (this PE's block of `psi(0)`) to the times `times`, calling `out(op, comm, t, psi_t)` at each of
    /// them. **Collective.** See the [module documentation](self) for the contract.
    pub fn evolve<Op, C>(
        &mut self,
        op: &mut Op,
        comm: &mut C,
        psi: &mut [c64],
        times: &[f64],
        out: impl FnMut(&mut Op, &mut C, f64, &[c64]) -> Result<(), CallbackError>,
    ) -> Result<Outcome<Cursor, KrylovStats>, KrylovError<Op::Error>>
    where
        Op: HermitianOperator,
        C: Comm,
    {
        self.evolve_resumable(op, comm, psi, times, None, out, |_, _, _| Ok(()))
    }

    /// [`Self::evolve`], resumable. `start`: continue from a cursor, `psi` and statistics saved by an earlier run
    /// (outputs before the cursor are not repeated); `None` starts at `t = 0`. `ckpt` is called on every PE after
    /// every completed step. **Collective.** See the [module documentation](self) for the contract.
    #[allow(clippy::too_many_arguments)]
    pub fn evolve_resumable<Op, C>(
        &mut self,
        op: &mut Op,
        comm: &mut C,
        psi: &mut [c64],
        times: &[f64],
        start: Option<Start<Cursor, KrylovCounts>>,
        mut out: impl FnMut(&mut Op, &mut C, f64, &[c64]) -> Result<(), CallbackError>,
        mut ckpt: impl FnMut(&mut Op, &mut C, StepEnd<'_>) -> Result<(), CallbackError>,
    ) -> Result<Outcome<Cursor, KrylovStats>, KrylovError<Op::Error>>
    where
        Op: HermitianOperator,
        C: Comm,
    {
        let opts = self.opts.clone();
        let par = opts.par;
        let sel = kernels::lanes::resolve(opts.simd, true, comm.rank() == 0);
        let skip_op = !fallible::<Op::Error>();
        // argument checks, then one agreement, before any other collective call
        let nl = op.local_len();
        let local: Result<(), KrylovError<Op::Error>> = (|| {
            opts.validate().map_err(KrylovError::InvalidOpts)?;
            if psi.len() != nl {
                return Err(KrylovError::Shape {
                    what: "psi",
                    expected: nl as u64,
                    got: psi.len() as u64,
                });
            }
            let ok_times = times.iter().all(|x| x.is_finite() && *x >= 0.0)
                && times.windows(2).all(|w| w[0] <= w[1]);
            let ok_start = match &start {
                None => true,
                Some(s) => {
                    s.cursor.t.is_finite() && s.cursor.t >= 0.0 && s.cursor.ti <= times.len()
                }
            };
            if !(ok_times && ok_start) {
                return Err(KrylovError::InvalidInput(
                    "times must be non-decreasing, finite and >= 0, and fit the start cursor",
                ));
            }
            Ok(())
        })();
        // the agreement also checks the operator's layout (one all-reduce in all)
        let _ = crate::layout::agree_entry(comm, local, &*op)?;

        let fresh = start.is_none();
        let (mut st, mut t, mut ti) = match start {
            Some(s) => (
                KrylovStats {
                    counts: s.counts,
                    timings: KrylovTimings::default(),
                    kernels: KernelVariant::of(sel),
                },
                s.cursor.t,
                s.cursor.ti,
            ),
            None => (
                KrylovStats {
                    kernels: KernelVariant::of(sel),
                    ..KrylovStats::default()
                },
                0.0f64,
                0,
            ),
        };
        if fresh {
            while ti < times.len() && times[ti] <= 0.0 {
                let r = out(op, comm, times[ti], psi);
                agree(comm, r.map_err(KrylovError::Callback), false)?;
                ti += 1;
            }
        }
        let m = opts.m;
        let Evolver { eig, vr, w, .. } = self;
        if w.len() != nl {
            w.clear();
            w.resize(nl, ZERO);
            vr.clear();
        }
        let unitary = opts.evolution == Evolution::Unitary;
        let mut step_in_call = 0usize;
        while ti < times.len() {
            // ---- the Krylov basis
            let t_n = Instant::now();
            let mut b0 = [kernels::local_norm2(sel, psi, par)];
            reduce(comm, &mut b0, &mut st)?;
            let beta0 = b0[0].sqrt();
            st.timings.orth += t_n.elapsed().as_secs_f64();
            if !(beta0.is_finite() && beta0 > 0.0) {
                return Err(KrylovFailure::ZeroOrNonFinite { what: "psi" }.into());
            }
            let norm0 = *st.counts.norm0.get_or_insert(beta0);
            if unitary {
                st.counts.max_norm_drift = st.counts.max_norm_drift.max((beta0 - norm0).abs());
            }
            kernels::scale_div(psi, beta0, par);
            let (mut alpha, mut beta) =
                (Vec::<f64>::with_capacity(m), Vec::<f64>::with_capacity(m));
            let mut beta_last = 0.0;
            for j in 0..m {
                let t0 = Instant::now();
                let r = op.apply(if j == 0 { &*psi } else { vr[j - 1].as_slice() }, w);
                st.counts.matvecs += 1;
                agree(comm, r.map_err(KrylovError::Operator), skip_op)?;
                let t1 = Instant::now();
                st.timings.matvec += (t1 - t0).as_secs_f64();
                let v: Vec<&[c64]> = std::iter::once(&*psi)
                    .chain(vr[..j].iter().map(|x| x.as_slice()))
                    .collect();
                let nv = j + 1;
                let bn = match opts.reorth {
                    Reorth::Full2 => {
                        let mut h = kernels::local_dots(sel, &v, w, par);
                        reduce(comm, &mut h, &mut st)?;
                        kernels::sub_comb(&v, &h, w, par);
                        let mut h2 = kernels::local_dots(sel, &v, w, par);
                        reduce(comm, &mut h2, &mut st)?;
                        kernels::sub_comb(&v, &h2, w, par);
                        alpha.push(h[2 * j] + h2[2 * j]);
                        let mut nb = [kernels::local_norm2(sel, w, par)];
                        reduce(comm, &mut nb, &mut st)?;
                        nb[0].sqrt()
                    }
                    Reorth::Adaptive { eta } => {
                        let mut h = kernels::local_dots_norm(sel, &v, w, par);
                        reduce(comm, &mut h, &mut st)?;
                        let before = h[2 * nv].sqrt();
                        kernels::sub_comb(&v, &h[..2 * nv], w, par);
                        let mut h2 = kernels::local_dots_norm(sel, &v, w, par);
                        reduce(comm, &mut h2, &mut st)?;
                        let after = h2[2 * nv].sqrt();
                        if after >= eta * before {
                            alpha.push(h[2 * j]);
                            after
                        } else {
                            st.counts.second_passes += 1;
                            kernels::sub_comb(&v, &h2[..2 * nv], w, par);
                            alpha.push(h[2 * j] + h2[2 * j]);
                            let mut nb = [kernels::local_norm2(sel, w, par)];
                            reduce(comm, &mut nb, &mut st)?;
                            nb[0].sqrt()
                        }
                    }
                };
                drop(v);
                st.timings.orth += t1.elapsed().as_secs_f64();
                let scale = alpha.iter().fold(1.0f64, |s, a| s.max(a.abs()));
                if bn <= opts.breakdown_rtol * scale {
                    beta_last = 0.0;
                    st.counts.breakdowns += 1;
                    break;
                }
                if j == m - 1 {
                    beta_last = bn;
                } else {
                    beta.push(bn);
                    if vr.len() < j + 1 {
                        vr.push(vec![ZERO; nl]);
                    }
                    kernels::div_into(&mut vr[j], w, bn, par);
                }
            }
            st.counts.builds += 1;
            let mm = alpha.len();
            if !(alpha.iter().chain(&beta).all(|x| x.is_finite()) && beta_last.is_finite()) {
                return Err(KrylovFailure::ZeroOrNonFinite { what: "lanczos" }.into());
            }
            // ---- eigen-decomposition and step size
            let t_e = Instant::now();
            let mut lam = vec![0.0; mm];
            let mut u = vec![0.0; mm * mm];
            eig.eigen(&alpha, &beta, &mut lam, &mut u)
                .map_err(|e| KrylovError::Method(KrylovFailure::Eigen(e)))?;
            let cf = Coefs {
                lam: &lam,
                u: &u,
                mm,
                unitary,
            };
            let err = |tau: f64| beta0 * beta_last * cf.last_abs(tau);
            let passes = |tau: f64| match opts.estimate {
                ErrorEstimate::Guarded => {
                    err(tau) <= opts.tol
                        && err(0.9 * tau) <= opts.tol
                        && err(0.75 * tau) <= opts.tol
                }
                _ => err(tau) <= opts.tol,
            };
            let rem = times[times.len() - 1] - t;
            let tau = if passes(rem) {
                rem
            } else {
                let (mut lo, mut hi) = (0.0f64, rem);
                for _ in 0..opts.bisect_iters {
                    let mid = 0.5 * (lo + hi);
                    if mid <= lo || mid >= hi {
                        // the bracket cannot shrink any more: further halvings change nothing
                        break;
                    }
                    if passes(mid) {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                lo
            };
            if !(tau > 0.0 && t + tau > t && tau >= 64.0 * f64::EPSILON * t.max(1.0)) {
                return Err(KrylovFailure::StepUnderflow { t, tol: opts.tol }.into());
            }
            st.counts.max_err = st.counts.max_err.max(err(tau));
            st.counts.steps.push(tau);
            st.timings.eigen += t_e.elapsed().as_secs_f64();
            let window = t + tau + opts.out_rtol * t.max(1.0);
            let nout = times[ti..].iter().take_while(|&&x| x <= window).count();
            if opts.check_agreement {
                let vals = [tau.to_bits(), mm as u64, nout as u64, beta0.to_bits()];
                match check_agreement(comm, &vals) {
                    Ok(()) => {}
                    Err(CommError::Disagreement { .. }) => {
                        return Err(KrylovFailure::Disagreement {
                            step: step_in_call as u64,
                        }
                        .into());
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            // ---- dense outputs, then the new psi
            for _ in 0..nout {
                let t_c = Instant::now();
                let c = cf.all(times[ti] - t);
                let v: Vec<&[c64]> = std::iter::once(&*psi)
                    .chain(vr[..mm - 1].iter().map(|x| x.as_slice()))
                    .collect();
                kernels::combine(&v, &c, beta0, w, par);
                drop(v);
                st.timings.combine += t_c.elapsed().as_secs_f64();
                let r = out(op, comm, times[ti], w);
                agree(comm, r.map_err(KrylovError::Callback), false)?;
                ti += 1;
            }
            let t_c = Instant::now();
            let c = cf.all(tau);
            kernels::combine_into_v0(psi, &vr[..mm - 1], &c, beta0, par);
            st.timings.combine += t_c.elapsed().as_secs_f64();
            t += tau;
            step_in_call += 1;
            let r = ckpt(
                op,
                comm,
                StepEnd {
                    cursor: Cursor { t, ti },
                    psi,
                    stats: &st,
                },
            );
            agree(comm, r.map_err(KrylovError::Callback), false)?;
        }
        Ok(Outcome::new(Cursor { t, ti }, st, !fresh))
    }
}

/// [`Evolver::evolve`] with a fresh [`Evolver`] (default eigensolver) per call. **Collective.**
pub fn evolve<Op, C>(
    op: &mut Op,
    comm: &mut C,
    psi: &mut [c64],
    times: &[f64],
    opts: &KrylovOpts,
    out: impl FnMut(&mut Op, &mut C, f64, &[c64]) -> Result<(), CallbackError>,
) -> Result<Outcome<Cursor, KrylovStats>, KrylovError<Op::Error>>
where
    Op: HermitianOperator,
    C: Comm,
{
    // the options are validated (and the result agreed) inside evolve_resumable
    let mut ev = Evolver {
        opts: opts.clone(),
        eig: ImplicitQl::default(),
        vr: Vec::new(),
        w: Vec::new(),
    };
    ev.evolve(op, comm, psi, times, out)
}
