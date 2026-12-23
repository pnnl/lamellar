//! The L-BFGS driver: objective trait, results, counts, cursor, step callback, the iteration and line searches, and
//! the checkpoint helper.

#![forbid(unsafe_code)]

use super::kernels::{self as kn, Elems};
use super::stiefel::{Curve, PieceRegions, ProductVec, StiefelProduct};
use super::{
    Backtrack, HistoryPrecision, LbfgsError, LbfgsFailure, LbfgsOpts, LineSearch, PairTransport,
    Precision, Retraction, Stop, ValueNoise,
};
use crate::CallbackError;
use crate::checkpoint::{BlockResume, CheckpointConfig, Checkpointer, CkptError};
use crate::comm::{Comm, CommError, any_failed, check_agreement};
use crate::dense::UNIT_ROUNDOFF;
use crate::error::{SolverError, agree, fallible};
use crate::outcome::{Outcome, Start};
use crate::scalar::Scalar;
use std::collections::VecDeque;
use std::time::Instant;

// ------------------------------------------------------------------------------------------------ objective

/// Properties of an [`Objective`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObjProps {
    /// The same `x` gives the same bits on every call, and the value does not depend on the placement (the
    /// objective's own reductions are placement-independent, e.g. exact slots per piece). Required for the bitwise
    /// claims and for [`minimize_resumable`] with a start (default true).
    pub deterministic: bool,
}

impl Default for ObjProps {
    fn default() -> Self {
        Self {
            deterministic: true,
        }
    }
}

impl ObjProps {
    /// Set [`Self::deterministic`].
    #[must_use]
    pub fn with_deterministic(mut self, v: bool) -> Self {
        self.deterministic = v;
        self
    }
}

/// A real-valued function on the ambient space of `M`, with its Euclidean gradient
/// `G = df/d(Re x) + i df/d(Im x)` (for `f64`: `df/dx`) with respect to the **unweighted** Frobenius product
/// `sum_i Re tr(X_i^H Y_i)`. The library projects `G` and divides by the weights.
///
/// Every method is **collective** over `comm` (the solver's communicator): every PE calls it, in the same order.
pub trait Objective<S: Scalar> {
    /// The error of the objective.
    type Error: std::error::Error + Send + Sync + 'static;
    /// `f(x)`.
    fn value<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        m: &StiefelProduct<S>,
        x: &ProductVec<S>,
    ) -> Result<f64, Self::Error>;
    /// `f(x)` and `G`, written over `g` (this PE's pieces).
    fn value_grad<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        m: &StiefelProduct<S>,
        x: &ProductVec<S>,
        g: &mut ProductVec<S>,
    ) -> Result<f64, Self::Error>;
    /// `f(R(t))` on a retraction curve `R(t) = (A + t B) M_t` per factor ([`Curve`]). The default forms the point in
    /// `scratch` and calls [`Self::value`]; an objective that only needs `Y = R(t) C` can override it with
    /// `Y(t) = (A + t B)(M_t C)` and leave `scratch` alone.
    fn value_on_curve<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        m: &StiefelProduct<S>,
        curve: &Curve<'_, S>,
        t: f64,
        scratch: &mut ProductVec<S>,
    ) -> Result<f64, Self::Error> {
        curve.point_into(t, scratch);
        self.value(comm, m, scratch)
    }
    /// An absolute bound on the rounding error of a computed value near `x`, if known (§6.2).
    fn value_noise(&self) -> Option<f64> {
        None
    }
    /// Properties (default: deterministic).
    fn props(&self) -> ObjProps {
        ObjProps::default()
    }
}

// ------------------------------------------------------------------------------------------------ results

/// The result of a run that stopped (`Ok`).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct LbfgsResult {
    /// `f` at the end (from the last gradient evaluation)
    pub f: f64,
    /// `||grad f||_w` at the end
    pub grad_norm: f64,
    /// `||grad f||_w` at the start (of this call)
    pub grad_norm0: f64,
    /// iterations in total (including those before a resume)
    pub iterations: u64,
    /// why it stopped
    pub stop: Stop,
    /// the rounding floor of `||grad f||_w` at the end (§6.1)
    pub grad_floor: f64,
    /// fresh `max_i ||x_i^H x_i - I||_max` at the end
    pub ortho_defect: f64,
    /// the precision label
    pub precision: Precision,
    /// the value noise `eps_f` at the end
    pub value_noise: f64,
}

/// Deterministic counters (the same on every PE; checkpointed and restored exactly).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct LbfgsCounts {
    /// iterations
    pub iterations: u64,
    /// value evaluations (`value` and `value_on_curve`)
    pub value_evals: u64,
    /// gradient evaluations (`value_grad`)
    pub grad_evals: u64,
    /// of which at line-search trials (Wolfe, noise mode)
    pub grad_evals_in_search: u64,
    /// line-search trials
    pub trials: u64,
    /// retraction-curve set-ups
    pub curve_setups: u64,
    /// resets by the angle test
    pub resets_angle: u64,
    /// resets by the descent test (a rounding guard)
    pub resets_descent: u64,
    /// resets by the direction bound
    pub resets_bound: u64,
    /// pairs refused by the cautious test
    pub pairs_skipped: u64,
    /// of which after a step accepted in noise mode
    pub pairs_skipped_noise: u64,
    /// Newton-Schulz steps
    pub reorths: u64,
    /// iterations whose line search entered the approximate-Wolfe regime
    pub noise_mode_iters: u64,
    /// warm restarts (resumes without the history)
    pub warm_restarts: u64,
    /// iterations spent rebuilding the history after a warm restart (until it holds `memory` pairs)
    pub rebuild_iters: u64,
    /// `f` after every iteration (index 0: the start)
    pub f: Vec<f64>,
    /// `||grad f||_w` after every iteration (index 0: the start)
    pub grad_norm: Vec<f64>,
    /// accepted step `t` of every iteration
    pub step: Vec<f64>,
    /// the largest orthogonality defect seen (before each re-orthonormalisation, and at the end)
    pub max_defect_seen: f64,
    /// the value noise `eps_f` of the last iteration
    pub value_noise: f64,
    /// most full-precision vectors held at once by the library (with `x`; the objective's own not counted)
    pub peak_vectors: u64,
    /// most f32 history vectors held at once
    pub peak_f32_vectors: u64,
}

fn eqf(a: &[f64], b: &[f64]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

fn hex(x: f64) -> String {
    format!("{:016x}", x.to_bits())
}

fn hex_list(v: &[f64]) -> String {
    v.iter().map(|x| hex(*x)).collect::<Vec<_>>().join(",")
}

fn parse_hex(s: &str) -> Result<f64, &'static str> {
    u64::from_str_radix(s, 16)
        .map(f64::from_bits)
        .map_err(|_| "bad float in L-BFGS state")
}

fn parse_hex_list(s: &str) -> Result<Vec<f64>, &'static str> {
    if s.is_empty() {
        return Ok(Vec::new());
    }
    s.split(',').map(parse_hex).collect()
}

impl LbfgsCounts {
    /// Whether every field is bitwise equal.
    pub fn bitwise_eq(&self, o: &Self) -> bool {
        self.ints() == o.ints()
            && eqf(&self.f, &o.f)
            && eqf(&self.grad_norm, &o.grad_norm)
            && eqf(&self.step, &o.step)
            && self.max_defect_seen.to_bits() == o.max_defect_seen.to_bits()
            && self.value_noise.to_bits() == o.value_noise.to_bits()
    }

