//! Parameter continuation for a family `F(u; t) = 0`, `t` from `t0` to `t1`, on top of [`newton_krylov`].
//!
//! Each step tries `t + dt` (clipped to `t1`) from a predicted iterate ([`Predictor::Constant`]: the last accepted
//! `u`; [`Predictor::Secant`]: the linear extrapolation through the last two accepted points) and runs Newton there.
//! On success the step is accepted and `dt` grows by `grow` (capped at `dt_max`); when Newton fails by
//! non-convergence, a failed line search, an inner failure or a non-finite residual, the last accepted `u` is
//! restored and `dt` shrinks by `shrink`; below `dt_min` the run fails with [`NewtonFailure::StepUnderflow`]. Other
//! errors (the problem's, the communicator's, a callback's) end the run.
//!
//! Resume: per accepted `t`. The cursor is `(t, dt, accepted steps)`, the state the accepted `u`; with
//! [`Predictor::Constant`] a resumed run continues bitwise (tier 1). [`Predictor::Secant`] needs the previous point,
//! which a resume does not have: its first step after a resume uses the constant predictor.

#![forbid(unsafe_code)]

use super::{
    NewtonCounts, NewtonError, NewtonFailure, NewtonOpts, NonlinearProblem, newton_krylov,
};
use crate::CallbackError;
use crate::comm::Comm;
use crate::error::{SolverError, agree, fallible};
use crate::kernels::{Host, Kernels};
use crate::layout::agree_entry;
use crate::linear::{ApplyError, LinearError, Preconditioner};
use crate::outcome::{Outcome, Start};
use crate::scalar::Scalar;

/// A family `F(u; t) = 0`: the problem sets the parameter; Newton solves at each `t`.
pub trait ParamProblem<S: Scalar>: NonlinearProblem<S> {
    /// Set `t` (local or collective; called on every PE with the same value).
    fn set_param(&mut self, t: f64) -> Result<(), Self::Error>;
}

impl<S: Scalar, P: ParamProblem<S> + ?Sized> ParamProblem<S> for &mut P {
    fn set_param(&mut self, t: f64) -> Result<(), Self::Error> {
        (**self).set_param(t)
    }
}

/// The predictor of the next iterate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Predictor {
    /// the last accepted `u`
    Constant,
    /// linear extrapolation through the last two accepted points
    Secant,
}

/// Options of [`continuation()`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ContinuationOpts {
    /// start of the parameter range
    pub t0: f64,
    /// end of the parameter range (`t1 > t0`)
    pub t1: f64,
    /// first step
    pub dt0: f64,
    /// smallest step before failing
    pub dt_min: f64,
    /// largest step
    pub dt_max: f64,
    /// growth factor after an accepted step (>= 1, default 1.5)
    pub grow: f64,
    /// shrink factor after a failed step (in (0, 1), default 0.5)
    pub shrink: f64,
    /// default [`Predictor::Secant`]
    pub predictor: Predictor,
    /// the Newton options at each parameter
    pub newton: NewtonOpts,
}

impl ContinuationOpts {
    /// From `t0` to `t1` with the first step `dt0`; `dt_min = 1e-6 dt0`, `dt_max = t1 - t0`.
    #[must_use]
    pub fn new(t0: f64, t1: f64, dt0: f64, newton: NewtonOpts) -> Self {
        Self {
            t0,
            t1,
            dt0,
            dt_min: 1e-6 * dt0,
            dt_max: t1 - t0,
            grow: 1.5,
            shrink: 0.5,
            predictor: Predictor::Secant,
            newton,
        }
    }
    /// Set [`Self::predictor`].
    #[must_use]
    pub fn with_predictor(mut self, v: Predictor) -> Self {
        self.predictor = v;
        self
    }
    /// Set [`Self::dt_min`] and [`Self::dt_max`].
    #[must_use]
    pub fn with_dt_bounds(mut self, dt_min: f64, dt_max: f64) -> Self {
        self.dt_min = dt_min;
        self.dt_max = dt_max;
        self
    }
    /// Set [`Self::grow`] and [`Self::shrink`].
    #[must_use]
    pub fn with_factors(mut self, grow: f64, shrink: f64) -> Self {
        self.grow = grow;
        self.shrink = shrink;
        self
    }
    /// Check the options (local).
    pub fn validate(&self) -> Result<(), &'static str> {
        let fin = [
            self.t0,
            self.t1,
            self.dt0,
            self.dt_min,
            self.dt_max,
            self.grow,
            self.shrink,
        ]
        .iter()
        .all(|x| x.is_finite());
        if !fin || self.t1 <= self.t0 {
            return Err("continuation needs finite values and t1 > t0");
        }
        if !(self.dt_min > 0.0 && self.dt_min <= self.dt0 && self.dt0 <= self.dt_max) {
            return Err("continuation needs 0 < dt_min <= dt0 <= dt_max");
        }
        if !(self.grow >= 1.0 && self.shrink > 0.0 && self.shrink < 1.0) {
            return Err("continuation needs grow >= 1 and shrink in (0, 1)");
        }
        self.newton.validate()
    }
}

