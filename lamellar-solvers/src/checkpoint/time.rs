//! Checkpoints of the time integrators ([`crate::time`]): the Krylov pair's `new` / `write` / `load` for
//! [`Integrator::run_resumable`](crate::time::Integrator::run_resumable).
//!
//! The state entries are [`TimeCounts::to_state`]'s (`tcur_*`, `tcnt_*`); the identity holds the options that change
//! the results (scheme, step, inner solver, monitor; not `par`) and the output times, plus the operator's identity
//! entries; the regions are the operator's ([`RegionMap`]), so a grid run resumes on another PE count or
//! decomposition through [`Checkpointer::load_time_remap`]. A second-order run
//! ([`Integrator::run_second_order`](crate::time::Integrator::run_second_order)) stores `(u, v)` as one block of
//! `[S; 2]` elements ([`Checkpointer::write_time2`], [`Checkpointer::load_time2`]; the tag encoding is
//! [`BlockElem`]'s).

use super::{
    BlockElem, BlockResume, CheckpointConfig, Checkpointer, CkptError, RegionMap, hex, times_hash,
};
use crate::comm::Comm;
use crate::layout::DistOperator;
use crate::linear::{CgVariant, LinearOpts, Method, Orth};
use crate::outcome::Start;
use crate::time::{
    InnerTol, Scheme, TimeCounts, TimeCursor, TimeOpts, TimeStep, TimeStep2, parse_state,
};

/// The result of [`Checkpointer::load_time`] and [`Checkpointer::load_time_remap`] (as [`super::Resume`] for the
/// Krylov runs).
#[derive(Debug)]
#[non_exhaustive]
pub enum TimeResume {
    /// No checkpoint: start at `t = 0`.
    Fresh,
    /// No `LATEST` but leftover step directories: an interrupted [`super::Slots::One`] write. Start at `t = 0`.
    NoValid {
        /// the leftover names (listed on the root; empty on the other PEs)
        leftovers: Vec<String>,
    },
    /// Resumed: `u` holds this PE's block after `start.cursor.step` steps; the continued run is bitwise an
    /// uninterrupted one.
    Resumed {
        /// pass it as the `start` of [`Integrator::run_resumable`](crate::time::Integrator::run_resumable)
        start: Start<TimeCursor, TimeCounts>,
        /// the application blob (on the root; empty on the other PEs)
        app_state: Vec<u8>,
        /// the checkpoint number
        step: u64,
    },
    /// Resumed from a checkpoint of another PE count or decomposition: `u` is copied exactly; the continued run
    /// agrees with an uninterrupted one to tier 2 (the reductions depend on the PE count).
    Remapped {
        /// as for [`TimeResume::Resumed`]
        start: Start<TimeCursor, TimeCounts>,
        /// the application blob (on the root; empty on the other PEs)
        app_state: Vec<u8>,
        /// the checkpoint number
        step: u64,
        /// the PE count of the writing run
        from_np: usize,
    },
}

fn scheme_line(s: &Scheme) -> String {
    match *s {
        Scheme::Theta { theta } => format!("theta:{}", hex(theta)),
        Scheme::Rk4 => "rk4".into(),
        Scheme::Leapfrog => "leapfrog".into(),
        Scheme::Newmark { beta, gamma } => format!("newmark:{}:{}", hex(beta), hex(gamma)),
    }
}

fn inner_lines(o: &LinearOpts) -> Vec<(String, String)> {
    let orth = match o.orth {
        Orth::Cgs2 => "cgs2",
        Orth::Mgs => "mgs",
    };
    let cg = match o.cg {
        CgVariant::Classic => "classic",
        CgVariant::SingleReduction => "single_reduction",
    };
    vec![
        ("inner_rtol".into(), hex(o.rtol)),
        ("inner_atol".into(), hex(o.atol)),
        ("inner_max_iters".into(), o.max_iters.to_string()),
        ("inner_restart".into(), o.restart.to_string()),
        ("inner_orth".into(), orth.into()),
        ("inner_cg".into(), cg.into()),
        (
            "inner_true_residual_every".into(),
            o.true_residual_every.to_string(),
        ),
    ]
}