    fn ints(&self) -> [u64; 17] {
        [
            self.iterations,
            self.value_evals,
            self.grad_evals,
            self.grad_evals_in_search,
            self.trials,
            self.curve_setups,
            self.resets_angle,
            self.resets_descent,
            self.resets_bound,
            self.pairs_skipped,
            self.pairs_skipped_noise,
            self.reorths,
            self.noise_mode_iters,
            self.warm_restarts,
            self.rebuild_iters,
            self.peak_vectors,
            self.peak_f32_vectors,
        ]
    }

    /// The cursor and these counters as checkpoint state entries (keys `s2c_*`, `s2n_*`; floats as hex).
    pub fn to_state(&self, cursor: &LbfgsCursor) -> Vec<(String, String)> {
        let ints: Vec<String> = self.ints().iter().map(u64::to_string).collect();
        let pairs: Vec<String> = cursor
            .pairs
            .iter()
            .map(|p| format!("{}:{}:{}", hex(p.sy), hex(p.yy), p.made))
            .collect();
        vec![
            ("s2c_iter".into(), cursor.iter.to_string()),
            ("s2c_pairs".into(), pairs.join(",")),
            ("s2c_window".into(), hex_list(&cursor.window)),
            ("s2c_t_last".into(), hex(cursor.t_last)),
            (
                "s2c_flags".into(),
                format!(
                    "{}{}",
                    u8::from(cursor.history_dropped),
                    u8::from(cursor.rebuilding)
                ),
            ),
            ("s2n_ints".into(), ints.join(",")),
            ("s2n_f".into(), hex_list(&self.f)),
            ("s2n_gnorm".into(), hex_list(&self.grad_norm)),
            ("s2n_step".into(), hex_list(&self.step)),
            ("s2n_defect".into(), hex(self.max_defect_seen)),
            ("s2n_noise".into(), hex(self.value_noise)),
        ]
    }
}

/// The inverse of [`LbfgsCounts::to_state`].
pub fn parse_state(
    state: &[(String, String)],
) -> Result<Start<LbfgsCursor, LbfgsCounts>, &'static str> {
    let get = |k: &str| {
        state
            .iter()
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.as_str())
            .ok_or("missing L-BFGS state entry")
    };
    let ints: Vec<u64> = get("s2n_ints")?
        .split(',')
        .map(|s| s.parse().map_err(|_| "bad integer in L-BFGS state"))
        .collect::<Result<_, _>>()?;
    if ints.len() != 17 {
        return Err("bad integer list in L-BFGS state");
    }
    let counts = LbfgsCounts {
        iterations: ints[0],
        value_evals: ints[1],
        grad_evals: ints[2],
        grad_evals_in_search: ints[3],
        trials: ints[4],
        curve_setups: ints[5],
        resets_angle: ints[6],
        resets_descent: ints[7],
        resets_bound: ints[8],
        pairs_skipped: ints[9],
        pairs_skipped_noise: ints[10],
        reorths: ints[11],
        noise_mode_iters: ints[12],
        warm_restarts: ints[13],
        rebuild_iters: ints[14],
        peak_vectors: ints[15],
        peak_f32_vectors: ints[16],
        f: parse_hex_list(get("s2n_f")?)?,
        grad_norm: parse_hex_list(get("s2n_gnorm")?)?,
        step: parse_hex_list(get("s2n_step")?)?,
        max_defect_seen: parse_hex(get("s2n_defect")?)?,
        value_noise: parse_hex(get("s2n_noise")?)?,
    };
    let ps = get("s2c_pairs")?;
    let mut pairs = Vec::new();
    if !ps.is_empty() {
        for p in ps.split(',') {
            let w: Vec<&str> = p.split(':').collect();
            if w.len() != 3 {
                return Err("bad pair in L-BFGS state");
            }
            pairs.push(PairMeta {
                sy: parse_hex(w[0])?,
                yy: parse_hex(w[1])?,
                made: w[2].parse().map_err(|_| "bad integer in L-BFGS state")?,
            });
        }
    }
    let flags = get("s2c_flags")?.as_bytes();
    if flags.len() != 2 {
        return Err("bad flags in L-BFGS state");
    }
    let cursor = LbfgsCursor {
        iter: get("s2c_iter")?
            .parse()
            .map_err(|_| "bad integer in L-BFGS state")?,
        pairs,
        window: parse_hex_list(get("s2c_window")?)?,
        t_last: parse_hex(get("s2c_t_last")?)?,
        history_dropped: flags[0] == b'1',
        rebuilding: flags[1] == b'1',
    };
    if counts.iterations != cursor.iter || counts.f.len() as u64 != cursor.iter + 1 {
        return Err("inconsistent L-BFGS state");
    }
    Ok(Start::new(cursor, counts))
}

/// Seconds on this PE.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct LbfgsTimings {
    /// objective calls
    pub objective: f64,
    /// the two-loop recursion (fused passes and their reductions)
    pub two_loop: f64,
    /// projections (Grams and updates)
    pub project: f64,
    /// curve set-ups: the `xi^H xi` Gram and the small eigh (Polar)
    pub curve_setup: f64,
    /// the in-place rotations of the Polar set-up
    pub rotate: f64,
    /// forming curve points (trials and the accepted point; Cholesky of `Qr` included)
    pub point: f64,
    /// exact curve derivatives (Wolfe, noise mode)
    pub dphi: f64,
    /// the new pair (s, y and their reduction)
    pub pair: f64,
    /// Newton-Schulz steps and defect checks
    pub reorth: f64,
    /// the step callback
    pub ckpt: f64,
    /// the whole call
    pub total: f64,
}

/// Counts (deterministic) and timings (this PE).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct LbfgsStats {
    /// deterministic counters
    pub counts: LbfgsCounts,
    /// this PE's seconds
    pub timings: LbfgsTimings,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PairMeta {
    sy: f64,
    yy: f64,
    made: u64,
}

/// Where a run stands at an iteration boundary: the iteration, the pairs' scalars in ring order (oldest first), the
/// nonmonotone window, the last step, and whether the history was dropped (a warm restart).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct LbfgsCursor {
    pub(crate) iter: u64,
    pub(crate) pairs: Vec<PairMeta>,
    pub(crate) window: Vec<f64>,
    pub(crate) t_last: f64,
    pub(crate) history_dropped: bool,
    pub(crate) rebuilding: bool,
}

impl LbfgsCursor {
    /// Iterations done.
    pub fn iter(&self) -> u64 {
        self.iter
    }
    /// Stored pairs (the history holds `2 * pairs()` vectors, `s` then `y` per pair, oldest first).
    pub fn pairs(&self) -> usize {
        self.pairs.len()
    }
    /// Whether the history was dropped (a warm restart from `x` alone).
    pub fn history_dropped(&self) -> bool {
        self.history_dropped
    }
    /// The same cursor with the history dropped: a resume from `x` alone continues with an empty history (a warm
    /// restart: not bitwise; recorded in the counts).
    #[must_use]
    pub fn drop_history(mut self) -> Self {
        self.pairs.clear();
        self.history_dropped = true;
        self
    }
}

/// Passed to the step callback after every iteration.
pub struct LbfgsStep<'a, S> {
    m: &'a StiefelProduct<S>,
    cursor: &'a LbfgsCursor,
    counts: &'a LbfgsCounts,
    x: &'a ProductVec<S>,
    hist: &'a VecDeque<Pair<S>>,
    f: f64,
    grad_norm: f64,
}