/// Where a continuation stands: at the accepted parameter `t`, with the next step `dt`.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct ContCursor {
    /// the last accepted parameter
    pub t: f64,
    /// the next step to try
    pub dt: f64,
    /// accepted steps (the solve at `t0` counts as the first)
    pub accepted: u64,
}

/// Deterministic counters of a continuation (checkpointed and restored exactly).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ContCounts {
    /// the accepted parameters, in order
    pub ts: Vec<f64>,
    /// rejected steps
    pub rejected: u64,
    /// Newton iterations, summed
    pub newton_iters: u64,
    /// inner iterations, summed
    pub inner_iters: u64,
}

impl ContCounts {
    /// Whether every field is bitwise equal.
    pub fn bitwise_eq(&self, o: &Self) -> bool {
        self.ts.len() == o.ts.len()
            && self
                .ts
                .iter()
                .zip(&o.ts)
                .all(|(a, b)| a.to_bits() == b.to_bits())
            && self.rejected == o.rejected
            && self.newton_iters == o.newton_iters
            && self.inner_iters == o.inner_iters
    }

    /// The cursor and these counters as checkpoint state entries (keys `ccur_*`, `ccnt_*`; floats as hex).
    pub fn to_state(&self, cursor: &ContCursor) -> Vec<(String, String)> {
        let hex = |x: f64| format!("{:016x}", x.to_bits());
        vec![
            ("ccur_t".into(), hex(cursor.t)),
            ("ccur_dt".into(), hex(cursor.dt)),
            ("ccur_accepted".into(), cursor.accepted.to_string()),
            ("ccnt_ts".into(), super::hex_list(&self.ts)),
            ("ccnt_rejected".into(), self.rejected.to_string()),
            ("ccnt_newton".into(), self.newton_iters.to_string()),
            ("ccnt_inner".into(), self.inner_iters.to_string()),
        ]
    }

    /// The inverse of [`Self::to_state`].
    pub fn parse_state(
        state: &[(String, String)],
    ) -> Result<Start<ContCursor, ContCounts>, &'static str> {
        let get = |k: &str| {
            state
                .iter()
                .find(|(a, _)| a == k)
                .map(|(_, v)| v.as_str())
                .ok_or("missing continuation state entry")
        };
        let int = |k: &str| -> Result<u64, &'static str> {
            get(k)?
                .parse()
                .map_err(|_| "bad integer in continuation state")
        };
        let flt = |k: &str| -> Result<f64, &'static str> {
            u64::from_str_radix(get(k)?, 16)
                .map(f64::from_bits)
                .map_err(|_| "bad float in continuation state")
        };
        Ok(Start::new(
            ContCursor {
                t: flt("ccur_t")?,
                dt: flt("ccur_dt")?,
                accepted: int("ccur_accepted")?,
            },
            ContCounts {
                ts: super::parse_hex_list(get("ccnt_ts")?)?,
                rejected: int("ccnt_rejected")?,
                newton_iters: int("ccnt_newton")?,
                inner_iters: int("ccnt_inner")?,
            },
        ))
    }
}

/// Statistics of a continuation.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ContStats {
    /// deterministic counters
    pub counts: ContCounts,
    /// this PE's seconds in the whole run (informational)
    pub seconds: f64,
}

/// The result of a completed continuation.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct ContResult {
    /// the final parameter (`t1`)
    pub t: f64,
    /// accepted steps
    pub accepted: u64,
}

/// Passed to the step callback after every accepted parameter.
#[derive(Debug)]
#[non_exhaustive]
pub struct ContStep<'a, S> {
    /// the cursor after the step
    pub cursor: ContCursor,
    /// this PE's block of the accepted `u`
    pub u: &'a [S],
    /// the Newton counters of the accepted solve
    pub newton: &'a NewtonCounts,
    /// the counters so far
    pub counts: &'a ContCounts,
}

/// Whether a Newton error is a numerical failure of the solve (retry with a smaller step) or fatal.
fn retryable<A, M>(e: &NewtonError<A, M>) -> bool {
    matches!(
        e,
        SolverError::Method(
            NewtonFailure::NotConverged { .. }
                | NewtonFailure::LineSearch { .. }
                | NewtonFailure::Inner { .. }
                | NewtonFailure::NonFinite { .. }
        )
    )
}

