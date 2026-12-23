//! Riemannian L-BFGS on products of Stiefel manifolds (SOLV-S2).
//!
//! Minimise a real function `f` over `M = St(n_1, p_1) x ... x St(n_K, p_K)`, `St(n, p) = {X : X^H X = I}`, over
//! `f64` or [`c64`](crate::c64), with per-factor metric weights `w_i` (`<X, Y> = sum_i w_i Re tr(X_i^H Y_i)`). The
//! caller supplies `f` and its Euclidean gradient ([`Objective`]); the library projects it and divides by the
//! weights.
//!
//! - [`StiefelProduct`]: the factors ([`Factor`]), their piece decomposition (rows split at multiples of
//!   [`SLOT_ROWS`]) and placement (`owner[j]`, the PE of piece `j`), with the manifold operations: inner product,
//!   projection, retraction, random point, orthogonality defect.
//! - [`minimize`] / [`minimize_resumable`]: L-BFGS with the two-loop recursion on ambient vectors, the projected
//!   direction, angle, descent and direction-bound safeguards, cautious pairs, Armijo (halving or interpolation) or
//!   weak Wolfe line searches with the exact curve derivative, a nonmonotone reference, the approximate-Wolfe regime
//!   below the value noise, Newton-Schulz re-orthonormalisation, `Polar` or `Qr` retractions, `Projected` or
//!   `Embedded` pairs, and an f32 history variant.
//! - Checkpoints: caller-driven through the step callback; [`LbfgsCheckpoint`] writes x only (production, a warm
//!   restart on resume) or x and the history (bitwise resume, a test feature).
//!
//! # Determinism
//!
//! Every global sum is a fold over fixed slots (per factor, piece and [`SLOT_ROWS`] chunk for inner products; per
//! factor and piece for the Grams of factors split over several PEs), each slot filled by exactly one PE (`-0.0`
//! normalised), so the all-reduce is exact in any order and every PE folds the slots in slot order. Inside a slot the
//! kernels have fixed orders. Conditions: the same machine type (the GEMM microkernel is selected by ISA), the same
//! piece decomposition, `matrixmultiply` 0.3.11, and a deterministic objective whose own reductions are
//! placement-independent ([`ObjProps::deterministic`]). Then results are bitwise independent of the PE count, the
//! owner map, the backend, the rayon thread count and `par`, and a full-history resume continues bitwise.

#![forbid(unsafe_code)]

mod kernels;
mod lbfgs;
mod stiefel;

pub use lbfgs::{
    LbfgsCheckpoint, LbfgsCounts, LbfgsCursor, LbfgsResult, LbfgsStats, LbfgsStep, LbfgsTimings,
    Loaded, ObjProps, Objective, minimize, minimize_resumable, parse_state,
};
pub use stiefel::{Curve, MAX_CKPT_PIECES, PieceId, PieceRegions, ProductVec, StiefelProduct};

use crate::dense::DenseError;
use crate::error::SolverError;
use std::convert::Infallible;
use std::fmt;

/// Rows per slot of the exact-slot reductions; pieces split at multiples of it.
pub const SLOT_ROWS: u64 = 16384;

/// One Stiefel factor `St(rows, cols)`.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Factor {
    /// `n_i`
    pub rows: u64,
    /// `p_i <= n_i`
    pub cols: usize,
    /// metric weight `w_i > 0` (default 1)
    pub weight: f64,
    /// pieces `k_i`, `1 <= k_i <= ceil(rows / SLOT_ROWS)` (default 1)
    pub pieces: u32,
}