impl<S: Scalar> LbfgsStep<'_, S> {
    /// The cursor after the iteration.
    pub fn cursor(&self) -> &LbfgsCursor {
        self.cursor
    }
    /// The counters so far.
    pub fn counts(&self) -> &LbfgsCounts {
        self.counts
    }
    /// The iterate (this PE's pieces).
    pub fn x(&self) -> &ProductVec<S> {
        self.x
    }
    /// `f` at the iterate.
    pub fn f(&self) -> f64 {
        self.f
    }
    /// `||grad f||_w` at the iterate.
    pub fn grad_norm(&self) -> f64 {
        self.grad_norm
    }
    /// Number of history vectors (`s` then `y` per pair, oldest pair first).
    pub fn history_len(&self) -> usize {
        2 * self.hist.len()
    }
    /// History vector `k` as full-precision values (an f32 history is widened exactly).
    pub fn history_vec(&self, k: usize) -> Option<ProductVec<S>> {
        let p = self.hist.get(k / 2)?;
        let h = if k.is_multiple_of(2) { &p.s } else { &p.y };
        Some(h.widen(self.m))
    }
}

// ------------------------------------------------------------------------------------------------ history

enum HVec<S> {
    F64(ProductVec<S>),
    F32(Vec<Vec<f32>>),
}

impl<S: Scalar> HVec<S> {
    fn src(&self, l: usize) -> Src<'_, S> {
        match self {
            HVec::F64(v) => Src::Full(&v.parts[l].data),
            HVec::F32(words) => Src::Half(&words[l]),
        }
    }
    fn widen(&self, m: &StiefelProduct<S>) -> ProductVec<S> {
        match self {
            HVec::F64(v) => v.clone(),
            HVec::F32(words) => {
                let mut o = m.zeros();
                for (p, w) in o.parts.iter_mut().zip(words) {
                    kn::copy_from(&mut p.data, &kn::F32(w), false);
                }
                o
            }
        }
    }
}

enum Src<'a, S> {
    Full(&'a [S]),
    Half(&'a [f32]),
}

impl<S: Scalar> Elems<S> for Src<'_, S> {
    #[inline(always)]
    fn at(&self, i: usize) -> S {
        match self {
            Src::Full(v) => v[i],
            Src::Half(w) => kn::F32(w).at(i),
        }
    }
}

struct Pair<S> {
    s: HVec<S>,
    y: HVec<S>,
    meta: PairMeta,
}

/// The vector pool: free buffers are reused (at most `4 + 2m` full-precision vectors in the f64 modes).
struct Pool<S> {
    free: Vec<ProductVec<S>>,
    free32: Vec<Vec<Vec<f32>>>,
    live: u64,
    peak: u64,
    live32: u64,
    peak32: u64,
}

impl<S: Scalar> Pool<S> {
    fn get(&mut self, m: &StiefelProduct<S>) -> ProductVec<S> {
        self.live += 1;
        self.peak = self.peak.max(self.live);
        self.free.pop().unwrap_or_else(|| m.zeros())
    }
    fn put(&mut self, v: ProductVec<S>) {
        self.live -= 1;
        self.free.push(v);
    }
    fn get32(&mut self, like: &ProductVec<S>) -> Vec<Vec<f32>> {
        self.live32 += 1;
        self.peak32 = self.peak32.max(self.live32);
        self.free32.pop().unwrap_or_else(|| {
            like.parts
                .iter()
                .map(|p| vec![0.0f32; p.data.len() * S::WORDS])
                .collect()
        })
    }
    fn put_h(&mut self, h: HVec<S>) {
        match h {
            HVec::F64(v) => self.put(v),
            HVec::F32(words) => {
                self.live32 -= 1;
                self.free32.push(words);
            }
        }
    }
}

// ------------------------------------------------------------------------------------------------ driver

/// **Collective.** Minimise `obj` on `m` from `x` (on `M` to within `opts.start_tol`, else `InvalidInput`); `x` holds
/// the result, also after a failure (the last iterate).
pub fn minimize<S, O, C>(
    comm: &mut C,
    m: &StiefelProduct<S>,
    obj: &mut O,
    x: &mut ProductVec<S>,
    opts: &LbfgsOpts,
) -> Result<Outcome<LbfgsResult, LbfgsStats>, LbfgsError<O::Error>>
where
    S: Scalar,
    O: Objective<S>,
    C: Comm + ?Sized,
{
    minimize_resumable(comm, m, obj, x, opts, None, Vec::new(), |_, _, _| Ok(()))
}

/// **Collective.** [`minimize`], caller-driven resumable: `ckpt(obj, comm, step)` is called after every iteration
/// (the caller decides the cadence). To resume, pass the `start` of a checkpoint, `x` as saved and the `history` as
/// saved (`2 * pairs` vectors, `s` then `y` per pair, oldest first), or an empty history with a cursor whose history
/// was dropped (a warm restart). A full resume continues bitwise (§10).
#[allow(clippy::too_many_arguments)]
pub fn minimize_resumable<S, O, C>(
    comm: &mut C,
    m: &StiefelProduct<S>,
    obj: &mut O,
    x: &mut ProductVec<S>,
    opts: &LbfgsOpts,
    start: Option<Start<LbfgsCursor, LbfgsCounts>>,
    history: Vec<ProductVec<S>>,
    ckpt: impl FnMut(&mut O, &mut C, LbfgsStep<'_, S>) -> Result<(), CallbackError>,
) -> Result<Outcome<LbfgsResult, LbfgsStats>, LbfgsError<O::Error>>
where
    S: Scalar,
    O: Objective<S>,
    C: Comm + ?Sized,
{
    let t0 = Instant::now();
    let resumed = start.is_some();
    let local: Result<(), LbfgsError<O::Error>> = (|| {
        opts.validate().map_err(SolverError::InvalidOpts)?;
        if !m.fits(x) {
            return Err(SolverError::Shape {
                what: "x",
                expected: 0,
                got: 0,
            });
        }
        match &start {
            Some(st) => {
                if !obj.props().deterministic {
                    return Err(SolverError::InvalidInput(
                        "a resume needs a deterministic objective",
                    ));
                }
                let c = &st.cursor;
                if c.pairs.len() > opts.memory {
                    return Err(SolverError::InvalidInput(
                        "the start has more pairs than memory",
                    ));
                }
                if history.len() != 2 * c.pairs.len() {
                    return Err(SolverError::Shape {
                        what: "history",
                        expected: 2 * c.pairs.len() as u64,
                        got: history.len() as u64,
                    });
                }
                if history.iter().any(|h| !m.fits(h)) {
                    return Err(SolverError::Shape {
                        what: "history vector",
                        expected: 0,
                        got: 0,
                    });
                }
                if st.counts.iterations != c.iter || st.counts.f.len() as u64 != c.iter + 1 {
                    return Err(SolverError::InvalidInput(
                        "inconsistent start cursor and counts",
                    ));
                }
            }
            None => {
                if !history.is_empty() {
                    return Err(SolverError::InvalidInput("a history without a start"));
                }
            }
        }
        Ok(())
    })();
    agree(comm, local, false)?;
    // every PE passed the same options and start
    let mut hw = 0x4c42_4647_5332_0001u64;
    for (k, v) in opts.identity_entries() {
        for b in k.bytes().chain(v.bytes()) {
            hw = crate::seed::mix(hw ^ b as u64);
        }
    }
    let mut words = vec![hw, opts.max_iters, m.layout_hash()];
    if let Some(st) = &start {
        let mut h = 0u64;
        for (k, v) in st.counts.to_state(&st.cursor) {
            for b in k.bytes().chain(v.bytes()) {
                h = crate::seed::mix(h ^ b as u64);
            }
        }
        words.push(h);
    }
    let n = crate::comm::broadcast_u64(comm, 0, words.len() as u64)?;
    if any_failed(comm, n as usize != words.len())? {
        return Err(SolverError::InvalidInput("PEs passed different starts"));
    }
    match check_agreement(comm, &words) {
        Ok(()) => {}
        Err(CommError::Disagreement { .. }) => {
            return Err(SolverError::InvalidInput(
                "PEs passed different options or starts",
            ));
        }
        Err(e) => return Err(e.into()),
    }
    let mut xs = std::mem::replace(x, ProductVec { parts: Vec::new() });
    let mut run = Run {
        m,
        opts,
        par: opts.par,
        skip: !fallible::<O::Error>(),
        pool: Pool {
            free: Vec::new(),
            free32: Vec::new(),
            live: 1,
            peak: 1,
            live32: 0,
            peak32: 0,
        },
        hist: VecDeque::new(),
        counts: LbfgsCounts::default(),
        tm: LbfgsTimings::default(),
        cursor: LbfgsCursor {
            iter: 0,
            pairs: Vec::new(),
            window: Vec::new(),
            t_last: 0.0,
            history_dropped: false,
            rebuilding: false,
        },
    };
    let r = run.go(comm, obj, &mut xs, start, history, ckpt);
    *x = xs;
    let mut tm = std::mem::take(&mut run.tm);
    tm.total = t0.elapsed().as_secs_f64();
    let counts = std::mem::take(&mut run.counts);
    r.map(|res| {
        Outcome::new(
            res,
            LbfgsStats {
                counts,
                timings: tm,
            },
            resumed,
        )
    })
}

struct Run<'a, S> {
    m: &'a StiefelProduct<S>,
    opts: &'a LbfgsOpts,
    par: bool,
    skip: bool,
    pool: Pool<S>,
    hist: VecDeque<Pair<S>>,
    counts: LbfgsCounts,
    tm: LbfgsTimings,
    cursor: LbfgsCursor,
}

