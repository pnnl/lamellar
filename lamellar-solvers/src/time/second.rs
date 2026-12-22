//! Second-order problems `u'' = -K u + f(t)`: Störmer-Verlet (leapfrog) and Newmark, through
//! [`Integrator::run_second_order`].

use super::{
    Integrator, Monitor, Scheme, TimeCounts, TimeCursor, TimeError, TimeFailure, TimeStats,
};
use crate::CallbackError;
use crate::comm::Comm;
use crate::error::{SolverError, agree, fallible};
use crate::kernels::{Host, Kernels};
use crate::layout::{DistOperator, agree_entry};
use crate::linear::{
    ApplyError, LinearOperator, LinearSolver, Method, OpProps, Preconditioner, Shifted,
};
use crate::outcome::{Outcome, Start};
use crate::scalar::Scalar;
use std::ops::Range;
use std::time::Instant;

/// `u'' = -K u + f(t)` with the identity mass (wave equations, Newmark).
pub trait SecondOrder<S: Scalar>: DistOperator {
    /// The problem's error ([`Infallible`](std::convert::Infallible) skips the per-call agreement).
    type Error: std::error::Error + Send + Sync + 'static;
    /// `y = K u`. **Collective.**
    fn apply_k(&mut self, u: &[S], y: &mut [S]) -> Result<(), Self::Error>;
    /// `f = f(t)`. **Collective.** Default zero; called only if [`Self::has_forcing`].
    fn forcing(&mut self, t: f64, f: &mut [S]) -> Result<(), Self::Error> {
        let _ = t;
        f.iter_mut().for_each(|v| *v = S::zero());
        Ok(())
    }
    /// Whether [`Self::forcing`] is nonzero (default `false`).
    fn has_forcing(&self) -> bool {
        false
    }
    /// The mass matrix is the identity (default `true`; only that case is supported).
    fn mass_is_identity(&self) -> bool {
        true
    }
    /// `K`'s declared properties (Newmark's inner method is chosen from them). Default: symmetric positive
    /// definite and real, as a stiffness matrix.
    fn k_properties(&self) -> OpProps {
        OpProps::SPD
    }
    /// `K`'s diagonal on this PE (for Jacobi). Default `None`.
    fn k_diagonal(&self, d: &mut [S]) -> Option<()> {
        let _ = d;
        None
    }
}

impl<S: Scalar, P: SecondOrder<S> + ?Sized> SecondOrder<S> for &mut P {
    type Error = P::Error;
    fn apply_k(&mut self, u: &[S], y: &mut [S]) -> Result<(), Self::Error> {
        (**self).apply_k(u, y)
    }
    fn forcing(&mut self, t: f64, f: &mut [S]) -> Result<(), Self::Error> {
        (**self).forcing(t, f)
    }
    fn has_forcing(&self) -> bool {
        (**self).has_forcing()
    }
    fn mass_is_identity(&self) -> bool {
        (**self).mass_is_identity()
    }
    fn k_properties(&self) -> OpProps {
        (**self).k_properties()
    }
    fn k_diagonal(&self, d: &mut [S]) -> Option<()> {
        (**self).k_diagonal(d)
    }
}

/// A [`SecondOrder`] problem's `K` as a [`LinearOperator`] (by value: pass `StiffnessOperator(&mut p)`).
#[derive(Debug)]
pub struct StiffnessOperator<P>(pub P);

impl<P: DistOperator> DistOperator for StiffnessOperator<P> {
    fn global_len(&self) -> u64 {
        self.0.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.0.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.0.identity_entries()
    }
}

impl<S: Scalar, P: SecondOrder<S>> LinearOperator<S> for StiffnessOperator<P> {
    type Error = P::Error;
    fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Self::Error> {
        self.0.apply_k(x, y)
    }
    fn properties(&self) -> OpProps {
        self.0.k_properties()
    }
    fn diagonal(&self, d: &mut [S]) -> Option<()> {
        self.0.k_diagonal(d)
    }
}

/// Passed to the checkpoint callback of [`Integrator::run_second_order`] after every step.
#[derive(Debug)]
#[non_exhaustive]
pub struct TimeStep2<'a, S> {
    /// the cursor after the step
    pub cursor: TimeCursor,
    /// `t = cursor.step * dt`
    pub t: f64,
    /// this PE's block of `u`
    pub u: &'a [S],
    /// this PE's block of `v = u'`
    pub v: &'a [S],
    /// the statistics so far
    pub stats: &'a TimeStats,
}