impl Factor {
    /// `St(rows, cols)`, weight 1, one piece.
    #[must_use]
    pub fn new(rows: u64, cols: usize) -> Self {
        Self {
            rows,
            cols,
            weight: 1.0,
            pieces: 1,
        }
    }
    /// Set the metric weight.
    #[must_use]
    pub fn with_weight(mut self, w: f64) -> Self {
        self.weight = w;
        self
    }
    /// Set the piece count.
    #[must_use]
    pub fn with_pieces(mut self, k: u32) -> Self {
        self.pieces = k;
        self
    }
    /// `cols >= 1`, `rows >= cols`, `weight` finite and `> 0`, `1 <= pieces <= ceil(rows / SLOT_ROWS)`.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.cols == 0 {
            return Err("factor: cols must be at least 1");
        }
        if self.rows < self.cols as u64 {
            return Err("factor: rows must be at least cols");
        }
        if !(self.weight.is_finite() && self.weight > 0.0) {
            return Err("factor: weight must be finite and > 0");
        }
        if self.pieces == 0 || self.pieces as u64 > self.rows.div_ceil(SLOT_ROWS) {
            return Err("factor: pieces must be in 1..=ceil(rows / SLOT_ROWS)");
        }
        if self.rows > (usize::MAX / 4) as u64 / self.cols as u64 {
            return Err("factor: too large");
        }
        Ok(())
    }
}

/// The retraction (§3.2 of the design).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Retraction {
    /// `R(t) = (X + t xi)(I + t^2 xi^H xi)^{-1/2}` (one `p x p` eigh per line; the paper's).
    Polar,
    /// The Q factor of `X + t xi`, by Cholesky of the analytic Gram `I + t^2 xi^H xi` (no eigh).
    Qr,
}

/// How the new pair is formed (§3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PairTransport {
    /// `s = P_{x+}(t d)`, `y = g+ - P_{x+}(g)` (the paper's).
    Projected,
    /// `s = x+ - x`, `y = g+ - g` as ambient vectors (no Gram; with `Polar` too, since `x` survives the line).
    Embedded,
}

/// Backtracking of the Armijo search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Backtrack {
    /// `t <- t / 2` (the paper's).
    Halve,
    /// Safeguarded quadratic interpolation clamped to `[0.1 t, 0.5 t]`.
    Interpolate,
}

/// The line search (§5).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum LineSearch {
    /// Armijo backtracking: trials evaluate values only.
    Armijo {
        /// sufficient-decrease constant, `0 < c1 < 1/2`
        c1: f64,
        /// backtracking rule
        backtrack: Backtrack,
        /// trials per line, at least 1
        max_trials: u32,
    },
    /// Weak Wolfe by bisection bracketing, with the exact derivative of the curve.
    Wolfe {
        /// sufficient-decrease constant, `0 < c1 < 1/2`
        c1: f64,
        /// curvature constant, `c1 < c2 < 1`
        c2: f64,
        /// trials per line, at least 1
        max_trials: u32,
    },
}

impl LineSearch {
    /// Armijo, `c1 = 1e-4`, halving, 60 trials (the paper's).
    pub const ARMIJO: LineSearch = LineSearch::Armijo {
        c1: 1e-4,
        backtrack: Backtrack::Halve,
        max_trials: 60,
    };
    /// Wolfe, `c1 = 1e-4`, `c2 = 0.9`, 60 trials.
    pub const WOLFE: LineSearch = LineSearch::Wolfe {
        c1: 1e-4,
        c2: 0.9,
        max_trials: 60,
    };
}

/// The rounding noise `eps_f` of a computed value (§6.2).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum ValueNoise {
    /// [`Objective::value_noise`] if it gives one, else `Relative(1e3 u)`.
    FromObjective,
    /// `r * max(|f|, 1)`.
    Relative(f64),
}

/// Storage precision of the L-BFGS history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HistoryPrecision {
    /// f64 words (the default).
    F64,
    /// f32 words; dots in f64 from the stored values, `rho` and the cautious test from the stored values.
    F32,
}

/// The precision label written into every results file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Precision {
    /// f64 everywhere.
    F64,
    /// f64 with an f32 history.
    F64F32History,
}

impl fmt::Display for Precision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Precision::F64 => "f64",
            Precision::F64F32History => "f64+f32-history",
        })
    }
}