/// The outcome of a line search.
enum Search<S> {
    /// accepted at `t`; Wolfe / noise mode also give the point and `(f, G)` there
    Accept {
        t: f64,
        point: Option<ProductVec<S>>,
        fg: Option<(f64, ProductVec<S>)>,
        noise: bool,
    },
    /// no step (`bad`: every trial had a non-finite value or derivative)
    Fail {
        trials: u32,
        noise: Option<(f64, f64)>,
        bad: bool,
    },
}

type R<T, E> = Result<T, LbfgsError<E>>;

impl<S: Scalar> Run<'_, S> {
    fn max_rows(&self) -> f64 {
        self.m.factors().iter().map(|f| f.rows).max().unwrap_or(1) as f64
    }

    fn eps_f<O: Objective<S>>(&self, obj: &O, f: f64) -> f64 {
        let rel = |r: f64| r * f.abs().max(1.0);
        match self.opts.value_noise {
            ValueNoise::FromObjective => obj
                .value_noise()
                .unwrap_or_else(|| rel(1e3 * UNIT_ROUNDOFF)),
            ValueNoise::Relative(r) => rel(r),
        }
    }

    /// `f, G = value_grad(x)` into `g`, agreed; non-finite values fail on every PE.
    fn value_grad<O: Objective<S>, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        obj: &mut O,
        x: &ProductVec<S>,
        g: &mut ProductVec<S>,
        in_search: bool,
    ) -> R<f64, O::Error> {
        let t = Instant::now();
        let r = obj
            .value_grad(comm, self.m, x, g)
            .map_err(SolverError::Operator);
        self.tm.objective += t.elapsed().as_secs_f64();
        self.counts.grad_evals += 1;
        if in_search {
            self.counts.grad_evals_in_search += 1;
        }
        let f = agree(comm, r, self.skip)?;
        let bad = !(f.is_finite() && g.is_finite());
        if any_failed(comm, bad)? {
            return Err(SolverError::Method(LbfgsFailure::NonFinite {
                what: "value or gradient",
                iter: self.cursor.iter,
            }));
        }
        Ok(f)
    }

    /// The Riemannian gradient in place (`G -> P_x(G) / w`) and, in one reduction with `extra` further dots,
    /// `(||g||_w^2, ||G||_{1/w}^2, extra...)`.
    fn grad_post<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        x: &ProductVec<S>,
        g: &mut ProductVec<S>,
    ) -> Result<Vec<f64>, CommError> {
        let t = Instant::now();
        let m = self.m;
        let par = self.par;
        let gg: Vec<Vec<f64>> = g
            .parts
            .iter()
            .map(|p| {
                let w = m.factors()[m.pinfo(p.id).factor].weight;
                let mut v =
                    kn::dot_slots(p.data.as_slice(), p.data.as_slice(), p.rows, p.cols, par);
                if w != 1.0 {
                    v.iter_mut().for_each(|x| *x /= w * w);
                }
                v
            })
            .collect();
        m.project_par(x, g, par)?;
        m.unweight(g, par);
        self.tm.project += t.elapsed().as_secs_f64();
        let ng: Vec<Vec<f64>> = g
            .parts
            .iter()
            .map(|p| kn::dot_slots(p.data.as_slice(), p.data.as_slice(), p.rows, p.cols, par))
            .collect();
        m.dots(
            comm,
            2,
            |d, l| if d == 0 { ng[l].clone() } else { gg[l].clone() },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn go<O: Objective<S>, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        obj: &mut O,
        x: &mut ProductVec<S>,
        start: Option<Start<LbfgsCursor, LbfgsCounts>>,
        history: Vec<ProductVec<S>>,
        mut ckpt: impl FnMut(&mut O, &mut C, LbfgsStep<'_, S>) -> Result<(), CallbackError>,
    ) -> R<LbfgsResult, O::Error> {
        let (m, opts, par) = (self.m, self.opts, self.par);
        // the start must be on the manifold
        let d0 = m.defect_par(comm, x, par)?;
        if d0.is_nan() || d0 > opts.start_tol {
            return Err(SolverError::InvalidInput(
                "the start is not on the manifold (defect above start_tol)",
            ));
        }
        if let Some(st) = start {
            self.counts = st.counts;
            self.cursor = st.cursor;
            if self.cursor.history_dropped && history.is_empty() && self.cursor.pairs.is_empty() {
                self.counts.warm_restarts += 1;
                self.cursor.rebuilding = true;
                self.cursor.history_dropped = false;
            }
            let metas = std::mem::take(&mut self.cursor.pairs);
            let mut it = history.into_iter();
            for meta in metas {
                let (Some(s), Some(y)) = (it.next(), it.next()) else {
                    break;
                };
                self.pool.live += 2;
                self.pool.peak = self.pool.peak.max(self.pool.live);
                let s = self.store(s);
                let y = self.store(y);
                self.hist.push_back(Pair { s, y, meta });
            }
            self.sync_cursor();
        }
        let mut g = self.pool.get(m);
        let mut f = self.value_grad(comm, obj, x, &mut g, false)?;
        if resumed_has(&self.counts) {
            // the interrupted run counted this evaluation already (a resume recomputes f and G at x)
            self.counts.grad_evals -= 1;
        }
        let r = self.grad_post(comm, x, &mut g)?;
        let mut gn = r[0].sqrt();
        let mut floor = 2.0 * self.max_rows().sqrt() * UNIT_ROUNDOFF * r[1].sqrt();
        let gn0 = gn;
        if !resumed_has(&self.counts) {
            self.counts.f = vec![f];
            self.counts.grad_norm = vec![gn];
            self.counts.max_defect_seen = d0;
            if opts.gtol < floor / 100.0 {
                return Err(SolverError::InvalidOpts(
                    "gtol is below the rounding floor of the projected gradient",
                ));
            }
        }
        if self.cursor.window.is_empty() {
            self.cursor.window.push(f);
        }
        if self.counts.iterations == 0 {
            self.counts.value_noise = self.eps_f(obj, f);
        }
        let stop = loop {
            if gn <= opts.gtol {
                break Stop::Gradient;
            }
            if gn <= 10.0 * floor {
                break Stop::GradientFloor {
                    grad_norm: gn,
                    floor,
                };
            }
            if self.cursor.iter >= opts.max_iters {
                self.pool.put(g);
                return Err(SolverError::Method(LbfgsFailure::NotConverged {
                    iters: self.cursor.iter,
                    grad_norm: gn,
                }));
            }
            match self.iteration(comm, obj, x, &mut g, &mut f, &mut gn, &mut floor)? {
                None => {}
                Some(s) => break s,
            }
            let tc = Instant::now();
            let cr = ckpt(
                obj,
                comm,
                LbfgsStep {
                    m,
                    cursor: &self.cursor,
                    counts: &self.counts,
                    x,
                    hist: &self.hist,
                    f,
                    grad_norm: gn,
                },
            )
            .map_err(SolverError::Callback);
            agree(comm, cr, false)?;
            self.tm.ckpt += tc.elapsed().as_secs_f64();
        };
        self.pool.put(g);
        let defect = m.defect_par(comm, x, par)?;
        self.counts.max_defect_seen = self.counts.max_defect_seen.max(defect);
        self.counts.peak_vectors = self.counts.peak_vectors.max(self.pool.peak);
        self.counts.peak_f32_vectors = self.counts.peak_f32_vectors.max(self.pool.peak32);
        Ok(LbfgsResult {
            f,
            grad_norm: gn,
            grad_norm0: gn0,
            iterations: self.cursor.iter,
            stop,
            grad_floor: floor,
            ortho_defect: defect,
            precision: opts.precision(),
            value_noise: self.counts.value_noise,
        })
    }

    /// Store a history vector (a pool vector, moved in) in the history precision; an f32 store returns the f64
    /// buffer to the pool.
    fn store(&mut self, v: ProductVec<S>) -> HVec<S> {
        match self.opts.history {
            HistoryPrecision::F64 => HVec::F64(v),
            HistoryPrecision::F32 => {
                let mut words = self.pool.get32(&v);
                for (w, p) in words.iter_mut().zip(&v.parts) {
                    kn::to_f32(&p.data, w);
                }
                self.pool.put(v);
                HVec::F32(words)
            }
        }
    }

    fn sync_cursor(&mut self) {
        self.cursor.pairs = self.hist.iter().map(|p| p.meta).collect();
    }

    fn clear_history(&mut self) {
        while let Some(p) = self.hist.pop_front() {
            self.pool.put_h(p.s);
            self.pool.put_h(p.y);
        }
    }

    /// One dot per local piece's chunk partials, reduced (exact slots, weighted).
    fn reduce1<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        parts: Vec<Vec<f64>>,
    ) -> Result<f64, CommError> {
        Ok(self.m.dots(comm, 1, |_, l| parts[l].clone())?[0])
    }

    /// `d <- -P_x(H g)` by the two-loop recursion on ambient vectors (fused passes, 2 * pairs reductions).
    fn two_loop<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        x: &ProductVec<S>,
        g: &ProductVec<S>,
        d: &mut ProductVec<S>,
    ) -> Result<(), CommError> {
        let t = Instant::now();
        let par = self.par;
        for (pd, pg) in d.parts.iter_mut().zip(&g.parts) {
            kn::copy_from(&mut pd.data, pg.data.as_slice(), par);
        }
        let np = self.hist.len();
        if np > 0 {
            let rho: Vec<f64> = self.hist.iter().map(|p| 1.0 / p.meta.sy).collect();
            let mut alpha = vec![0.0f64; np];
            let first: Vec<Vec<f64>> = d
                .parts
                .iter()
                .enumerate()
                .map(|(l, p)| {
                    kn::dot_slots(
                        &self.hist[np - 1].s.src(l),
                        p.data.as_slice(),
                        p.rows,
                        p.cols,
                        par,
                    )
                })
                .collect();
            alpha[np - 1] = rho[np - 1] * self.reduce1(comm, first)?;
            for i in (0..np).rev() {
                let parts: Vec<Vec<f64>> = d
                    .parts
                    .iter_mut()
                    .enumerate()
                    .map(|(l, p)| {
                        let y = self.hist[i].y.src(l);
                        let s = (i > 0).then(|| self.hist[i - 1].s.src(l));
                        kn::fused(
                            &mut p.data,
                            p.rows,
                            p.cols,
                            Some((-alpha[i], &y)),
                            s.as_ref(),
                            par,
                        )
                    })
                    .collect();
                if i > 0 {
                    alpha[i - 1] = rho[i - 1] * self.reduce1(comm, parts)?;
                }
            }
            let newest = self.hist[np - 1].meta;
            let gamma = newest.sy / newest.yy;
            for p in d.parts.iter_mut() {
                kn::scale(&mut p.data, gamma, par);
            }
            let y0: Vec<Vec<f64>> = d
                .parts
                .iter()
                .enumerate()
                .map(|(l, p)| {
                    kn::dot_slots(
                        &self.hist[0].y.src(l),
                        p.data.as_slice(),
                        p.rows,
                        p.cols,
                        par,
                    )
                })
                .collect();
            let mut b = rho[0] * self.reduce1(comm, y0)?;
            for i in 0..np {
                let parts: Vec<Vec<f64>> = d
                    .parts
                    .iter_mut()
                    .enumerate()
                    .map(|(l, p)| {
                        let s = self.hist[i].s.src(l);
                        let y = (i + 1 < np).then(|| self.hist[i + 1].y.src(l));
                        kn::fused(
                            &mut p.data,
                            p.rows,
                            p.cols,
                            Some((alpha[i] - b, &s)),
                            y.as_ref(),
                            par,
                        )
                    })
                    .collect();
                if i + 1 < np {
                    b = rho[i + 1] * self.reduce1(comm, parts)?;
                }
            }
        }
        self.tm.two_loop += t.elapsed().as_secs_f64();
        let t = Instant::now();
        self.m.project_par(x, d, par)?;
        for p in d.parts.iter_mut() {
            kn::scale(&mut p.data, -1.0, par);
        }
        self.tm.project += t.elapsed().as_secs_f64();
        Ok(())
    }

    /// One iteration from `(x, g, f)`; `Some(stop)` ends the run with `Ok`.
    #[allow(clippy::too_many_arguments)]
    fn iteration<O: Objective<S>, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        obj: &mut O,
        x: &mut ProductVec<S>,
        g: &mut ProductVec<S>,
        f: &mut f64,
        gn: &mut f64,
        floor: &mut f64,
    ) -> R<Option<Stop>, O::Error> {
        let (m, opts, par) = (self.m, self.opts, self.par);
        let iter = self.cursor.iter;
        // 1. direction
        let mut d = self.pool.get(m);
        self.two_loop(comm, x, g, &mut d)?;
        let r = m.dots(comm, 2, |k, l| {
            let (pg, pd) = (&g.parts[l], &d.parts[l]);
            let other = if k == 0 { pg } else { pd };
            kn::dot_slots(
                other.data.as_slice(),
                pd.data.as_slice(),
                pd.rows,
                pd.cols,
                par,
            )
        })?;
        let (mut slope, dn) = (r[0], r[1].sqrt());
        let reset = if -slope <= 0.0 || slope.is_nan() {
            self.counts.resets_descent += 1;
            true
        } else if -slope < opts.angle * *gn * dn {
            self.counts.resets_angle += 1;
            true
        } else if dn > opts.dir_bound * *gn {
            self.counts.resets_bound += 1;
            true
        } else {
            false
        };
        if reset {
            for (pd, pg) in d.parts.iter_mut().zip(&g.parts) {
                kn::copy_from(&mut pd.data, pg.data.as_slice(), par);
                kn::scale(&mut pd.data, -1.0, par);
            }
            slope = -(*gn * *gn);
            self.clear_history();
        }
        // the oldest pair is not needed again (the note's rule): its slots take the new pair
        if self.hist.len() >= opts.memory
            && let Some(p) = self.hist.pop_front()
        {
            self.pool.put_h(p.s);
            self.pool.put_h(p.y);
        }
        let t_init = if self.hist.is_empty() {
            1.0f64.min(opts.first_step / *gn)
        } else {
            1.0
        };
        // 2. the curve
        let tc = Instant::now();
        let mut a = if opts.retraction == Retraction::Polar {
            Some(self.pool.get(m))
        } else {
            None
        };
        let fac = {
            let mut dummy = ProductVec { parts: Vec::new() };
            let ar = a.as_mut().unwrap_or(&mut dummy);
            m.curve_setup(comm, opts.retraction, x, ar, &mut d, par)
        };
        let fac = match fac {
            Ok(v) => v,
            Err(e) => {
                if let Some(a) = a {
                    self.pool.put(a);
                }
                self.pool.put(d);
                return Err(e.map_operator(|e| match e {}));
            }
        };
        self.counts.curve_setups += 1;
        self.tm.curve_setup += tc.elapsed().as_secs_f64();
        let phi_ref = self
            .cursor
            .window
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let eps = self.eps_f(obj, *f);
        self.counts.value_noise = eps;
        // 3. line search, 4. the accepted point
        let (t, xn, fg, noise_acc, fac) = {
            let base_a: &ProductVec<S> = match a.as_ref() {
                Some(a) => a,
                None => x,
            };
            let curve = Curve {
                m,
                kind: opts.retraction,
                a: base_a,
                b: &d,
                fac,
                par,
            };
            let res = self.search(comm, obj, &curve, *f, phi_ref, slope, t_init, eps);
            match res {
                Err(e) => {
                    drop(curve);
                    self.release_line(a, d);
                    return Err(e);
                }
                Ok(Search::Fail { trials, noise, bad }) => {
                    drop(curve);
                    self.release_line(a, d);
                    if bad {
                        return Err(SolverError::Method(LbfgsFailure::NonFinite {
                            what: "value or gradient at every line-search trial",
                            iter,
                        }));
                    }
                    return match noise {
                        Some((predicted, noise)) => Ok(Some(Stop::NoiseFloor { predicted, noise })),
                        None => Err(SolverError::Method(LbfgsFailure::LineSearch {
                            iter,
                            trials,
                        })),
                    };
                }
                Ok(Search::Accept {
                    t,
                    point,
                    fg,
                    noise,
                }) => {
                    let tp = Instant::now();
                    let xn = match point {
                        Some(p) => p,
                        None => {
                            let mut p = self.pool.get(m);
                            curve.point_into(t, &mut p);
                            p
                        }
                    };
                    self.tm.point += tp.elapsed().as_secs_f64();
                    (t, xn, fg, noise, curve.fac)
                }
            }
        };
        if let Some(a) = a {
            self.pool.put(a);
        }
        // 5. the direction for s (Polar: B U^H), after A was released
        let s = match opts.pairs {
            PairTransport::Projected => {
                let mut s = self.pool.get(m);
                super::stiefel::direction_from(m, &fac, &d, &mut s, par);
                Some(s)
            }
            PairTransport::Embedded => None,
        };
        let mut xn = xn;
        // 6. re-orthonormalisation on schedule, before the pair and the gradient (review D1)
        let mut fg = fg;
        if opts.reorth_every > 0 && iter % opts.reorth_every == opts.reorth_every - 1 {
            let tr = Instant::now();
            let pre = m.defect_par(comm, &xn, par)?;
            self.counts.max_defect_seen = self.counts.max_defect_seen.max(pre);
            m.newton_schulz(&mut xn, par)?;
            self.counts.reorths += 1;
            let post = m.defect_par(comm, &xn, par)?;
            self.tm.reorth += tr.elapsed().as_secs_f64();
            if let Some((_, gbuf)) = fg.take() {
                self.pool.put(gbuf);
            }
            if post.is_nan() || post > opts.drift_tol {
                if let Some(s) = s {
                    self.pool.put(s);
                }
                self.pool.put(xn);
                self.pool.put(d);
                return Err(SolverError::Method(LbfgsFailure::OffManifold {
                    defect: post,
                }));
            }
        }
        // s
        let tpair = Instant::now();
        let s = match s {
            Some(mut s) => {
                for p in s.parts.iter_mut() {
                    kn::scale(&mut p.data, t, par);
                }
                m.project_par(&xn, &mut s, par)?;
                s
            }
            None => {
                let mut s = self.pool.get(m);
                for ((ps, pn), px) in s.parts.iter_mut().zip(&xn.parts).zip(&x.parts) {
                    kn::sub_into(&mut ps.data, &pn.data, &px.data, par);
                }
                s
            }
        };
        self.tm.pair += tpair.elapsed().as_secs_f64();
        // 7. the gradient at x+ (into d's storage unless the search already has it)
        let (fnew, mut gnew) = match fg {
            Some((fv, gb)) => {
                self.pool.put(d);
                (fv, gb)
            }
            None => {
                let mut gb = d;
                let fv = match self.value_grad(comm, obj, &xn, &mut gb, false) {
                    Ok(v) => v,
                    Err(e) => {
                        self.pool.put(gb);
                        self.pool.put(xn);
                        self.pool.put(s);
                        return Err(e);
                    }
                };
                (fv, gb)
            }
        };
        // 8. y, and one reduction for ||g+||, ||G+||, <s,y>, <y,y>, <s,s>
        let tpair = Instant::now();
        let mut y = self.pool.get(m);
        let pre: Vec<Vec<f64>> = gnew
            .parts
            .iter()
            .map(|p| {
                let w = m.factors()[m.pinfo(p.id).factor].weight;
                let mut v =
                    kn::dot_slots(p.data.as_slice(), p.data.as_slice(), p.rows, p.cols, par);
                if w != 1.0 {
                    v.iter_mut().for_each(|x| *x /= w * w);
                }
                v
            })
            .collect();
        let tproj = Instant::now();
        m.project_par(&xn, &mut gnew, par)?;
        m.unweight(&mut gnew, par);
        self.tm.project += tproj.elapsed().as_secs_f64();
        match opts.pairs {
            PairTransport::Projected => {
                for (py, pg) in y.parts.iter_mut().zip(&g.parts) {
                    kn::copy_from(&mut py.data, pg.data.as_slice(), par);
                }
                m.project_par(&xn, &mut y, par)?;
                for (py, pg) in y.parts.iter_mut().zip(&gnew.parts) {
                    kn::rsub(&mut py.data, pg.data.as_slice(), par);
                }
            }
            PairTransport::Embedded => {
                for ((py, pg), po) in y.parts.iter_mut().zip(&gnew.parts).zip(&g.parts) {
                    kn::sub_into(&mut py.data, &pg.data, &po.data, par);
                }
            }
        }
        let sh = self.store(s);
        let yh = self.store(y);
        let red = m.dots(comm, 5, |k, l| {
            let (ps, py, pg) = (sh.src(l), yh.src(l), &gnew.parts[l]);
            let (r, c) = (pg.rows, pg.cols);
            match k {
                0 => kn::dot_slots(pg.data.as_slice(), pg.data.as_slice(), r, c, par),
                1 => pre[l].clone(),
                2 => kn::dot_slots(&ps, &py, r, c, par),
                3 => kn::dot_slots(&py, &py, r, c, par),
                _ => kn::dot_slots(&ps, &ps, r, c, par),
            }
        })?;
        self.tm.pair += tpair.elapsed().as_secs_f64();
        let (gn2, big2, sy, yy, ss) = (red[0], red[1], red[2], red[3], red[4]);
        let ok = sy > opts.cautious * (ss * yy).sqrt();
        if ok {
            self.hist.push_back(Pair {
                s: sh,
                y: yh,
                meta: PairMeta { sy, yy, made: iter },
            });
        } else {
            self.counts.pairs_skipped += 1;
            if noise_acc {
                self.counts.pairs_skipped_noise += 1;
            }
            self.pool.put_h(sh);
            self.pool.put_h(yh);
        }
        // 9. roles: x <- x+, g <- g+
        std::mem::swap(x, &mut xn);
        self.pool.put(xn);
        std::mem::swap(g, &mut gnew);
        self.pool.put(gnew);
        *f = fnew;
        *gn = gn2.sqrt();
        *floor = 2.0 * self.max_rows().sqrt() * UNIT_ROUNDOFF * big2.sqrt();
        self.cursor.iter += 1;
        self.cursor.t_last = t;
        self.cursor.window.push(fnew);
        while self.cursor.window.len() > opts.nonmonotone {
            self.cursor.window.remove(0);
        }
        if self.cursor.rebuilding {
            self.counts.rebuild_iters += 1;
            if self.hist.len() >= opts.memory {
                self.cursor.rebuilding = false;
            }
        }
        self.sync_cursor();
        self.counts.iterations = self.cursor.iter;
        self.counts.f.push(fnew);
        self.counts.grad_norm.push(*gn);
        self.counts.step.push(t);
        self.counts.peak_vectors = self.counts.peak_vectors.max(self.pool.peak);
        self.counts.peak_f32_vectors = self.counts.peak_f32_vectors.max(self.pool.peak32);
        Ok(None)
    }

    fn release_line(&mut self, a: Option<ProductVec<S>>, d: ProductVec<S>) {
        if let Some(a) = a {
            self.pool.put(a);
        }
        self.pool.put(d);
    }

    /// The line search on `curve` from `phi(0) = f` with reference `phi_ref` and slope `phi'(0) = slope < 0`.
    #[allow(clippy::too_many_arguments)]
    fn search<O: Objective<S>, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        obj: &mut O,
        curve: &Curve<'_, S>,
        f: f64,
        phi_ref: f64,
        slope: f64,
        t0: f64,
        eps: f64,
    ) -> R<Search<S>, O::Error> {
        let m = self.m;
        let (c1, wolfe, max_trials, backtrack) = match self.opts.line_search {
            LineSearch::Armijo {
                c1,
                backtrack,
                max_trials,
            } => (c1, None, max_trials, backtrack),
            LineSearch::Wolfe { c1, c2, max_trials } => {
                (c1, Some(c2), max_trials, Backtrack::Halve)
            }
        };
        // the approximate-Wolfe constants (Hager and Zhang): delta = 0.1, sigma = c2 (0.9 for Armijo runs)
        let sigma = wolfe.unwrap_or(0.9);
        let delta = 0.1;
        let mut t = t0;
        let (mut lo, mut hi) = (0.0f64, f64::INFINITY);
        let mut entered_noise = false;
        let mut last_noise = None;
        let mut scratch: Option<ProductVec<S>> = None;
        // the trial scratch is a pool vector; it is returned before a trial that forms the point itself
        let mut trials = 0u32;
        let mut bad = 0u32;
        let out = loop {
            if trials >= max_trials {
                break Search::Fail {
                    trials,
                    noise: last_noise,
                    bad: bad == trials,
                };
            }
            trials += 1;
            self.counts.trials += 1;
            let pred = c1 * t * slope.abs();
            let noise = pred < eps;
            if noise && !entered_noise {
                entered_noise = true;
                self.counts.noise_mode_iters += 1;
            }
            if noise || wolfe.is_some() {
                // the point, the gradient there and the exact derivative
                if let Some(sc) = scratch.take() {
                    self.pool.put(sc);
                }
                let tp = Instant::now();
                let mut pt = self.pool.get(m);
                curve.point_into(t, &mut pt);
                self.tm.point += tp.elapsed().as_secs_f64();
                let mut gt = self.pool.get(m);
                let ft = match self.value_grad(comm, obj, &pt, &mut gt, true) {
                    Ok(v) => v,
                    Err(SolverError::Method(LbfgsFailure::NonFinite { .. })) => f64::NAN,
                    Err(e) => {
                        self.pool.put(pt);
                        self.pool.put(gt);
                        if let Some(sc) = scratch {
                            self.pool.put(sc);
                        }
                        return Err(e);
                    }
                };
                let td = Instant::now();
                let dt = if ft.is_finite() {
                    curve
                        .dphi(comm, &gt, t)
                        .map_err(|e| e.map_operator(|e| match e {}))?
                } else {
                    f64::NAN
                };
                self.tm.dphi += td.elapsed().as_secs_f64();
                if !(ft.is_finite() && dt.is_finite()) {
                    bad += 1;
                }
                let (too_long, too_short, acc) = if noise {
                    last_noise = Some((pred, eps));
                    let long = ft.is_nan() || ft > f + eps || dt > (2.0 * delta - 1.0) * slope;
                    let short = dt < sigma * slope;
                    (long, short && !long, !long && !short)
                } else {
                    last_noise = None;
                    let long = ft.is_nan() || ft > phi_ref + c1 * t * slope;
                    let short = wolfe.is_some_and(|c2| dt < c2 * slope);
                    (long, short && !long, !long && !short)
                };
                if acc && ft.is_finite() && dt.is_finite() {
                    if let Some(sc) = scratch {
                        self.pool.put(sc);
                    }
                    return Ok(Search::Accept {
                        t,
                        point: Some(pt),
                        fg: Some((ft, gt)),
                        noise,
                    });
                }
                self.pool.put(pt);
                self.pool.put(gt);
                if too_long || !ft.is_finite() || !dt.is_finite() {
                    hi = t;
                    t = 0.5 * (lo + hi);
                } else if too_short {
                    lo = t;
                    t = if hi.is_finite() {
                        0.5 * (lo + hi)
                    } else {
                        2.0 * t
                    };
                }
            } else {
                if scratch.is_none() {
                    scratch = Some(self.pool.get(m));
                }
                let Some(sc) = scratch.as_mut() else { continue };
                let tv = Instant::now();
                let r = obj
                    .value_on_curve(comm, m, curve, t, sc)
                    .map_err(SolverError::Operator);
                self.tm.objective += tv.elapsed().as_secs_f64();
                self.counts.value_evals += 1;
                let ft = match agree(comm, r, self.skip) {
                    Ok(v) => v,
                    Err(e) => {
                        if let Some(sc) = scratch.take() {
                            self.pool.put(sc);
                        }
                        return Err(e);
                    }
                };
                // a non-finite value rejects the trial on every PE (the value is replicated)
                last_noise = None;
                if !ft.is_finite() {
                    bad += 1;
                }
                if ft <= phi_ref + c1 * t * slope {
                    break Search::Accept {
                        t,
                        point: None,
                        fg: None,
                        noise: false,
                    };
                }
                t = match backtrack {
                    Backtrack::Halve => 0.5 * t,
                    Backtrack::Interpolate => {
                        let den = 2.0 * (ft - f - slope * t);
                        let tq = -slope * t * t / den;
                        if den > 0.0 && tq.is_finite() {
                            tq.clamp(0.1 * t, 0.5 * t)
                        } else {
                            0.5 * t
                        }
                    }
                };
            }
        };
        if let Some(sc) = scratch {
            self.pool.put(sc);
        }
        Ok(out)
    }
}

