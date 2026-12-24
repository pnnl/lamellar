//! Block eigensolvers for the lowest (or highest) eigenpairs and the numerical kernel of a Hermitian operator `A`
//! or of a pencil `A x = lambda B x` with `B` Hermitian positive (semi)definite: Chebyshev-filtered subspace
//! iteration ([`Method::ChFsi`]), LOBPCG ([`Method::Lobpcg`]) and thick-restart Lanczos ([`Method::Lanczos`], the
//! single-vector baseline). Generic over the [`Scalar`] `f64` / [`c64`](crate::c64).
//!
//! # Problems and routes
//!
//! | Problem | `Method::Auto` | Also |
//! |---|---|---|
//! | [`Problem::standard`] | ChFSI | LOBPCG (with a preconditioner), Lanczos |
//! | [`Problem::pencil_csr`] (both [`CsrOperator`]s), `B` with small diagonal blocks | [`BlockReduction`] to the standard `M = T^H A T`, ChFSI on `M` ([`Route::ChFsiReduced`]) | LOBPCG on the pencil |
//! | [`Problem::pencil`] (opaque operators) | LOBPCG (Jacobi of `A + delta B` when both give their diagonals) | — |
//!
//! **Singular `B`** ([`BKind::Semidefinite`]): the problem is the pencil on `range(B)`, under the hypothesis
//! **`A(ker B) ⊆ ker B`** (for example `ker B ⊆ ker A`, as when `A` factors through `V` where
//! `B = V^T V`). The block reduction checks it (`||T^H A N||_F` against the rounding level, `N` the dropped null
//! vectors of the blocks of `B`) and refuses with `Unsupported("ker B not invariant under A")`; LOBPCG in the
//! `B`-seminorm assumes it (it needs `ker B ⊆ ker A` for the residual to vanish). A general singular pencil (the
//! Schur complement on `range(B)`) is out of scope.
//!
//! # Tolerances
//!
//! The caller states both: [`ResidualTol`] (`Absolute(eta)`: `||A x - theta B x||_2 <= eta` with `x^H B x = 1`, the
//! oracle's form; or `Backward(rtol)`), and optionally a [`KernelTol`] for the count `#{theta <= tau}`. Every
//! method iterates until its recurrence residual is at most **half** the tolerance, then verifies the returned
//! pairs with fresh products against the tolerance itself (the convergence margin): a run that returns `Ok`
//! returns residuals at most the tolerance.
//!
//! # Determinism
//!
//! Tier 1 (bitwise) across thread counts, `par`, repeated runs, backends at the same PE count, and kill-and-resume
//! at a checkpoint boundary at the same PE count ([`solve_resumable`]: every boundary re-forms the products, so a
//! resumed run is the uninterrupted one). Tier 2 across PE counts: the products of a [`CsrOperator`] are
//! P-independent, the Gram all-reduces are not; values agree to the tolerance.
//!
//! # Errors
//!
//! [`EigenError`] = `SolverError<EigApplyError<..>, EigenFailure>`, agreed collectively as everywhere in the crate.

#![forbid(unsafe_code)]

mod block;
mod chfsi;
mod lanczos;
mod lobpcg;
mod pencil;
mod rr;

pub use pencil::{BlockJacobi, BlockReduction};

use crate::CallbackError;
use crate::comm::Comm;
use crate::dense::DenseError;
use crate::error::{SolverError, agree, fallible};
use crate::layout::{DistOperator, agree_entry};
use crate::linear::{Identity, LinearOperator, Preconditioner};
use crate::outcome::{Outcome, Start};
use crate::scalar::Scalar;
use crate::sparse::CsrOperator;
use crate::tsqr::{DistTallMat, TallRef, TsqrError, TsqrFailure, TsqrOpts};
use std::convert::Infallible;
use std::fmt;
use std::marker::PhantomData;
use std::ops::Range;
use std::time::Instant;

// ------------------------------------------------------------------------------------------------ problem

/// `B = I`: the `B` type of a standard [`Problem`]. Never applied.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoOp;

impl DistOperator for NoOp {
    fn global_len(&self) -> u64 {
        0
    }
    fn local_range(&self) -> Range<u64> {
        0..0
    }
}

impl<S: Scalar> LinearOperator<S> for NoOp {
    type Error = Infallible;
    fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Infallible> {
        y.copy_from_slice(x);
        Ok(())
    }
}

/// What `B` is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BKind {
    /// Hermitian positive definite.
    Spd,
    /// Hermitian positive semidefinite (singular): the problem is the pencil on `range(B)`, **assuming
    /// `A(ker B) ⊆ ker B`** (see the [module documentation](self)); [`BlockReduction`] checks it.
    /// `Which::Largest` is refused (infinite eigenvalues).
    Semidefinite,
}

/// The reduced route of [`Problem::pencil_csr`] (crate-internal hook: both operators are `CsrOperator`s).
/// `Ok(None)`: not reducible (a block of `B` above `max_block_b`), take LOBPCG.
type ReduceHook<S, A, B> =
    fn(
        &mut A,
        &mut B,
        BKind,
        &mut dyn Comm,
        &EigOpts,
    )
        -> Result<Option<Outcome<EigResult<S>, EigStats>>, SolverError<Infallible, EigenFailure>>;

/// What is solved: `A` (and `B`, and a preconditioner `T` for LOBPCG), borrowed. `Problem::standard(&mut a)`.
pub struct Problem<'a, S: Scalar, A, B = NoOp, T = Identity> {
    pub(crate) a: &'a mut A,
    pub(crate) b: Option<&'a mut B>,
    pub(crate) b_kind: BKind,
    pub(crate) precond: Option<&'a mut T>,
    pub(crate) b_null: Option<TallRef<'a, S>>,
    reduce: Option<ReduceHook<S, A, B>>,
    _s: PhantomData<S>,
}

impl<'a, S: Scalar, A: LinearOperator<S>> Problem<'a, S, A> {
    /// The standard problem `A x = lambda x`.
    pub fn standard(a: &'a mut A) -> Self {
        Self {
            a,
            b: None,
            b_kind: BKind::Spd,
            precond: None,
            b_null: None,
            reduce: None,
            _s: PhantomData,
        }
    }

    /// The pencil `A x = lambda B x` of two operators (opaque to the library: `Method::Auto` chooses LOBPCG).
    pub fn pencil<B: LinearOperator<S>>(
        a: &'a mut A,
        b: &'a mut B,
        kind: BKind,
    ) -> Problem<'a, S, A, B> {
        Problem {
            a,
            b: Some(b),
            b_kind: kind,
            precond: None,
            b_null: None,
            reduce: None,
            _s: PhantomData,
        }
    }
}

impl<'a, S: Scalar> Problem<'a, S, CsrOperator<S>, CsrOperator<S>> {
    /// The pencil of two [`CsrOperator`]s: `Method::Auto` ([`solve`]) reduces it by [`BlockReduction`] when `B`'s
    /// connected components have at most `EigOpts::max_block_b` rows (then ChFSI on `M = T^H A T`), and otherwise
    /// runs LOBPCG on the pencil. [`solve_resumable`] does not take the reduced route (`Unsupported` with `Auto`):
    /// call [`BlockReduction`] and resume on `M`.
    pub fn pencil_csr(a: &'a mut CsrOperator<S>, b: &'a mut CsrOperator<S>, kind: BKind) -> Self {
        Problem {
            a,
            b: Some(b),
            b_kind: kind,
            precond: None,
            b_null: None,
            reduce: Some(pencil::reduced_route::<S>),
            _s: PhantomData,
        }
    }
}