/// Follow `F(u; t) = 0` from `t0` (the initial guess in `u`) to `t1`, or resume from `start` with the accepted `u`.
/// **Collective.** See the [module documentation](self).
#[allow(clippy::too_many_arguments)]
pub fn continuation<S, P, M, C>(
    p: &mut P,
    comm: &mut C,
    u: &mut [S],
    opts: &ContinuationOpts,
    mut precond: impl FnMut(&mut P) -> Result<M, LinearError<P::Error, M::Error>>,
    start: Option<Start<ContCursor, ContCounts>>,
    mut step: impl FnMut(&mut P, &mut C, ContStep<'_, S>) -> Result<(), CallbackError>,
) -> Result<Outcome<ContResult, ContStats>, NewtonError<P::Error, M::Error>>
where
    S: Scalar,
    P: ParamProblem<S>,
    M: Preconditioner<S>,
    C: Comm + ?Sized,
{
    let t_start = std::time::Instant::now();
    let nl = p.local_len();
    let par = opts.newton.par;
    let skip_p = !fallible::<P::Error>();
    let resumed = start.is_some();
    let local: Result<(), NewtonError<P::Error, M::Error>> = (|| {
        opts.validate().map_err(SolverError::InvalidOpts)?;
        if u.len() != nl {
            return Err(SolverError::Shape {
                what: "u",
                expected: nl as u64,
                got: u.len() as u64,
            });
        }
        if let Some(s) = &start
            && !(s.cursor.t >= opts.t0 && s.cursor.t <= opts.t1 && s.cursor.dt > 0.0)
        {
            return Err(SolverError::InvalidInput(
                "the start cursor does not fit the range",
            ));
        }
        Ok(())
    })();
    let _ = agree_entry(comm, local, p)?;
    let k = Host;
    let op_err = |e: P::Error| -> NewtonError<P::Error, M::Error> {
        SolverError::Operator(ApplyError::Operator(e))
    };
    let mut st = ContStats::default();
    let mut saved = k.alloc(nl);
    let mut prev: Option<(f64, Vec<S>)> = None;
    let (mut t, mut dt, mut accepted);
    let mut nothing = |_: &mut P, _: &mut C, _: super::NewtonStep<'_, S>| Ok(());
    match start {
        Some(s) => {
            t = s.cursor.t;
            dt = s.cursor.dt;
            accepted = s.cursor.accepted;
            st.counts = s.counts;
        }
        None => {
            // the solve at t0
            let r = p.set_param(opts.t0).map_err(op_err);
            agree(comm, r, skip_p)?;
            let o = newton_krylov(p, comm, u, &opts.newton, &mut precond, None, &mut nothing)?;
            t = opts.t0;
            dt = opts.dt0;
            accepted = 1;
            st.counts.ts.push(t);
            st.counts.newton_iters += o.result.iters;
            st.counts.inner_iters += o.stats.counts.inner_iters.iter().sum::<u64>();
            let cursor = ContCursor { t, dt, accepted };
            let r = step(
                p,
                comm,
                ContStep {
                    cursor,
                    u,
                    newton: &o.stats.counts,
                    counts: &st.counts,
                },
            )
            .map_err(SolverError::Callback);
            agree(comm, r, false)?;
        }
    }
    while t < opts.t1 {
        let tn = (t + dt).min(opts.t1);
        k.copy(&mut saved, u, par);
        if opts.predictor == Predictor::Secant
            && let Some((tp, up)) = &prev
        {
            // u + (tn - t) / (t - tp) (u - u_prev)
            let w = (tn - t) / (t - tp);
            for i in 0..nl {
                u[i] += (u[i] - up[i]).mul_real(w);
            }
        }
        let r = p.set_param(tn).map_err(op_err);
        agree(comm, r, skip_p)?;
        match newton_krylov(p, comm, u, &opts.newton, &mut precond, None, &mut nothing) {
            Ok(o) => {
                if opts.predictor == Predictor::Secant {
                    match &mut prev {
                        Some((tp, up)) => {
                            *tp = t;
                            k.copy(up, &saved, par);
                        }
                        None => prev = Some((t, saved.clone())),
                    }
                }
                t = tn;
                accepted += 1;
                dt = (dt * opts.grow).min(opts.dt_max);
                st.counts.ts.push(t);
                st.counts.newton_iters += o.result.iters;
                st.counts.inner_iters += o.stats.counts.inner_iters.iter().sum::<u64>();
                let cursor = ContCursor { t, dt, accepted };
                let r = step(
                    p,
                    comm,
                    ContStep {
                        cursor,
                        u,
                        newton: &o.stats.counts,
                        counts: &st.counts,
                    },
                )
                .map_err(SolverError::Callback);
                agree(comm, r, false)?;
            }
            Err(e) if retryable(&e) => {
                k.copy(u, &saved, par);
                st.counts.rejected += 1;
                dt *= opts.shrink;
                if dt < opts.dt_min {
                    return Err(SolverError::Method(NewtonFailure::StepUnderflow { t, dt }));
                }
            }
            Err(e) => return Err(e),
        }
    }
    st.seconds = t_start.elapsed().as_secs_f64();
    Ok(Outcome::new(ContResult { t, accepted }, st, resumed))
}