impl<S: Scalar> Integrator<S> {
    /// Integrate `u'' = -K u + f` with [`Scheme::Leapfrog`] or [`Scheme::Newmark`] from `(u, v)` (this PE's blocks
    /// at `t = 0`, or at the start cursor) to the output `times`, calling `out(p, comm, t, u, v)` at each and
    /// `ckpt(p, comm, step)` after every step. `m` preconditions Newmark's `I + β dt^2 K` (unused for `β = 0`).
    /// **Collective.** See the [module documentation](super).
    ///
    /// Each `ckpt` call is agreed (one all-reduce per step); each `out` call likewise, at the output times only.
    /// [`Self::run_second_order_fresh`] has no `ckpt` and no per-step agreement.
    #[allow(clippy::too_many_arguments)]
    pub fn run_second_order<P, M, C>(
        &mut self,
        p: &mut P,
        m: &mut M,
        comm: &mut C,
        u: &mut [S],
        v: &mut [S],
        times: &[f64],
        start: Option<Start<TimeCursor, TimeCounts>>,
        out: impl FnMut(&mut P, &mut C, f64, &[S], &[S]) -> Result<(), CallbackError>,
        ckpt: impl FnMut(&mut P, &mut C, TimeStep2<'_, S>) -> Result<(), CallbackError>,
    ) -> Result<Outcome<TimeCursor, TimeStats>, TimeError<P::Error, M::Error>>
    where
        P: SecondOrder<S>,
        M: Preconditioner<S> + ?Sized,
        C: Comm + ?Sized,
    {
        self.run_second(p, m, comm, u, v, times, start, out, Some(ckpt))
    }

    /// [`Self::run_second_order`] from the start, without checkpoints: no callback agreement per step, so leapfrog
    /// on an [`Infallible`](std::convert::Infallible) problem without `monitor_norm` does no reduction per step.
    #[allow(clippy::too_many_arguments)]
    pub fn run_second_order_fresh<P, M, C>(
        &mut self,
        p: &mut P,
        m: &mut M,
        comm: &mut C,
        u: &mut [S],
        v: &mut [S],
        times: &[f64],
        out: impl FnMut(&mut P, &mut C, f64, &[S], &[S]) -> Result<(), CallbackError>,
    ) -> Result<Outcome<TimeCursor, TimeStats>, TimeError<P::Error, M::Error>>
    where
        P: SecondOrder<S>,
        M: Preconditioner<S> + ?Sized,
        C: Comm + ?Sized,
    {
        let no_ckpt = None::<fn(&mut P, &mut C, TimeStep2<'_, S>) -> Result<(), CallbackError>>;
        self.run_second(p, m, comm, u, v, times, None, out, no_ckpt)
    }

    /// The second-order loop; `ckpt = None` skips the callback and its per-step agreement.
    #[allow(clippy::too_many_arguments)]
    fn run_second<P, M, C, K>(
        &mut self,
        p: &mut P,
        m: &mut M,
        comm: &mut C,
        u: &mut [S],
        v: &mut [S],
        times: &[f64],
        start: Option<Start<TimeCursor, TimeCounts>>,
        mut out: impl FnMut(&mut P, &mut C, f64, &[S], &[S]) -> Result<(), CallbackError>,
        mut ckpt: Option<K>,
    ) -> Result<Outcome<TimeCursor, TimeStats>, TimeError<P::Error, M::Error>>
    where
        P: SecondOrder<S>,
        M: Preconditioner<S> + ?Sized,
        C: Comm + ?Sized,
        K: FnMut(&mut P, &mut C, TimeStep2<'_, S>) -> Result<(), CallbackError>,
    {
        let t_start = Instant::now();
        let opts = self.opts.clone();
        let (dt, par) = (opts.dt, opts.par);
        let skip_p = !fallible::<P::Error>();
        let nl = p.local_len();
        let resumed = start.is_some();
        let mut out_steps = Vec::with_capacity(times.len());
        let (beta, gamma) = match opts.scheme {
            Scheme::Leapfrog => (0.0, 0.5),
            Scheme::Newmark { beta, gamma } => (beta, gamma),
            _ => (f64::NAN, f64::NAN),
        };
        let local: Result<(), TimeError<P::Error, M::Error>> = (|| {
            opts.validate().map_err(SolverError::InvalidOpts)?;
            if beta.is_nan() {
                return Err(SolverError::InvalidInput(
                    "run_second_order needs Scheme::Leapfrog or Scheme::Newmark",
                ));
            }
            if !p.mass_is_identity() {
                return Err(SolverError::Unsupported(
                    "a mass matrix other than the identity",
                ));
            }
            for (what, len) in [
                ("u", u.len()),
                ("v", v.len()),
                ("integrator length", self.n),
            ] {
                if len != nl {
                    return Err(SolverError::Shape {
                        what,
                        expected: nl as u64,
                        got: len as u64,
                    });
                }
            }
            if m.local_range() != p.local_range() || m.global_len() != p.global_len() {
                return Err(SolverError::Shape {
                    what: "preconditioner layout",
                    expected: p.local_range().start,
                    got: m.local_range().start,
                });
            }
            out_steps = super::output_steps(times, dt, start.as_ref().map(|s| &s.cursor))?;
            Ok(())
        })();
        let _ = agree_entry(comm, local, p)?;
        let k = Host;
        self.stages.resize_with(2, Vec::new);
        // rhs only for an implicit step, g only with forcing as well
        let (need_rhs, need_g) = (beta > 0.0, beta > 0.0 && p.has_forcing());
        for (w, need) in [
            (&mut self.rhs, need_rhs),
            (&mut self.tmp, true),
            (&mut self.g, need_g),
        ]
        .into_iter()
        .chain(self.stages.iter_mut().map(|w| (w, true)))
        {
            if need && w.len() != nl {
                *w = k.alloc(nl);
            }
        }
        let op_err = |e: P::Error| -> TimeError<P::Error, M::Error> {
            SolverError::Operator(ApplyError::Operator(e))
        };
        let callback = |r: Result<(), CallbackError>| -> Result<(), TimeError<P::Error, M::Error>> {
            r.map_err(SolverError::Callback)
        };
        let mut st = TimeStats::default();
        let (mut step, mut ti) = (0u64, 0usize);
        if let Some(s) = start {
            step = s.cursor.step;
            ti = s.cursor.ti;
            st.counts = s.counts;
        }
        let [a, anew] = match self.stages.get_mut(..2) {
            Some([a, b]) => [a, b],
            _ => return Err(SolverError::InvalidInput("stage vectors")),
        };
        // a = f(t) - K u (in `out`), with `ku` = K u left in `kbuf`
        let accel = |p: &mut P,
                     comm: &mut C,
                     t: f64,
                     u: &[S],
                     out: &mut [S],
                     kbuf: &mut [S],
                     st: &mut TimeStats|
         -> Result<(), TimeError<P::Error, M::Error>> {
            let r = p.apply_k(u, kbuf).map_err(op_err);
            agree(comm, r, skip_p)?;
            st.counts.applies += 1;
            if p.has_forcing() {
                let r = p.forcing(t, out).map_err(op_err);
                agree(comm, r, skip_p)?;
            } else {
                k.fill(out, S::zero(), par);
            }
            k.axpy(-S::one(), kbuf, out, par);
            Ok(())
        };
        let energy =
            |comm: &mut C, u: &[S], v: &[S], ku: &[S]| -> Result<f64, crate::comm::CommError> {
                let mut b = [k.local_norm2(v, par) + k.local_dot(u, ku, par).re()];
                comm.allreduce_sum(&mut b)?;
                Ok(0.5 * b[0])
            };
        let t0 = step as f64 * dt;
        accel(p, comm, t0, u, a, &mut self.tmp, &mut st)?;
        if resumed {
            // the resumed run recomputes the state's acceleration: not counted (the counters stay bitwise)
            st.counts.applies -= 1;
        }
        if opts.monitor_norm {
            st.counts.monitor = Some(Monitor::Energy);
            if st.counts.monitor0.is_none() {
                st.counts.monitor0 = Some(energy(comm, u, v, &self.tmp)?);
            }
        }
        while ti < times.len() && out_steps[ti] == step {
            let tc = Instant::now();
            let r = out(p, comm, times[ti], u, v);
            agree(comm, callback(r), false)?;
            st.timings.callbacks += tc.elapsed().as_secs_f64();
            ti += 1;
        }
        while ti < times.len() {
            let t1 = (step + 1) as f64 * dt;
            let tr = Instant::now();
            // u~ = u + dt v + (1/2 - β) dt^2 a
            k.axpy(S::from_real(dt), v, u, par);
            k.axpy(S::from_real((0.5 - beta) * dt * dt), a, u, par);
            st.timings.rhs += tr.elapsed().as_secs_f64();
            if beta > 0.0 {
                let ts = Instant::now();
                // rhs = u~ + β dt^2 f_{n+1}; solve (I + β dt^2 K) u = rhs from u~
                k.copy(&mut self.rhs, u, par);
                if p.has_forcing() {
                    let r = p.forcing(t1, &mut self.g).map_err(op_err);
                    agree(comm, r, skip_p)?;
                    k.axpy(S::from_real(beta * dt * dt), &self.g, &mut self.rhs, par);
                }
                let mut sys = Shifted::new(
                    StiffnessOperator(&mut *p),
                    S::from_real(beta * dt * dt),
                    S::one(),
                );
                if self.solver.is_none() {
                    let method = opts.method.unwrap_or_else(|| {
                        let pr = sys.properties();
                        if pr.hermitian && pr.positive_definite {
                            Method::Cg
                        } else if pr.is_symmetric() {
                            Method::Cocg
                        } else {
                            Method::Gmres
                        }
                    });
                    let inner = opts.inner.clone().with_rtol(opts.inner_rtol_value());
                    let s = LinearSolver::new(method, inner).map_err(|e| {
                        e.widen()
                            .map_method(|failure| TimeFailure::Inner { step, failure })
                    })?;
                    self.solver = Some(s);
                }
                let Some(solver) = self.solver.as_mut() else {
                    return Err(SolverError::InvalidInput("inner solver"));
                };
                let o = solver
                    .solve(&mut sys, m, comm, &self.rhs, u)
                    .map_err(|e| e.map_method(|failure| TimeFailure::Inner { step, failure }))?;
                let c = &o.stats.counts;
                st.counts.applies += c.matvecs;
                st.counts.inner_iters += c.iters;
                st.counts.max_inner_iters = st.counts.max_inner_iters.max(c.iters);
                st.timings.solve += ts.elapsed().as_secs_f64();
            }
            let tr = Instant::now();
            accel(p, comm, t1, u, anew, &mut self.tmp, &mut st)?;
            // v += dt ((1 - γ) a + γ a_new)
            k.axpy(S::from_real((1.0 - gamma) * dt), a, v, par);
            k.axpy(S::from_real(gamma * dt), anew, v, par);
            std::mem::swap(a, anew);
            st.timings.rhs += tr.elapsed().as_secs_f64();
            step += 1;
            st.counts.steps += 1;
            if opts.monitor_norm {
                let e = energy(comm, u, v, &self.tmp)?;
                if !e.is_finite() {
                    return Err(SolverError::Method(TimeFailure::NonFinite { step }));
                }
                let d = (e - st.counts.monitor0.unwrap_or(e)).abs();
                st.counts.max_monitor_drift = st.counts.max_monitor_drift.max(d);
            }
            let tc = Instant::now();
            while ti < times.len() && out_steps[ti] == step {
                let r = out(p, comm, times[ti], u, v);
                agree(comm, callback(r), false)?;
                ti += 1;
            }
            if let Some(ckpt) = ckpt.as_mut() {
                let cursor = TimeCursor { step, ti };
                let r = ckpt(
                    p,
                    comm,
                    TimeStep2 {
                        cursor,
                        t: step as f64 * dt,
                        u,
                        v,
                        stats: &st,
                    },
                );
                agree(comm, callback(r), false)?;
            }
            st.timings.callbacks += tc.elapsed().as_secs_f64();
        }
        st.timings.total = t_start.elapsed().as_secs_f64();
        Ok(Outcome::new(TimeCursor { step, ti }, st, resumed))
    }
}