impl<'a, S: Scalar, A, B, T> Problem<'a, S, A, B, T> {
    /// The preconditioner of LOBPCG (fixed and HPD; it replaces the built-in Jacobi). A [`Problem::pencil_csr`]
    /// with a preconditioner is no longer reduced by `Auto`.
    pub fn with_precond<T2: Preconditioner<S>>(self, t: &'a mut T2) -> Problem<'a, S, A, B, T2> {
        Problem {
            a: self.a,
            b: self.b,
            b_kind: self.b_kind,
            precond: Some(t),
            b_null: self.b_null,
            reduce: None,
            _s: PhantomData,
        }
    }

    /// A basis of `ker B` (this PE's rows, Euclidean orthonormal), projected out of every new LOBPCG direction
    /// (route (c)); under the hypothesis `A(ker B) ⊆ ker B` only.
    pub fn with_b_null(mut self, z: TallRef<'a, S>) -> Self {
        self.b_null = Some(z);
        self
    }

    /// The kind of `B`.
    pub fn b_kind(&self) -> BKind {
        self.b_kind
    }

    /// The operator `A` (for example for `Checkpointer::for_operator` in the checkpoint callback).
    pub fn a_mut(&mut self) -> &mut A {
        self.a
    }

    /// The operator `A`.
    pub fn a(&self) -> &A {
        self.a
    }
}

// ------------------------------------------------------------------------------------------------ options

/// Which end of the spectrum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Which {
    /// the lowest eigenvalues (default)
    #[default]
    Smallest,
    /// the highest (refused with `BKind::Semidefinite` and with a kernel count)
    Largest,
}

/// The residual tolerance, stated by the caller (no default).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum ResidualTol {
    /// `||A x - theta B x||_2 <= eta` with `x^H B x = 1`.
    Absolute(f64),
    /// `||r||_2 <= rtol (||A||_est + |theta| ||B||_est) ||x||_2`, with the estimates reported in
    /// [`EigResult::norm_est`].
    Backward(f64),
}

/// The kernel threshold `tau` of the count `#{theta <= tau}` (no default).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum KernelTol {
    /// `tau` itself
    Absolute(f64),
    /// `tau = r * lambda_max` (the method's upper bound or largest Ritz value)
    RelativeToMax(f64),
}

/// The upper end of ChFSI's filter interval.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum UpperBound {
    /// `theta_max + |beta_m s_m|` (plus `1e-12 |theta_max|`) of `steps` Lanczos steps with full
    /// reorthogonalisation (default 20).
    Lanczos {
        /// Lanczos steps
        steps: u32,
    },
    /// The caller's bound, for example the Gershgorin bound of a [`CsrOperator`]
    /// ([`CsrOperator::local_abs_row_sum_max`], reduced by max). A bound below `lambda_max` is detected (a Ritz value
    /// above it) and raised; the raises are counted.
    Given(f64),
}

/// Options of ChFSI.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ChFsiOpts {
    /// filter degree (default 32)
    pub degree: u32,
    /// the upper bound of the filter interval
    pub upper: UpperBound,
}

impl Default for ChFsiOpts {
    fn default() -> Self {
        Self {
            degree: 32,
            upper: UpperBound::Lanczos { steps: 20 },
        }
    }
}

impl ChFsiOpts {
    /// The defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Set `degree`.
    #[must_use]
    pub fn with_degree(mut self, d: u32) -> Self {
        self.degree = d;
        self
    }
    /// Set `upper`.
    #[must_use]
    pub fn with_upper(mut self, u: UpperBound) -> Self {
        self.upper = u;
        self
    }
}

/// Options of LOBPCG.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct LobpcgOpts {
    /// drop `B`-Gram eigenvalues below `svqb_drop * max` in SVQB (default 1e-14)
    pub svqb_drop: f64,
    /// `delta` of the built-in Jacobi of `A + delta B`; `None` (default): 0 for the first iteration, then
    /// `max((theta_{k+1} - theta_k) / 2, tol)` from the first Rayleigh-Ritz after it, fixed for the run
    pub shift: Option<f64>,
    /// the restart and checkpoint boundary: every `ckpt_every` iterations the products `AX, BX, AP, BP` are
    /// re-formed from fresh products and the checkpoint callback runs (default 50, at least 1)
    pub ckpt_every: u64,
    /// experimental: 11 -> 6 all-reduces per iteration, with different round-off. Each
    /// `orth_against` + SVQB pair becomes one all-reduce of `[X^H B Q ; Q^H B Q]` with the Gram corrected to
    /// `Q^H B Q - G^H G`, and for `B = I` the second `pre_orth` pass takes its norms by Pythagoras (an all-reduce
    /// fallback on cancellation). The orthonormality check before the Rayleigh-Ritz stays. Default `false`.
    pub fused: bool,
}

impl Default for LobpcgOpts {
    fn default() -> Self {
        Self {
            svqb_drop: 1e-14,
            shift: None,
            ckpt_every: 50,
            fused: false,
        }
    }
}

impl LobpcgOpts {
    /// The defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Set `svqb_drop`.
    #[must_use]
    pub fn with_svqb_drop(mut self, v: f64) -> Self {
        self.svqb_drop = v;
        self
    }
    /// Set `shift`.
    #[must_use]
    pub fn with_shift(mut self, v: Option<f64>) -> Self {
        self.shift = v;
        self
    }
    /// Set `ckpt_every`.
    #[must_use]
    pub fn with_ckpt_every(mut self, v: u64) -> Self {
        self.ckpt_every = v;
        self
    }
    /// Set `fused`.
    #[must_use]
    pub fn with_fused(mut self, v: bool) -> Self {
        self.fused = v;
        self
    }
}

/// How thick-restart Lanczos keeps its basis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EigenMode {
    /// a basis of `ncv` vectors (`0` = auto: `max(2 nev + 10, 30)`), thick restart keeping `ncv / 2` Ritz vectors
    ThickRestart {
        /// basis size
        ncv: usize,
    },
    /// no stored basis: not provided by this version (`Unsupported`)
    LowMemory {
        /// basis size
        ncv: usize,
        /// a second pass forms the vectors
        two_pass: bool,
    },
}

/// Options of thick-restart Lanczos (standard problems only).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct LanczosOpts {
    /// the basis mode (default `ThickRestart { ncv: 0 }`)
    pub mode: EigenMode,
    /// reorthogonalisation: `Full2` (default; `Adaptive` is not provided here: `Unsupported`)
    pub reorth: crate::krylov::Reorth,
    /// consecutive fresh-vector restarts, after `nev` pairs are locked, that find nothing new below `theta_nev`
    /// before the method stops (default 2). A fresh start that finds a lower eigenvalue resets the count; a run
    /// that cannot fill `nev` pairs in `max_iters` restarts fails with `NotConverged`.
    pub deflation_restarts: u32,
}

impl Default for LanczosOpts {
    fn default() -> Self {
        Self {
            mode: EigenMode::ThickRestart { ncv: 0 },
            reorth: crate::krylov::Reorth::Full2,
            deflation_restarts: 2,
        }
    }
}

impl LanczosOpts {
    /// The defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Set `mode`.
    #[must_use]
    pub fn with_mode(mut self, m: EigenMode) -> Self {
        self.mode = m;
        self
    }
    /// Set `deflation_restarts`.
    #[must_use]
    pub fn with_deflation_restarts(mut self, v: u32) -> Self {
        self.deflation_restarts = v;
        self
    }
}