/// Options of [`minimize`] (§2.3). `new(gtol, max_iters)` and `with_*`; checked by [`LbfgsOpts::validate`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct LbfgsOpts {
    /// stop when `||grad f||_w <= gtol` (required)
    pub gtol: f64,
    /// iterations before `NotConverged` (required)
    pub max_iters: u64,
    /// pairs kept, `m >= 1` (10)
    pub memory: usize,
    /// retraction (`Polar`)
    pub retraction: Retraction,
    /// pair transport (`Projected`)
    pub pairs: PairTransport,
    /// line search ([`LineSearch::ARMIJO`])
    pub line_search: LineSearch,
    /// nonmonotone window: the reference is the maximum of the last `w` accepted values; 1 = monotone (1)
    pub nonmonotone: usize,
    /// value noise ([`ValueNoise::FromObjective`])
    pub value_noise: ValueNoise,
    /// `t0 = min(1, first_step / ||g||)` without a history (0.1)
    pub first_step: f64,
    /// keep a pair iff `<s, y> > cautious ||s|| ||y||` (1e-12)
    pub cautious: f64,
    /// reset if `-<g, d> < angle ||g|| ||d||` (1e-8)
    pub angle: f64,
    /// reset if `||d|| > dir_bound ||g||` (1e8): bounded directions, with `angle` the gradient-related condition
    pub dir_bound: f64,
    /// history storage (`F64`)
    pub history: HistoryPrecision,
    /// Newton-Schulz step every `k` iterations, at `iter % k == k - 1`, before the new gradient (100; 0 = off)
    pub reorth_every: u64,
    /// orthogonality defect allowed at entry (1e-10; `InvalidInput` above)
    pub start_tol: f64,
    /// defect allowed after a re-orthonormalisation (1e-8; `OffManifold` above)
    pub drift_tol: f64,
    /// local kernels on the caller's rayon pool (false; the results are the same either way)
    pub par: bool,
}

impl LbfgsOpts {
    /// The paper's options with the given tolerance and iteration limit.
    #[must_use]
    pub fn new(gtol: f64, max_iters: u64) -> Self {
        Self {
            gtol,
            max_iters,
            memory: 10,
            retraction: Retraction::Polar,
            pairs: PairTransport::Projected,
            line_search: LineSearch::ARMIJO,
            nonmonotone: 1,
            value_noise: ValueNoise::FromObjective,
            first_step: 0.1,
            cautious: 1e-12,
            angle: 1e-8,
            dir_bound: 1e8,
            history: HistoryPrecision::F64,
            reorth_every: 100,
            start_tol: 1e-10,
            drift_tol: 1e-8,
            par: false,
        }
    }
    /// Set [`Self::memory`].
    #[must_use]
    pub fn with_memory(mut self, v: usize) -> Self {
        self.memory = v;
        self
    }
    /// Set [`Self::retraction`].
    #[must_use]
    pub fn with_retraction(mut self, v: Retraction) -> Self {
        self.retraction = v;
        self
    }
    /// Set [`Self::pairs`].
    #[must_use]
    pub fn with_pairs(mut self, v: PairTransport) -> Self {
        self.pairs = v;
        self
    }
    /// Set [`Self::line_search`].
    #[must_use]
    pub fn with_line_search(mut self, v: LineSearch) -> Self {
        self.line_search = v;
        self
    }
    /// Set [`Self::nonmonotone`].
    #[must_use]
    pub fn with_nonmonotone(mut self, v: usize) -> Self {
        self.nonmonotone = v;
        self
    }
    /// Set [`Self::value_noise`].
    #[must_use]
    pub fn with_value_noise(mut self, v: ValueNoise) -> Self {
        self.value_noise = v;
        self
    }
    /// Set [`Self::first_step`].
    #[must_use]
    pub fn with_first_step(mut self, v: f64) -> Self {
        self.first_step = v;
        self
    }
    /// Set [`Self::cautious`].
    #[must_use]
    pub fn with_cautious(mut self, v: f64) -> Self {
        self.cautious = v;
        self
    }
    /// Set [`Self::angle`].
    #[must_use]
    pub fn with_angle(mut self, v: f64) -> Self {
        self.angle = v;
        self
    }
    /// Set [`Self::dir_bound`].
    #[must_use]
    pub fn with_dir_bound(mut self, v: f64) -> Self {
        self.dir_bound = v;
        self
    }
    /// Set [`Self::history`].
    #[must_use]
    pub fn with_history(mut self, v: HistoryPrecision) -> Self {
        self.history = v;
        self
    }
    /// Set [`Self::reorth_every`].
    #[must_use]
    pub fn with_reorth_every(mut self, v: u64) -> Self {
        self.reorth_every = v;
        self
    }
    /// Set [`Self::start_tol`].
    #[must_use]
    pub fn with_start_tol(mut self, v: f64) -> Self {
        self.start_tol = v;
        self
    }
    /// Set [`Self::drift_tol`].
    #[must_use]
    pub fn with_drift_tol(mut self, v: f64) -> Self {
        self.drift_tol = v;
        self
    }
    /// Set [`Self::par`].
    #[must_use]
    pub fn with_par(mut self, v: bool) -> Self {
        self.par = v;
        self
    }