/// The identity entries of a time run: everything in `opts` that changes the results (not `par`), and the times.
fn time_lines(o: &TimeOpts, times: &[f64]) -> Vec<(String, String)> {
    let tol = match o.inner_rtol {
        InnerTol::Fixed => "fixed".to_string(),
        InnerTol::StepScaled { c } => format!("step_scaled:{}", hex(c)),
    };
    let method = match o.method {
        None => "auto",
        Some(Method::Cg) => "cg",
        Some(Method::Cocg) => "cocg",
        Some(Method::Gmres) => "gmres",
        Some(Method::Fgmres) => "fgmres",
        Some(Method::Bicgstab) => "bicgstab",
    };
    let mut v: Vec<(String, String)> = vec![
        ("run".into(), "time".into()),
        ("scheme".into(), scheme_line(&o.scheme)),
        ("dt".into(), hex(o.dt)),
        ("inner_tol".into(), tol),
        ("method".into(), method.into()),
        ("monitor".into(), o.monitor_norm.to_string()),
    ];
    v.extend(inner_lines(&o.inner));
    v.push(("times_len".into(), times.len().to_string()));
    v.push(("times_hash".into(), format!("{:016x}", times_hash(times))));
    v
}

impl TimeResume {
    fn from_blocks(r: BlockResume) -> Result<Self, CkptError> {
        let parse = |s: &[(String, String)]| parse_state(s).map_err(CkptError::Format);
        Ok(match r {
            BlockResume::Fresh => Self::Fresh,
            BlockResume::NoValid { leftovers } => Self::NoValid { leftovers },
            BlockResume::Resumed {
                state,
                app_state,
                step,
            } => Self::Resumed {
                start: parse(&state)?,
                app_state,
                step,
            },
            BlockResume::Remapped {
                state,
                app_state,
                step,
                from_np,
            } => Self::Remapped {
                start: parse(&state)?,
                app_state,
                step,
                from_np,
            },
        })
    }
}

impl Checkpointer {
    /// **Collective** (every PE calls it or none). The checkpointer of a first-order time run
    /// ([`Integrator::run_resumable`](crate::time::Integrator::run_resumable)) of `op`: the identity is `opts`
    /// (scheme, `dt`, the inner solver and its tolerances, the monitor; not `par`), `times`, and `op`'s
    /// [`identity_entries`](DistOperator::identity_entries); the regions are `op`'s, as with
    /// [`Self::for_region_map`]. A grid passes its layout. The same checkpointer serves a second-order run
    /// ([`Self::write_time2`]).
    pub fn for_time<C, O>(
        comm: &mut C,
        cfg: CheckpointConfig,
        op: &O,
        opts: &TimeOpts,
        times: &[f64],
    ) -> Result<Self, CkptError>
    where
        C: Comm + ?Sized,
        O: DistOperator + RegionMap + ?Sized,
    {
        let mut entries = time_lines(opts, times);
        entries.extend(op.identity_entries());
        let lo = op.local_range().start;
        Self::open(comm, cfg, lo, op.local_len(), op.global_len(), entries, op)
    }