/// The method.
#[derive(Clone, Debug, PartialEq, Default)]
#[non_exhaustive]
pub enum Method {
    /// ChFSI for standard problems and reducible `pencil_csr` pencils, LOBPCG for other pencils (default)
    #[default]
    Auto,
    /// Chebyshev-filtered subspace iteration (standard problems)
    ChFsi(ChFsiOpts),
    /// LOBPCG (standard problems and pencils)
    Lobpcg(LobpcgOpts),
    /// thick-restart Lanczos (standard problems)
    Lanczos(LanczosOpts),
}

/// Options of [`solve`]. `EigOpts::new(nev, tol)`; no `Copy`; checked by [`EigOpts::validate`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct EigOpts {
    /// `k`, the number of pairs (at least 1)
    pub nev: usize,
    /// the residual tolerance
    pub tol: ResidualTol,
    /// which end (default `Smallest`)
    pub which: Which,
    /// the method (default `Auto`)
    pub method: Method,
    /// block size; 0 = auto: `nev + max(8, ceil(nev / 4))` (at most the global length); otherwise at least `nev + 1`
    pub block: usize,
    /// growth cap; 0 = auto: `min(4 block, N)`; otherwise at least `block`
    pub max_block: usize,
    /// growth of the block when the kernel or the cluster at `theta_nev` fills it (default true; with `false`,
    /// `BlockTooSmall` at the first detection)
    pub grow: bool,
    /// the largest diagonal block of `B` the reduced route accepts (default 64)
    pub max_block_b: usize,
    /// the kernel count (default none)
    pub kernel: Option<KernelTol>,
    /// lock a pair when its residual is at most `lock_frac * tol` (default 0.1; 0 disables locking); in `[0, 1)`
    pub lock_frac: f64,
    /// outer iterations (ChFSI), iterations (LOBPCG), restarts (Lanczos) (default 1000)
    pub max_iters: u64,
    /// the start block: column `j` is `2 seed::uniform(seed, j, global row) - 1` (P-independent; a grown column is
    /// the same whenever it is added)
    pub seed: u64,
    /// return the vectors (default true)
    pub want_vectors: bool,
    /// passed to the orthonormalisation (`par` off by default)
    pub tsqr: TsqrOpts,
    /// local block kernels on the caller's rayon pool (default false: enable inside `pool.install`; it never
    /// changes results)
    pub par: bool,
}

impl EigOpts {
    /// `nev` pairs to `tol`, every other option at its default.
    pub fn new(nev: usize, tol: ResidualTol) -> Self {
        Self {
            nev,
            tol,
            which: Which::Smallest,
            method: Method::Auto,
            block: 0,
            max_block: 0,
            grow: true,
            max_block_b: 64,
            kernel: None,
            lock_frac: 0.1,
            max_iters: 1000,
            seed: 0x5eed_0051,
            want_vectors: true,
            tsqr: TsqrOpts::default(),
            par: false,
        }
    }
    /// Set `which`.
    #[must_use]
    pub fn with_which(mut self, w: Which) -> Self {
        self.which = w;
        self
    }
    /// Set `method`.
    #[must_use]
    pub fn with_method(mut self, m: Method) -> Self {
        self.method = m;
        self
    }
    /// Set `block`.
    #[must_use]
    pub fn with_block(mut self, b: usize) -> Self {
        self.block = b;
        self
    }
    /// Set `max_block`.
    #[must_use]
    pub fn with_max_block(mut self, b: usize) -> Self {
        self.max_block = b;
        self
    }
    /// Set `grow`.
    #[must_use]
    pub fn with_grow(mut self, g: bool) -> Self {
        self.grow = g;
        self
    }
    /// Set `max_block_b`.
    #[must_use]
    pub fn with_max_block_b(mut self, b: usize) -> Self {
        self.max_block_b = b;
        self
    }
    /// Set `kernel`.
    #[must_use]
    pub fn with_kernel(mut self, k: Option<KernelTol>) -> Self {
        self.kernel = k;
        self
    }
    /// Set `lock_frac`.
    #[must_use]
    pub fn with_lock_frac(mut self, f: f64) -> Self {
        self.lock_frac = f;
        self
    }
    /// Set `max_iters`.
    #[must_use]
    pub fn with_max_iters(mut self, m: u64) -> Self {
        self.max_iters = m;
        self
    }
    /// Set `seed`.
    #[must_use]
    pub fn with_seed(mut self, s: u64) -> Self {
        self.seed = s;
        self
    }
    /// Set `want_vectors`.
    #[must_use]
    pub fn with_want_vectors(mut self, w: bool) -> Self {
        self.want_vectors = w;
        self
    }
    /// Set `tsqr`.
    #[must_use]
    pub fn with_tsqr(mut self, t: TsqrOpts) -> Self {
        self.tsqr = t;
        self
    }
    /// Set `par` (default false: enable inside `pool.install`; results do not depend on it).
    #[must_use]
    pub fn with_par(mut self, p: bool) -> Self {
        self.par = p;
        self
    }

    /// The block size `block` resolves to (before the cap at the global length).
    pub fn block_for(&self) -> usize {
        if self.block > 0 {
            self.block
        } else {
            self.nev + 8usize.max(self.nev.div_ceil(4))
        }
    }