fn resumed_has(c: &LbfgsCounts) -> bool {
    !c.f.is_empty()
}

// ------------------------------------------------------------------------------------------------ checkpoints

/// What [`LbfgsCheckpoint::load`] returns: the start, the iterate, and the history (empty for an x-only checkpoint:
/// a warm restart).
#[derive(Debug)]
#[non_exhaustive]
pub struct Loaded<S> {
    /// the cursor and the counts
    pub start: Start<LbfgsCursor, LbfgsCounts>,
    /// the iterate
    pub x: ProductVec<S>,
    /// the history vectors (`s` then `y` per pair, oldest first)
    pub history: Vec<ProductVec<S>>,
    /// the checkpoint number
    pub step: u64,
    /// loaded under another owner map or PE count
    pub remapped: bool,
}

/// Checkpoints of an L-BFGS run (§10 of the design, with the 22 Dec decisions): **x only** (production: the resume
/// is a warm restart with an empty history, recorded in the counts) or **full** (x and the history in its storage
/// precision, as f64 words: a bitwise resume; a test feature). One block file per PE through
/// [`Checkpointer::write_blocks_multi`] (no gather copy), regions [`PieceRegions`] so that a checkpoint loads under
/// another owner map or PE count. Retention: with [`crate::checkpoint::Slots::Two`] and
/// [`CheckpointConfig::with_verify`] only the newest complete checkpoint is kept (written, verified, then the previous
/// one removed).
#[derive(Debug)]
pub struct LbfgsCheckpoint {
    ck: Checkpointer,
    regions: PieceRegions,
    full: bool,
    memory: usize,
}