    /// The precision label of runs with these options.
    pub fn precision(&self) -> Precision {
        match self.history {
            HistoryPrecision::F64 => Precision::F64,
            HistoryPrecision::F32 => Precision::F64F32History,
        }
    }

    /// Check the options.
    pub fn validate(&self) -> Result<(), &'static str> {
        let pos = |x: f64| x.is_finite() && x > 0.0;
        if !pos(self.gtol) {
            return Err("gtol must be finite and > 0");
        }
        if self.max_iters == 0 {
            return Err("max_iters must be at least 1");
        }
        if self.memory == 0 {
            return Err("memory must be at least 1");
        }
        match self.line_search {
            LineSearch::Armijo { c1, max_trials, .. } => {
                if !(c1 > 0.0 && c1 < 0.5) {
                    return Err("c1 must be in (0, 1/2)");
                }
                if max_trials == 0 {
                    return Err("max_trials must be at least 1");
                }
            }
            LineSearch::Wolfe { c1, c2, max_trials } => {
                if !(c1 > 0.0 && c1 < 0.5) {
                    return Err("c1 must be in (0, 1/2)");
                }
                if !(c2 > c1 && c2 < 1.0) {
                    return Err("c2 must be in (c1, 1)");
                }
                if max_trials == 0 {
                    return Err("max_trials must be at least 1");
                }
            }
        }
        if self.nonmonotone == 0 {
            return Err("nonmonotone must be at least 1");
        }
        if let ValueNoise::Relative(r) = self.value_noise
            && !(r.is_finite() && r >= 0.0)
        {
            return Err("the relative value noise must be finite and >= 0");
        }
        if !pos(self.first_step) {
            return Err("first_step must be finite and > 0");
        }
        if !(self.cautious >= 0.0 && self.cautious < 1.0) {
            return Err("cautious must be in [0, 1)");
        }
        if !(self.angle >= 0.0 && self.angle < 1.0) {
            return Err("angle must be in [0, 1)");
        }
        if self.dir_bound.is_nan() || self.dir_bound <= 1.0 {
            return Err("dir_bound must be > 1");
        }
        if !pos(self.start_tol) || !pos(self.drift_tol) {
            return Err("start_tol and drift_tol must be finite and > 0");
        }
        Ok(())
    }

    /// The options that determine the iteration sequence, as checkpoint identity entries (keys `s2o_*`; floats as
    /// hex bit patterns). `max_iters` and `par` are not included.
    pub fn identity_entries(&self) -> Vec<(String, String)> {
        let h = |x: f64| format!("{:016x}", x.to_bits());
        let ls = match self.line_search {
            LineSearch::Armijo {
                c1,
                backtrack,
                max_trials,
            } => format!("armijo:{}:{backtrack:?}:{max_trials}", h(c1)),
            LineSearch::Wolfe { c1, c2, max_trials } => {
                format!("wolfe:{}:{}:{max_trials}", h(c1), h(c2))
            }
        };
        let vn = match self.value_noise {
            ValueNoise::FromObjective => "objective".to_string(),
            ValueNoise::Relative(r) => format!("relative:{}", h(r)),
        };
        vec![
            ("s2o_gtol".into(), h(self.gtol)),
            ("s2o_memory".into(), self.memory.to_string()),
            ("s2o_retraction".into(), format!("{:?}", self.retraction)),
            ("s2o_pairs".into(), format!("{:?}", self.pairs)),
            ("s2o_line_search".into(), ls),
            ("s2o_nonmonotone".into(), self.nonmonotone.to_string()),
            ("s2o_value_noise".into(), vn),
            ("s2o_first_step".into(), h(self.first_step)),
            ("s2o_cautious".into(), h(self.cautious)),
            ("s2o_angle".into(), h(self.angle)),
            ("s2o_dir_bound".into(), h(self.dir_bound)),
            ("s2o_history".into(), format!("{:?}", self.history)),
            ("s2o_reorth_every".into(), self.reorth_every.to_string()),
            ("s2o_drift_tol".into(), h(self.drift_tol)),
        ]
    }
}