    /// `nev >= 1`; `block` 0 or `>= nev + 1`; `max_block` 0 or `>= block`; `lock_frac` in `[0, 1)`; tolerances
    /// finite and positive; a kernel count only with `Smallest`; `max_block_b >= 1`; ChFSI `degree >= 1`, Lanczos
    /// bound steps `>= 1` and a finite given bound; LOBPCG `svqb_drop` in `(0, 1)`, a finite shift,
    /// `ckpt_every >= 1`; Lanczos `ncv` 0 or `>= nev + 2`.
    pub fn validate(&self) -> Result<(), &'static str> {
        let pos = |x: f64| x.is_finite() && x > 0.0;
        if self.nev == 0 {
            return Err("EigOpts: nev must be at least 1");
        }
        if self.block != 0 && self.block < self.nev + 1 {
            return Err("EigOpts: block must be 0 (auto) or at least nev + 1");
        }
        if self.max_block != 0 && self.max_block < self.block_for() {
            return Err("EigOpts: max_block must be 0 (auto) or at least the block size");
        }
        if !(self.lock_frac >= 0.0 && self.lock_frac < 1.0) {
            return Err("EigOpts: lock_frac must lie in [0, 1)");
        }
        match self.tol {
            ResidualTol::Absolute(t) | ResidualTol::Backward(t) if pos(t) => {}
            _ => return Err("EigOpts: the residual tolerance must be finite and positive"),
        }
        match self.kernel {
            Some(KernelTol::Absolute(t)) if !(t.is_finite() && t >= 0.0) => {
                return Err("EigOpts: the kernel threshold must be finite and non-negative");
            }
            Some(KernelTol::RelativeToMax(t)) if !pos(t) => {
                return Err("EigOpts: the relative kernel threshold must be finite and positive");
            }
            _ => {}
        }
        if self.kernel.is_some() && self.which == Which::Largest {
            return Err("EigOpts: a kernel count needs Which::Smallest");
        }
        if self.max_block_b == 0 {
            return Err("EigOpts: max_block_b must be at least 1");
        }
        self.tsqr.validate()?;
        match &self.method {
            Method::ChFsi(c) => {
                if c.degree == 0 {
                    return Err("ChFsiOpts: degree must be at least 1");
                }
                match c.upper {
                    UpperBound::Lanczos { steps: 0 } => {
                        return Err("ChFsiOpts: Lanczos steps must be at least 1");
                    }
                    UpperBound::Given(v) if !v.is_finite() => {
                        return Err("ChFsiOpts: the given bound must be finite");
                    }
                    _ => {}
                }
            }
            Method::Lobpcg(l) => {
                if !(l.svqb_drop > 0.0 && l.svqb_drop < 1.0) {
                    return Err("LobpcgOpts: svqb_drop must lie in (0, 1)");
                }
                if l.shift.is_some_and(|s| !s.is_finite()) {
                    return Err("LobpcgOpts: the shift must be finite");
                }
                if l.ckpt_every == 0 {
                    return Err("LobpcgOpts: ckpt_every must be at least 1");
                }
            }
            Method::Lanczos(l) => match l.mode {
                EigenMode::ThickRestart { ncv } | EigenMode::LowMemory { ncv, .. }
                    if ncv != 0 && ncv < self.nev + 2 =>
                {
                    return Err("LanczosOpts: ncv must be 0 (auto) or at least nev + 2");
                }
                _ => {}
            },
            Method::Auto => {}
        }
        Ok(())
    }

    /// The options that change the bits of a run, as checkpoint identity entries (`eig_*`): add them to the
    /// checkpoint's identity so that a checkpoint of another configuration is refused.
    pub fn identity_entries(&self) -> Vec<(String, String)> {
        let tol = match self.tol {
            ResidualTol::Absolute(t) => format!("abs:{:016x}", t.to_bits()),
            ResidualTol::Backward(t) => format!("bwd:{:016x}", t.to_bits()),
        };
        let method = match &self.method {
            Method::Auto => "auto".to_string(),
            Method::ChFsi(c) => format!("chfsi:{}:{:?}", c.degree, c.upper),
            Method::Lobpcg(l) => format!(
                "lobpcg:{:016x}:{:?}:{}",
                l.svqb_drop.to_bits(),
                l.shift.map(f64::to_bits),
                l.ckpt_every
            ),
            Method::Lanczos(l) => format!("lanczos:{:?}:{}", l.mode, l.deflation_restarts),
        };
        let kernel = match self.kernel {
            None => "none".to_string(),
            Some(KernelTol::Absolute(t)) => format!("abs:{:016x}", t.to_bits()),
            Some(KernelTol::RelativeToMax(t)) => format!("rel:{:016x}", t.to_bits()),
        };
        vec![
            ("eig_nev".into(), self.nev.to_string()),
            ("eig_tol".into(), tol),
            ("eig_which".into(), format!("{:?}", self.which)),
            ("eig_method".into(), method),
            (
                "eig_block".into(),
                format!("{}:{}:{}", self.block, self.max_block, self.grow),
            ),
            (
                "eig_lock".into(),
                format!("{:016x}", self.lock_frac.to_bits()),
            ),
            ("eig_seed".into(), format!("{:016x}", self.seed)),
            ("eig_kernel".into(), kernel),
            ("eig_tsqr".into(), format!("{}", self.tsqr.chunk_rows)),
            // the local dense kernels: their bits are part of the run's identity
            (
                "eig_gemm".into(),
                crate::dense::gemm::kernel_id().to_string(),
            ),
        ]
    }
}

// ------------------------------------------------------------------------------------------------ results

/// The route a run took (what `Auto` chose).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Route {
    /// ChFSI on the operator
    ChFsi,
    /// [`BlockReduction`] then ChFSI on `M = T^H A T`
    ChFsiReduced,
    /// LOBPCG
    Lobpcg,
    /// thick-restart Lanczos
    Lanczos,
}

impl Route {
    fn code(self) -> u64 {
        match self {
            Route::ChFsi => 0,
            Route::ChFsiReduced => 1,
            Route::Lobpcg => 2,
            Route::Lanczos => 3,
        }
    }
    fn from_code(c: u64) -> Option<Self> {
        Some(match c {
            0 => Route::ChFsi,
            1 => Route::ChFsiReduced,
            2 => Route::Lobpcg,
            3 => Route::Lanczos,
            _ => return None,
        })
    }
}

/// The norm estimates behind a `Backward` tolerance.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
#[non_exhaustive]
pub struct NormEst {
    /// `||A||` (spectral, estimated)
    pub a: f64,
    /// `||B||` (1 for a standard problem)
    pub b: f64,
}

/// The result, on every PE.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct EigResult<S> {
    /// `nev` eigenvalues, ascending for `Smallest`, descending for `Largest`; replicated, bitwise equal on every PE
    pub values: Vec<f64>,
    /// `||A x - theta B x||_2` with `x^H B x = 1`, from fresh products (replicated)
    pub residuals: Vec<f64>,
    /// this PE's rows of `X` (`n x nev`, `X^H B X = I`), in the operator's layout (the pencil's on the reduced route)
    pub vectors: Option<DistTallMat<S>>,
    /// `#{theta <= tau}` when a kernel threshold was given
    pub kernel_dim: Option<usize>,
    /// `min_i |theta_i - tau| / rho_i` (`rho_i` the residual, on the reduced route that of `M`); above 1 the count is
    /// firm
    pub kernel_margin: Option<f64>,
    /// the `tau` used
    pub tau: Option<f64>,
    /// the norm estimates
    pub norm_est: NormEst,
    /// the route taken
    pub route: Route,
    /// on the reduced route: the rank of every diagonal block of `B`, in block order (blocks numbered by their
    /// smallest row)
    pub block_ranks: Option<Vec<u64>>,
}

impl<S> EigResult<S> {
    /// The vectors.
    pub fn x(&self) -> Option<&DistTallMat<S>> {
        self.vectors.as_ref()
    }
    /// The vectors, by value.
    pub fn into_x(self) -> Option<DistTallMat<S>> {
        self.vectors
    }
}

/// Deterministic counters (bitwise equal on every PE, checkpointed).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct EigCounts {
    /// outer iterations (ChFSI), iterations (LOBPCG), Lanczos steps
    pub iterations: u64,
    /// restarts (LOBPCG boundaries, Lanczos thick restarts)
    pub restarts: u64,
    /// column products with `A`
    pub products_a: u64,
    /// column products with `B`
    pub products_b: u64,
    /// column applications of the preconditioner
    pub precond_applies: u64,
    /// orthonormalisations by TSQR
    pub tsqr_calls: u64,
    /// directions dropped by SVQB
    pub svqb_dropped: u64,
    /// pairs locked at the end
    pub locked: u64,
    /// the final block size
    pub block: u64,
    /// block growths
    pub growths: u64,
    /// filter degree (ChFSI)
    pub degree: u32,
    /// the filter interval `(lower, upper)` at the end (ChFSI)
    pub bounds: (f64, f64),
    /// raises of the upper bound (a Ritz value above it, or an invariant block)
    pub bound_raises: u64,
    /// re-orthonormalisations for drift (`|x_j^H x_j - 1| > 1e-12`) or a defective `B`-Gram
    pub reorth: u64,
    /// the shift `delta` of the built-in preconditioner (LOBPCG)
    pub delta: f64,
    /// fresh-vector restarts (Lanczos)
    pub deflation_restarts: u64,
    /// the largest returned residual
    pub max_residual: f64,
    /// the route
    pub route: Option<Route>,
    /// on the reduced route: `||T^H A N||_F / (u ||A||_inf ||T||_2^2 sqrt(dI))` (the `A(ker B) ⊆ ker B` check)
    pub ker_b_ratio: f64,
    /// retries of a replicated dense `eigh` on `H + sigma I` after a `Tridiag` failure, in every method of the
    /// solve (Rayleigh-Ritz, SVQB and the `P` basis of LOBPCG, the Lanczos projected matrix, the bound
    /// tridiagonal); setup objects (`BlockReduction`, `BlockJacobi`) are not counted
    pub eigh_retries: u64,
}