impl LbfgsCheckpoint {
    /// **Collective.** The identity is `m`'s and `opts`' entries plus the mode; the owner map is not in it.
    pub fn new<S: Scalar, C: Comm + ?Sized>(
        comm: &mut C,
        m: &StiefelProduct<S>,
        opts: &LbfgsOpts,
        cfg: CheckpointConfig,
        full: bool,
    ) -> Result<Self, CkptError> {
        let nvec = if full { 1 + 2 * opts.memory as u64 } else { 1 };
        let regions = m.regions(nvec).ok_or(CkptError::InvalidArgument(
            "too many pieces for a checkpoint",
        ))?;
        let mut id = m.identity_entries();
        id.extend(opts.identity_entries());
        id.push((
            "s2_mode".into(),
            if full { "full".into() } else { "x".into() },
        ));
        let ck = Checkpointer::with_identity(
            comm,
            cfg,
            0,
            regions.local_len() as usize,
            regions.global_len(),
            id,
        )?
        .with_regions(comm, &regions)?;
        Ok(Self {
            ck,
            regions,
            full,
            memory: opts.memory,
        })
    }

    /// Seconds of the last write on this PE.
    pub fn last_write_seconds(&self) -> f64 {
        self.ck.last_write_seconds()
    }

    /// **Collective.** Write the step's state (x, and in full mode the history padded to `2 m` vectors).
    pub fn write<S: Scalar, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        step: &LbfgsStep<'_, S>,
    ) -> Result<(), CkptError> {
        let mut owned: Vec<ProductVec<S>> = Vec::new();
        if self.full {
            for k in 0..step.history_len() {
                if let Some(v) = step.history_vec(k) {
                    owned.push(v);
                }
            }
        }
        let zero: Vec<f64> = vec![
            0.0;
            step.x()
                .parts
                .iter()
                .map(|p| p.data.len() * S::WORDS)
                .max()
                .unwrap_or(0)
        ];
        let mut parts: Vec<&[f64]> = step
            .x()
            .parts
            .iter()
            .map(|p| crate::dense::gemm::as_words(&p.data))
            .collect();
        if self.full {
            for v in &owned {
                parts.extend(
                    v.parts
                        .iter()
                        .map(|p| crate::dense::gemm::as_words(&p.data)),
                );
            }
            for _ in owned.len()..2 * self.memory {
                parts.extend(
                    step.x()
                        .parts
                        .iter()
                        .map(|p| &zero[..p.data.len() * S::WORDS]),
                );
            }
        }
        let mut state = step.counts().to_state(step.cursor());
        state.push(("s2_hist".into(), owned.len().to_string()));
        self.ck.write_blocks_multi(comm, &parts, &state, None)
    }

    /// **Collective.** Load the latest checkpoint, if any. An x-only checkpoint gives a cursor with the history dropped
    /// (a warm restart) and an empty history.
    pub fn load<S: Scalar, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        m: &StiefelProduct<S>,
    ) -> Result<Option<Loaded<S>>, CkptError> {
        let mut x = m.zeros();
        let mut hist: Vec<ProductVec<S>> = if self.full {
            (0..2 * self.memory).map(|_| m.zeros()).collect()
        } else {
            Vec::new()
        };
        let r = {
            let mut parts: Vec<&mut [f64]> = x
                .parts
                .iter_mut()
                .map(|p| crate::dense::gemm::as_words_mut(&mut p.data))
                .collect();
            for v in hist.iter_mut() {
                parts.extend(
                    v.parts
                        .iter_mut()
                        .map(|p| crate::dense::gemm::as_words_mut(&mut p.data)),
                );
            }
            self.ck.load_blocks_multi(comm, &self.regions, &mut parts)?
        };
        let (state, step, remapped) = match r {
            BlockResume::Resumed { state, step, .. } => (state, step, false),
            BlockResume::Remapped { state, step, .. } => (state, step, true),
            _ => return Ok(None),
        };
        let mut start = parse_state(&state).map_err(CkptError::Format)?;
        if self.full {
            let nh: usize = state
                .iter()
                .find(|(k, _)| k == "s2_hist")
                .and_then(|(_, v)| v.parse().ok())
                .ok_or(CkptError::Format("s2_hist"))?;
            if nh != 2 * start.cursor.pairs.len() || nh > hist.len() {
                return Err(CkptError::Format("history length"));
            }
            hist.truncate(nh);
        } else {
            start.cursor = start.cursor.drop_history();
        }
        Ok(Some(Loaded {
            start,
            x,
            history: hist,
            step,
            remapped,
        }))
    }
}