    /// **Collective** (every PE calls it or none): write the state after a step (the `ckpt` callback's
    /// [`TimeStep`]): this PE's block of `u`, the cursor and the counters, and the root's `app_state`.
    pub fn write_time<S: BlockElem, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        at: &TimeStep<'_, S>,
        app_state: Option<&[u8]>,
    ) -> Result<(), CkptError> {
        let state = at.stats.counts.to_state(&at.cursor);
        self.write_blocks(comm, at.u, &state, app_state)
    }

    /// **Collective** (every PE calls it or none): load the latest checkpoint of a time run into `u` (this PE's
    /// block), with every check of [`Self::load_blocks`]. Every PE gets the same variant.
    pub fn load_time<S: BlockElem, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        u: &mut [S],
    ) -> Result<TimeResume, CkptError> {
        match self.load_blocks(comm, u)? {
            BlockResume::Remapped { .. } => Err(CkptError::Format("unexpected remapped load")),
            r => TimeResume::from_blocks(r),
        }
    }

    /// **Collective** (every PE calls it or none): [`Self::load_time`] that also resumes a checkpoint of another PE
    /// count or decomposition, redistributed by `map` (the layout the run now uses; [`Self::load_blocks_remap`]).
    pub fn load_time_remap<S: BlockElem, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        map: &dyn RegionMap,
        u: &mut [S],
    ) -> Result<TimeResume, CkptError> {
        TimeResume::from_blocks(self.load_blocks_remap(comm, map, u)?)
    }

    /// **Collective** (every PE calls it or none): write the state after a step of a second-order run (the
    /// `ckpt` callback's [`TimeStep2`]): `(u_i, v_i)` as one block of `[S; 2]`, the cursor and the counters.
    pub fn write_time2<S, C>(
        &mut self,
        comm: &mut C,
        at: &TimeStep2<'_, S>,
        app_state: Option<&[u8]>,
    ) -> Result<(), CkptError>
    where
        S: Copy,
        [S; 2]: BlockElem,
        C: Comm + ?Sized,
    {
        // a length mismatch of u and v shows as a block length error in write_blocks (agreed)
        let uv = Self::pairs(at.u, at.v);
        let state = at.stats.counts.to_state(&at.cursor);
        self.write_blocks(comm, &uv, &state, app_state)
    }

    /// **Collective** (every PE calls it or none): [`Self::load_time`] for a second-order run: `u` and `v` (this
    /// PE's blocks) from the `[S; 2]` block of [`Self::write_time2`].
    pub fn load_time2<S, C>(
        &mut self,
        comm: &mut C,
        u: &mut [S],
        v: &mut [S],
    ) -> Result<TimeResume, CkptError>
    where
        S: Copy,
        [S; 2]: BlockElem,
        C: Comm + ?Sized,
    {
        let mut uv = Self::pairs(u, v);
        let r = match self.load_blocks(comm, &mut uv)? {
            BlockResume::Remapped { .. } => {
                return Err(CkptError::Format("unexpected remapped load"));
            }
            r => TimeResume::from_blocks(r)?,
        };
        Self::unpair(&uv, u, v, &r);
        Ok(r)
    }

    /// **Collective** (every PE calls it or none): [`Self::load_time2`] that also resumes a checkpoint of another PE
    /// count or decomposition, redistributed by `map`.
    pub fn load_time2_remap<S, C>(
        &mut self,
        comm: &mut C,
        map: &dyn RegionMap,
        u: &mut [S],
        v: &mut [S],
    ) -> Result<TimeResume, CkptError>
    where
        S: Copy,
        [S; 2]: BlockElem,
        C: Comm + ?Sized,
    {
        let mut uv = Self::pairs(u, v);
        let r = TimeResume::from_blocks(self.load_blocks_remap(comm, map, &mut uv)?)?;
        Self::unpair(&uv, u, v, &r);
        Ok(r)
    }

    /// The `(u, v)` buffer (empty on a length mismatch, which the load refuses collectively).
    fn pairs<S: Copy>(u: &[S], v: &[S]) -> Vec<[S; 2]> {
        if u.len() == v.len() {
            u.iter().zip(v).map(|(&a, &b)| [a, b]).collect()
        } else {
            Vec::new()
        }
    }

    fn unpair<S: Copy>(uv: &[[S; 2]], u: &mut [S], v: &mut [S], r: &TimeResume) {
        if matches!(r, TimeResume::Resumed { .. } | TimeResume::Remapped { .. }) {
            for ((p, a), b) in uv.iter().zip(u.iter_mut()).zip(v.iter_mut()) {
                *a = p[0];
                *b = p[1];
            }
        }
    }
}