/// The names of [`EigCounts::entries`], in order.
const COUNT_NAMES: [&str; 21] = [
    "iterations",
    "restarts",
    "products_a",
    "products_b",
    "precond_applies",
    "tsqr_calls",
    "svqb_dropped",
    "locked",
    "block",
    "growths",
    "degree",
    "bounds_lo",
    "bounds_hi",
    "bound_raises",
    "reorth",
    "delta",
    "deflation_restarts",
    "max_residual",
    "route",
    "ker_b_ratio",
    "eigh_retries",
];

impl EigCounts {
    /// Every counter as a stable `(name, value)` pair, for a checkpoint: integers as they are, floats as their bit
    /// patterns (`f64::to_bits`), `bounds` as `bounds_lo` and `bounds_hi`, `route` as 0 (none) or 1 + its code
    /// (`ChFsi` 1, `ChFsiReduced` 2, `Lobpcg` 3, `Lanczos` 4). Names are only ever added.
    pub fn entries(&self) -> Vec<(&'static str, u64)> {
        let vals = [
            self.iterations,
            self.restarts,
            self.products_a,
            self.products_b,
            self.precond_applies,
            self.tsqr_calls,
            self.svqb_dropped,
            self.locked,
            self.block,
            self.growths,
            u64::from(self.degree),
            self.bounds.0.to_bits(),
            self.bounds.1.to_bits(),
            self.bound_raises,
            self.reorth,
            self.delta.to_bits(),
            self.deflation_restarts,
            self.max_residual.to_bits(),
            self.route.map_or(0, |r| r.code() + 1),
            self.ker_b_ratio.to_bits(),
            self.eigh_retries,
        ];
        COUNT_NAMES.iter().copied().zip(vals).collect()
    }

    /// The inverse of [`Self::entries`], bitwise. A missing name reads as 0 (so a checkpoint written before a counter
    /// was added still loads); an unknown name, a repeated name, a `degree` above `u32::MAX` or an unknown route code
    /// is an error.
    pub fn from_entries<'a, I>(entries: I) -> Result<Self, &'static str>
    where
        I: IntoIterator<Item = (&'a str, u64)>,
    {
        let mut v = [0u64; COUNT_NAMES.len()];
        let mut seen = [false; COUNT_NAMES.len()];
        for (k, x) in entries {
            let i = COUNT_NAMES
                .iter()
                .position(|&n| n == k)
                .ok_or("EigCounts: unknown entry")?;
            if seen[i] {
                return Err("EigCounts: repeated entry");
            }
            seen[i] = true;
            v[i] = x;
        }
        let f = f64::from_bits;
        Ok(Self {
            iterations: v[0],
            restarts: v[1],
            products_a: v[2],
            products_b: v[3],
            precond_applies: v[4],
            tsqr_calls: v[5],
            svqb_dropped: v[6],
            locked: v[7],
            block: v[8],
            growths: v[9],
            degree: u32::try_from(v[10]).map_err(|_| "EigCounts: degree out of range")?,
            bounds: (f(v[11]), f(v[12])),
            bound_raises: v[13],
            reorth: v[14],
            delta: f(v[15]),
            deflation_restarts: v[16],
            max_residual: f(v[17]),
            route: match v[18] {
                0 => None,
                c => Some(Route::from_code(c - 1).ok_or("EigCounts: bad route")?),
            },
            ker_b_ratio: f(v[19]),
            eigh_retries: v[20],
        })
    }

    /// Field-by-field equality, floats by bits.
    pub fn bitwise_eq(&self, o: &Self) -> bool {
        let f = |a: f64, b: f64| a.to_bits() == b.to_bits();
        self.iterations == o.iterations
            && self.restarts == o.restarts
            && self.products_a == o.products_a
            && self.products_b == o.products_b
            && self.precond_applies == o.precond_applies
            && self.tsqr_calls == o.tsqr_calls
            && self.svqb_dropped == o.svqb_dropped
            && self.locked == o.locked
            && self.block == o.block
            && self.growths == o.growths
            && self.degree == o.degree
            && f(self.bounds.0, o.bounds.0)
            && f(self.bounds.1, o.bounds.1)
            && self.bound_raises == o.bound_raises
            && self.reorth == o.reorth
            && f(self.delta, o.delta)
            && self.deflation_restarts == o.deflation_restarts
            && f(self.max_residual, o.max_residual)
            && self.route == o.route
            && f(self.ker_b_ratio, o.ker_b_ratio)
            && self.eigh_retries == o.eigh_retries
    }
}

/// Seconds on this PE (informational).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct EigTimings {
    /// operator products
    pub spmm: f64,
    /// orthonormalisation (CGS2, TSQR, SVQB)
    pub orth: f64,
    /// Rayleigh-Ritz (Grams, all-reduces, `eigh`, rotations)
    pub rr: f64,
    /// preconditioner
    pub precond: f64,
    /// the final verification
    pub verify: f64,
    /// the checkpoint callback
    pub ckpt: f64,
    /// the block reduction (reduced route)
    pub reduce: f64,
    /// the whole call
    pub total: f64,
}

/// Statistics.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct EigStats {
    /// deterministic counters
    pub counts: EigCounts,
    /// this PE's seconds
    pub timings: EigTimings,
}

/// Which operator failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum EigApplyError<A, B, T> {
    /// `A`
    A(A),
    /// `B`
    B(B),
    /// the preconditioner
    Precond(T),
}

impl<A: fmt::Display, B: fmt::Display, T: fmt::Display> fmt::Display for EigApplyError<A, B, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EigApplyError::A(e) => write!(f, "A: {e}"),
            EigApplyError::B(e) => write!(f, "B: {e}"),
            EigApplyError::Precond(e) => write!(f, "preconditioner: {e}"),
        }
    }
}

impl<A, B, T> std::error::Error for EigApplyError<A, B, T>
where
    A: std::error::Error + 'static,
    B: std::error::Error + 'static,
    T: std::error::Error + 'static,
{
}

/// The failures of the eigensolvers.
#[derive(Debug)]
#[non_exhaustive]
pub enum EigenFailure {
    /// `max_iters` reached: raise it, or resume from the last checkpoint (the last `EigStep` has the partial pairs)
    NotConverged {
        /// iterations done
        iterations: u64,
        /// wanted pairs converged
        converged: usize,
        /// the largest residual of the wanted pairs
        max_residual: f64,
    },
    /// The kernel or a cluster does not fit the block at `max_block` (or growth is off); Lanczos: fresh restarts
    /// keep finding new pairs (`block: 1`)
    BlockTooSmall {
        /// the size of the kernel or cluster seen
        kernel_or_cluster: usize,
        /// the block size
        block: usize,
    },
    /// `B` not positive on the block (`BKind::Spd`), or SVQB dropped every direction
    BNotPositive {
        /// where
        what: &'static str,
    },
    /// [`BlockReduction`]: the caller's rank of `B` differs from the blockwise one
    RankMismatch {
        /// the caller's
        expected: u64,
        /// the blockwise
        got: u64,
    },
    /// a NaN or infinity
    NonFinite {
        /// where
        what: &'static str,
    },
    /// a local dense kernel failed (on every PE alike)
    Dense(DenseError),
    /// the orthonormalisation failed
    Tsqr(TsqrFailure),
}