/// Why a run stopped (an `Ok` outcome).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Stop {
    /// `||grad f||_w <= gtol`.
    Gradient,
    /// Below the value noise no step satisfied the approximate-Wolfe conditions (§5.3): a termination regime, not a
    /// convergence claim. `grad_norm` in the result says how far from `gtol` it is.
    NoiseFloor {
        /// the predicted decrease `c1 t |phi'(0)|` of the last trial
        predicted: f64,
        /// the value noise `eps_f`
        noise: f64,
    },
    /// `||grad f||_w` reached a factor 10 of the current rounding floor of the projected gradient (§6.1) without
    /// reaching `gtol`.
    GradientFloor {
        /// `||grad f||_w`
        grad_norm: f64,
        /// the floor `2 sqrt(max n_i) u ||G||_{1/w}`
        floor: f64,
    },
}

/// The family failures of [`minimize`] (under [`SolverError::Method`]).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum LbfgsFailure {
    /// `max_iters` iterations without a stop (the iterate is in `x`).
    NotConverged {
        /// iterations made
        iters: u64,
        /// `||grad f||_w` at the end
        grad_norm: f64,
    },
    /// Above the noise floor, no acceptable step within `max_trials` (the iterate is in `x`, unchanged).
    LineSearch {
        /// the iteration
        iter: u64,
        /// trials made
        trials: u32,
    },
    /// A non-finite value or gradient.
    NonFinite {
        /// what
        what: &'static str,
        /// the iteration
        iter: u64,
    },
    /// The orthogonality defect is above `drift_tol` after a re-orthonormalisation.
    OffManifold {
        /// the defect
        defect: f64,
    },
    /// A small dense factorisation failed.
    Dense(DenseError),
}

impl fmt::Display for LbfgsFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LbfgsFailure::NotConverged { iters, grad_norm } => {
                write!(
                    f,
                    "not converged after {iters} iterations (|grad| = {grad_norm:e})"
                )
            }
            LbfgsFailure::LineSearch { iter, trials } => {
                write!(
                    f,
                    "no acceptable step at iteration {iter} after {trials} trials"
                )
            }
            LbfgsFailure::NonFinite { what, iter } => {
                write!(f, "non-finite {what} at iteration {iter}")
            }
            LbfgsFailure::OffManifold { defect } => write!(
                f,
                "orthogonality defect {defect:e} after re-orthonormalisation"
            ),
            LbfgsFailure::Dense(e) => write!(f, "dense kernel: {e}"),
        }
    }
}

impl std::error::Error for LbfgsFailure {}

/// The error of the manifold operations (no objective).
pub type OptimError = SolverError<Infallible, LbfgsFailure>;
/// The error of [`minimize`]: `E` the objective's.
pub type LbfgsError<E> = SolverError<E, LbfgsFailure>;