impl fmt::Display for EigenFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EigenFailure::NotConverged {
                iterations,
                converged,
                max_residual,
            } => write!(
                f,
                "not converged after {iterations} iterations ({converged} pairs, largest residual {max_residual:e})"
            ),
            EigenFailure::BlockTooSmall {
                kernel_or_cluster,
                block,
            } => write!(
                f,
                "the kernel or cluster ({kernel_or_cluster}) does not fit the block ({block})"
            ),
            EigenFailure::BNotPositive { what } => write!(f, "B is not positive: {what}"),
            EigenFailure::RankMismatch { expected, got } => {
                write!(f, "rank of B: {got} blockwise, {expected} expected")
            }
            EigenFailure::NonFinite { what } => write!(f, "non-finite value: {what}"),
            EigenFailure::Dense(e) => write!(f, "dense kernel: {e}"),
            EigenFailure::Tsqr(e) => write!(f, "orthonormalisation: {e}"),
        }
    }
}

impl std::error::Error for EigenFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            EigenFailure::Dense(e) => Some(e),
            EigenFailure::Tsqr(e) => Some(e),
            _ => None,
        }
    }
}

impl<E> From<EigenFailure> for SolverError<E, EigenFailure> {
    fn from(k: EigenFailure) -> Self {
        SolverError::Method(k)
    }
}

/// The error of the eigensolvers.
pub type EigenError<A, B, T> = SolverError<EigApplyError<A, B, T>, EigenFailure>;

/// A TSQR error in the eigensolver's terms: the common variants keep their meaning (`Comm`, `Remote`,
/// `Unsupported`, ...), the family failure becomes [`EigenFailure::Tsqr`] (a dense failure `Dense`).
pub(crate) fn from_tsqr<E>(e: TsqrError) -> SolverError<E, EigenFailure> {
    e.widen::<E>().map_method(|k| match k {
        TsqrFailure::Dense(d) => EigenFailure::Dense(d),
        k => EigenFailure::Tsqr(k),
    })
}

// ------------------------------------------------------------------------------------------------ resume

/// Where a run stands at a checkpoint boundary, with this PE's state block. Floats are kept as bit patterns by
/// [`EigCursor::entries`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct EigCursor<S> {
    /// the route
    pub route: Route,
    /// iteration at the boundary
    pub iteration: u64,
    /// columns of the state block
    pub block: usize,
    /// the Ritz values of the block
    pub theta: Vec<f64>,
    /// the residual norms behind the lock decisions
    pub residuals: Vec<f64>,
    /// the lock mask (ChFSI, LOBPCG)
    pub locked: Vec<bool>,
    /// the filter interval (ChFSI)
    pub bounds: (f64, f64),
    /// the preconditioner shift (LOBPCG)
    pub delta: f64,
    /// method-specific integers (Lanczos: locked pairs, restarts without a find, kept vectors, ...)
    pub ints: Vec<u64>,
    /// method-specific floats (Lanczos: the arrowhead coefficients and locked values)
    pub floats: Vec<f64>,
    /// this PE's state: `local_len x block`, row-major (ChFSI: X; LOBPCG: [X | P]; Lanczos: [locked | kept | r])
    pub state: Vec<S>,
}

impl<S: Scalar> EigCursor<S> {
    /// A cursor from its entries ([`Self::entries`]) and this PE's state block (for a resume).
    pub fn from_entries(entries: &[(String, String)], state: Vec<S>) -> Result<Self, &'static str> {
        let get = |k: &str| {
            entries
                .iter()
                .find(|(a, _)| a == k)
                .map(|(_, v)| v.as_str())
                .ok_or("EigCursor: missing entry")
        };
        let u = |s: &str| u64::from_str_radix(s, 16).map_err(|_| "EigCursor: bad number");
        let fl = |s: &str| -> Result<Vec<f64>, &'static str> {
            if s.is_empty() {
                return Ok(Vec::new());
            }
            s.split(',').map(|t| u(t).map(f64::from_bits)).collect()
        };
        let it = |s: &str| -> Result<Vec<u64>, &'static str> {
            if s.is_empty() {
                return Ok(Vec::new());
            }
            s.split(',').map(u).collect()
        };
        let bounds = fl(get("eigc_bounds")?)?;
        Ok(Self {
            route: Route::from_code(u(get("eigc_route")?)?).ok_or("EigCursor: bad route")?,
            iteration: u(get("eigc_iteration")?)?,
            block: u(get("eigc_block")?)? as usize,
            theta: fl(get("eigc_theta")?)?,
            residuals: fl(get("eigc_residuals")?)?,
            locked: it(get("eigc_locked")?)?
                .into_iter()
                .map(|v| v != 0)
                .collect(),
            bounds: (
                *bounds.first().ok_or("EigCursor: bad bounds")?,
                *bounds.get(1).ok_or("EigCursor: bad bounds")?,
            ),
            delta: *fl(get("eigc_delta")?)?
                .first()
                .ok_or("EigCursor: bad delta")?,
            ints: it(get("eigc_ints")?)?,
            floats: fl(get("eigc_floats")?)?,
            state,
        })
    }

    /// The cursor's fields (not the state block) as checkpoint `state` entries, floats as hex bit patterns.
    pub fn entries(&self) -> Vec<(String, String)> {
        let fl = |v: &[f64]| {
            v.iter()
                .map(|x| format!("{:x}", x.to_bits()))
                .collect::<Vec<_>>()
                .join(",")
        };
        let it = |v: &[u64]| {
            v.iter()
                .map(|x| format!("{x:x}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        vec![
            ("eigc_route".into(), format!("{:x}", self.route.code())),
            ("eigc_iteration".into(), format!("{:x}", self.iteration)),
            ("eigc_block".into(), format!("{:x}", self.block)),
            ("eigc_theta".into(), fl(&self.theta)),
            ("eigc_residuals".into(), fl(&self.residuals)),
            (
                "eigc_locked".into(),
                it(&self.locked.iter().map(|&b| b as u64).collect::<Vec<_>>()),
            ),
            ("eigc_bounds".into(), fl(&[self.bounds.0, self.bounds.1])),
            ("eigc_delta".into(), fl(&[self.delta])),
            ("eigc_ints".into(), it(&self.ints)),
            ("eigc_floats".into(), fl(&self.floats)),
        ]
    }
}

/// Passed to the checkpoint callback at every boundary.
#[derive(Debug)]
#[non_exhaustive]
pub struct EigStep<'a, S> {
    cursor: &'a EigCursor<S>,
    counts: &'a EigCounts,
}

impl<'a, S: Scalar> EigStep<'a, S> {
    /// The cursor (with this PE's state block): clone it to keep it.
    pub fn cursor(&self) -> &'a EigCursor<S> {
        self.cursor
    }
    /// The deterministic counters so far.
    pub fn counts(&self) -> &'a EigCounts {
        self.counts
    }
    /// This PE's state block (`local_len x cursor().block`).
    pub fn state_block(&self) -> &'a [S] {
        &self.cursor.state
    }
}

// ------------------------------------------------------------------------------------------------ entry points

/// **Collective.** The `nev` lowest (or highest) eigenpairs of the problem (see the [module documentation](self)).
#[allow(clippy::type_complexity)]
pub fn solve<S, A, B, T, C>(
    comm: &mut C,
    p: &mut Problem<'_, S, A, B, T>,
    opts: &EigOpts,
) -> Result<Outcome<EigResult<S>, EigStats>, EigenError<A::Error, B::Error, T::Error>>
where
    S: Scalar,
    A: LinearOperator<S>,
    B: LinearOperator<S>,
    T: Preconditioner<S>,
    C: Comm,
{
    if let (Some(hook), Method::Auto) = (p.reduce, &opts.method)
        && p.b.is_some()
    {
        let local = opts.validate().map_err(SolverError::InvalidOpts);
        agree(comm, local, false)?;
        let kind = p.b_kind;
        let a: &mut A = p.a;
        let b: &mut B = p.b.as_deref_mut().ok_or(SolverError::Remote)?;
        let dc: &mut dyn Comm = comm;
        match hook(a, b, kind, dc, opts) {
            Ok(Some(out)) => return Ok(out),
            Ok(None) => {
                let mut q = Problem {
                    a: &mut *p.a,
                    b: p.b.as_deref_mut(),
                    b_kind: p.b_kind,
                    precond: p.precond.as_deref_mut(),
                    b_null: p.b_null.clone(),
                    reduce: None,
                    _s: PhantomData,
                };
                return solve_resumable(comm, &mut q, opts, None, |_, _, _| Ok(()));
            }
            Err(e) => return Err(e.widen()),
        }
    }
    solve_resumable(comm, p, opts, None, |_, _, _| Ok(()))
}

/// **Collective.** [`solve`], caller-driven resumable: `start` continues from a checkpointed cursor (with this PE's
/// state block) and the counts at that point; `ckpt(problem, comm, step)` is called on every PE at every boundary
/// (ChFSI: after each Rayleigh-Ritz; LOBPCG: every `ckpt_every` iterations; Lanczos: after each thick restart).
/// A resumed run at the same PE count and layout gives bitwise the uninterrupted run's result and counts.
#[allow(clippy::type_complexity)]
pub fn solve_resumable<S, A, B, T, C, F>(
    comm: &mut C,
    p: &mut Problem<'_, S, A, B, T>,
    opts: &EigOpts,
    start: Option<Start<EigCursor<S>, EigCounts>>,
    ckpt: F,
) -> Result<Outcome<EigResult<S>, EigStats>, EigenError<A::Error, B::Error, T::Error>>
where
    S: Scalar,
    A: LinearOperator<S>,
    B: LinearOperator<S>,
    T: Preconditioner<S>,
    C: Comm,
    F: FnMut(&mut Problem<'_, S, A, B, T>, &mut C, EigStep<'_, S>) -> Result<(), CallbackError>,
{
    resumable_inner(comm, p, opts, start, ckpt)
}

/// [`solve_resumable`] over any communicator (also unsized: the reduced route runs on a `&mut dyn Comm`).
#[allow(clippy::type_complexity)]
pub(crate) fn resumable_inner<S, A, B, T, C, F>(
    comm: &mut C,
    p: &mut Problem<'_, S, A, B, T>,
    opts: &EigOpts,
    start: Option<Start<EigCursor<S>, EigCounts>>,
    mut ckpt: F,
) -> Result<Outcome<EigResult<S>, EigStats>, EigenError<A::Error, B::Error, T::Error>>
where
    S: Scalar,
    A: LinearOperator<S>,
    B: LinearOperator<S>,
    T: Preconditioner<S>,
    C: Comm + ?Sized,
    F: FnMut(&mut Problem<'_, S, A, B, T>, &mut C, EigStep<'_, S>) -> Result<(), CallbackError>,
{
    let t0 = Instant::now();
    // one agreement of the options, the layout, the operators' properties and the start
    let n = p.a.local_len();
    let checked: Result<Route, EigenError<A::Error, B::Error, T::Error>> = (|| {
        opts.validate().map_err(SolverError::InvalidOpts)?;
        let route = pick_route(p, opts)?;
        if !p.a.properties().hermitian {
            return Err(SolverError::InvalidInput(
                "eigen: A must declare itself Hermitian (properties().hermitian)",
            ));
        }
        if let Some(b) = p.b.as_ref() {
            if !b.properties().hermitian {
                return Err(SolverError::InvalidInput(
                    "eigen: B must declare itself Hermitian",
                ));
            }
            if b.local_range() != p.a.local_range() || b.global_len() != p.a.global_len() {
                return Err(SolverError::Shape {
                    what: "B layout",
                    expected: p.a.local_range().start,
                    got: b.local_range().start,
                });
            }
        }
        if let Some(t) = p.precond.as_ref()
            && (t.local_range() != p.a.local_range() || !t.is_fixed())
        {
            return Err(SolverError::InvalidInput(
                "eigen: the preconditioner must have A's layout and be fixed",
            ));
        }
        if let Some(z) = p.b_null.as_ref()
            && z.local_range() != p.a.local_range()
        {
            return Err(SolverError::InvalidInput(
                "eigen: the null basis must have A's layout",
            ));
        }
        if p.b_kind == BKind::Semidefinite && opts.which == Which::Largest {
            return Err(SolverError::InvalidOpts(
                "eigen: Which::Largest with a semidefinite B (infinite eigenvalues)",
            ));
        }
        if let Some(s) = &start {
            if s.cursor.route != route {
                return Err(SolverError::InvalidInput(
                    "eigen: the start cursor is of another route",
                ));
            }
            if s.cursor.state.len() != n * s.cursor.block {
                return Err(SolverError::Shape {
                    what: "cursor state block",
                    expected: (n * s.cursor.block) as u64,
                    got: s.cursor.state.len() as u64,
                });
            }
        }
        Ok(route)
    })();
    let (local, route) = match checked {
        Ok(r) => (Ok(()), Some(r)),
        Err(e) => (Err(e), None),
    };
    let _ = agree_entry(comm, local, &*p.a)?;
    let route = route.ok_or(SolverError::Remote)?;
    let resumed = start.is_some();
    let mut run = Run::new(comm, opts, p.a.global_len(), p.a.local_range());
    run.counts.route = Some(route);
    let mut res = match route {
        Route::ChFsi => chfsi::run(&mut run, p, opts, start, &mut ckpt)?,
        Route::Lobpcg => lobpcg::run(&mut run, p, opts, start, &mut ckpt)?,
        Route::Lanczos => lanczos::run(&mut run, p, opts, start, &mut ckpt)?,
        Route::ChFsiReduced => {
            return Err(SolverError::Unsupported(
                "eigen: the reduced route is not resumable here",
            ));
        }
    };
    res.route = route;
    run.tm.total = t0.elapsed().as_secs_f64();
    let stats = EigStats {
        counts: run.counts,
        timings: run.tm,
    };
    Ok(Outcome::new(res, stats, resumed))
}

/// The route of a resumable run (no reduction).
fn pick_route<S: Scalar, A, B, T, E>(
    p: &Problem<'_, S, A, B, T>,
    opts: &EigOpts,
) -> Result<Route, SolverError<E, EigenFailure>> {
    let pencil = p.b.is_some();
    match &opts.method {
        Method::Auto if p.reduce.is_some() && pencil => Err(SolverError::Unsupported(
            "eigen: Method::Auto on a pencil_csr problem takes the reduced route, which solve_resumable does not: \
             call BlockReduction and resume on M",
        )),
        Method::Auto if pencil => Ok(Route::Lobpcg),
        Method::Auto | Method::ChFsi(_) if !pencil => Ok(Route::ChFsi),
        Method::ChFsi(_) => Err(SolverError::Unsupported(
            "eigen: ChFSI on a general pencil (needs B^-1): use LOBPCG, or BlockReduction",
        )),
        Method::Lobpcg(_) => Ok(Route::Lobpcg),
        Method::Lanczos(l) => {
            if pencil {
                Err(SolverError::Unsupported(
                    "eigen: Lanczos on a pencil (needs B^-1): use LOBPCG, or BlockReduction",
                ))
            } else if matches!(l.mode, EigenMode::LowMemory { .. }) {
                Err(SolverError::Unsupported(
                    "eigen: LanczosOpts LowMemory is not provided by this version",
                ))
            } else if !matches!(l.reorth, crate::krylov::Reorth::Full2) {
                Err(SolverError::Unsupported(
                    "eigen: Lanczos supports Reorth::Full2 only",
                ))
            } else {
                Ok(Route::Lanczos)
            }
        }
        Method::Auto => Ok(Route::Lobpcg),
    }
}

// ------------------------------------------------------------------------------------------------ the run context

/// The errors of a run on `(A, B, T)`.
pub(crate) type Err<S, A, B, T> = EigenError<
    <A as LinearOperator<S>>::Error,
    <B as LinearOperator<S>>::Error,
    <T as Preconditioner<S>>::Error,
>;

/// The state shared by the methods: the communicator, the counters, the layout.
pub(crate) struct Run<'c, C: ?Sized> {
    pub comm: &'c mut C,
    pub counts: EigCounts,
    pub tm: EigTimings,
    pub par: bool,
    pub neg: bool,
    pub n: usize,
    pub global: u64,
    pub range: Range<u64>,
    pub tsqr: TsqrOpts,
}

impl<'c, C: Comm + ?Sized> Run<'c, C> {
    pub(crate) fn new(comm: &'c mut C, opts: &EigOpts, global: u64, range: Range<u64>) -> Self {
        let n = (range.end - range.start) as usize;
        Self {
            comm,
            counts: EigCounts::default(),
            tm: EigTimings::default(),
            par: opts.par,
            neg: opts.which == Which::Largest,
            n,
            global,
            range,
            tsqr: opts.tsqr.clone(),
        }
    }

    /// `Y = A X` (`w` columns), negated for `Which::Largest`; agreed if `A` can fail.
    pub(crate) fn ap<S: Scalar, A: LinearOperator<S>, E2, E3>(
        &mut self,
        a: &mut A,
        w: usize,
        x: &[S],
        y: &mut [S],
    ) -> Result<(), EigenError<A::Error, E2, E3>> {
        let _ph = crate::comm::profile::enter("spmm");
        let t = Instant::now();
        let r = a.apply_block(w, x, y);
        self.counts.products_a += w as u64;
        agree(
            self.comm,
            r.map_err(|e| SolverError::Operator(EigApplyError::A(e))),
            !fallible::<A::Error>(),
        )?;
        if self.neg {
            for v in y.iter_mut() {
                *v = -*v;
            }
        }
        self.tm.spmm += t.elapsed().as_secs_f64();
        Ok(())
    }

    /// `Y = B X` (`w` columns); agreed if `B` can fail.
    pub(crate) fn bp<S: Scalar, B: LinearOperator<S>, E1, E3>(
        &mut self,
        b: &mut B,
        w: usize,
        x: &[S],
        y: &mut [S],
    ) -> Result<(), EigenError<E1, B::Error, E3>> {
        let _ph = crate::comm::profile::enter("spmm.b");
        let t = Instant::now();
        let r = b.apply_block(w, x, y);
        self.counts.products_b += w as u64;
        agree(
            self.comm,
            r.map_err(|e| SolverError::Operator(EigApplyError::B(e))),
            !fallible::<B::Error>(),
        )?;
        self.tm.spmm += t.elapsed().as_secs_f64();
        Ok(())
    }

    /// `Z = T^{-1} R` (`w` columns); agreed if `T` can fail.
    pub(crate) fn tp<S: Scalar, T: Preconditioner<S>, E1, E2>(
        &mut self,
        t: &mut T,
        w: usize,
        r: &[S],
        z: &mut [S],
    ) -> Result<(), EigenError<E1, E2, T::Error>> {
        let _ph = crate::comm::profile::enter("precond");
        let t0 = Instant::now();
        let res = t.apply_inv_block(w, r, z);
        self.counts.precond_applies += w as u64;
        agree(
            self.comm,
            res.map_err(|e| SolverError::Operator(EigApplyError::Precond(e))),
            !fallible::<T::Error>(),
        )?;
        self.tm.precond += t0.elapsed().as_secs_f64();
        Ok(())
    }

    /// The sum over the PEs of scalars, in place.
    pub(crate) fn allreduce_s<S: Scalar, E>(
        &mut self,
        v: &mut [S],
    ) -> Result<(), SolverError<E, EigenFailure>> {
        let mut w = block::to_words(v);
        self.comm.allreduce_sum(&mut w)?;
        crate::scalar::from_words_into(&w, v);
        Ok(())
    }

    /// The sum over the PEs of words, in place.
    pub(crate) fn allreduce<E>(
        &mut self,
        v: &mut [f64],
    ) -> Result<(), SolverError<E, EigenFailure>> {
        self.comm.allreduce_sum(v)?;
        Ok(())
    }

    /// Orthonormalise the `cols` columns of `x` (this PE's rows) in place by TSQR (Householder, unconditionally
    /// stable); returns `|R_ii|`.
    pub(crate) fn tsqr<S: Scalar, E>(
        &mut self,
        x: &mut Vec<S>,
        cols: usize,
    ) -> Result<Vec<f64>, SolverError<E, EigenFailure>> {
        let _ph = crate::comm::profile::enter("tsqr");
        let t = Instant::now();
        let data = std::mem::take(x);
        let mut m = DistTallMat::from_local(self.global, self.range.clone(), cols, data)
            .map_err(|e| SolverError::Method(EigenFailure::Dense(e)))?;
        let r = crate::tsqr::tsqr_inplace_agreed(&mut *self.comm, &mut m, &self.tsqr);
        *x = m.into_local();
        let r = r.map_err(from_tsqr)?;
        self.counts.tsqr_calls += 1;
        self.tm.orth += t.elapsed().as_secs_f64();
        Ok((0..cols.min(r.rows())).map(|i| r.get(i, i).abs()).collect())
    }

    /// The start columns `c0..c0 + w` of a `b`-column block: column `j` of global row `g` is
    /// `2 uniform(seed, j, g) - 1` (complex: the imaginary part from stream `j + 2^40`).
    pub(crate) fn seed_cols<S: Scalar>(
        &self,
        x: &mut [S],
        b: usize,
        c0: usize,
        w: usize,
        seed: u64,
    ) {
        let r0 = self.range.start;
        block::for_rows(x, b, self.par, |i, row| {
            let g = r0 + i as u64;
            for (j, v) in row.iter_mut().enumerate().skip(c0).take(w) {
                let re = 2.0 * crate::seed::uniform(seed, j as u64, g) - 1.0;
                let im = if S::IS_REAL {
                    0.0
                } else {
                    2.0 * crate::seed::uniform(seed, j as u64 + (1 << 40), g) - 1.0
                };
                *v = S::from_parts(re, im);
            }
        });
    }
}

/// The per-column tolerance of `theta` under `tol` with the norm estimates.
pub(crate) fn tol_of(tol: ResidualTol, theta: f64, ne: NormEst) -> f64 {
    match tol {
        ResidualTol::Absolute(t) => t,
        ResidualTol::Backward(r) => r * (ne.a + theta.abs() * ne.b),
    }
}

/// The kernel threshold.
pub(crate) fn tau_of(k: Option<KernelTol>, lmax: f64) -> Option<f64> {
    k.map(|k| match k {
        KernelTol::Absolute(t) => t,
        KernelTol::RelativeToMax(r) => r * lmax.abs(),
    })
}

/// The kernel count and margin of the returned values (`rho` their residual bounds).
pub(crate) fn kernel_stats(
    vals: &[f64],
    rho: &[f64],
    tau: Option<f64>,
) -> (Option<usize>, Option<f64>) {
    match tau {
        None => (None, None),
        Some(t) => {
            let dim = vals.iter().filter(|&&v| v <= t).count();
            let margin = vals
                .iter()
                .zip(rho)
                .map(|(&v, &r)| (v - t).abs() / r.max(f64::MIN_POSITIVE))
                .fold(f64::INFINITY, f64::min);
            (Some(dim), Some(margin))
        }
    }
}
