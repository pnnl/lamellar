//! Checkpoint / resume of the Wiedemann sequence on the crate's [`Checkpointer`] (`write_blocks` / `load_blocks`).
//!
//! A checkpoint holds this PE's rows of the iterate `X_step` (canonical residues, `u64` blocks) and, in the root's
//! application blob, the terms `S_0 ..= S_step` (little-endian `u64`). The identity records `p`, `N`, `b_u`, `b_v`,
//! the seed, the sampler version, the projection and the caller's operator description; a resumed run must match
//! all of them, and the iterate must reproduce the last stored term (`U^T X_step = S_step`) before the run continues.
//! The checkpointer refuses another PE count or layout (`CkptError::LayoutMismatch`): resume on the same layout.

use super::{
    MinPolyOrRank, ModpOperator, SequenceCursor, WiedemannOpts, WiedemannStats, finish,
    sequence_stats,
};
use crate::checkpoint::{BlockResume, CheckpointConfig, CheckpointPolicy, Checkpointer, CkptError};
use crate::comm::Comm;
use crate::modp::ModpError;
use crate::modp::field::{PrimeField, Sampler};

/// The checkpoint state of one Wiedemann run (see the module documentation of `wiedemann::ckpt`: iterate blocks plus the terms in the application blob).
pub struct WiedemannCheckpoint {
    ck: Checkpointer,
    policy: CheckpointPolicy,
}

impl WiedemannCheckpoint {
    /// **Collective.** A checkpointer for `op` and `opts` in `cfg.dir`, writing when `policy` says so.
    /// `operator_id` describes the operator (for example its matrix id and preconditioner) and is part of the
    /// identity. All PEs or none.
    pub fn new<F: PrimeField, Op: ModpOperator<F>, C: Comm + ?Sized>(
        comm: &mut C,
        cfg: CheckpointConfig,
        policy: CheckpointPolicy,
        op: &Op,
        opts: &WiedemannOpts,
        operator_id: &str,
    ) -> Result<Self, CkptError> {
        let w = opts.block_right as u64;
        let lr = op.local_range();
        let n = op.global_len();
        let id = vec![
            ("modp_p".to_string(), op.field().modulus().to_string()),
            ("modp_b_u".to_string(), opts.block_left.to_string()),
            ("modp_b_v".to_string(), opts.block_right.to_string()),
            ("modp_seed".to_string(), opts.seed.to_string()),
            ("modp_sampler".to_string(), Sampler::VERSION.to_string()),
            ("modp_projection".to_string(), format!("{:?}", opts.left)),
            ("modp_target".to_string(), format!("{:?}", opts.target)),
            (
                "modp_stable_steps".to_string(),
                opts.stable_steps.to_string(),
            ),
            (
                "modp_operator".to_string(),
                operator_id.replace(['\n', '\r'], " "),
            ),
        ];
        let lo = lr.start.saturating_mul(w);
        let len = ((lr.end.saturating_sub(lr.start)) * w) as usize;
        let ck = Checkpointer::with_identity(comm, cfg, lo, len, n.saturating_mul(w), id)?;
        Ok(Self { ck, policy })
    }

    /// The underlying checkpointer.
    pub fn checkpointer(&self) -> &Checkpointer {
        &self.ck
    }
}

fn terms_to_bytes(t: &[u64]) -> Vec<u8> {
    t.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn bytes_to_terms(b: &[u8]) -> Option<Vec<u64>> {
    let (chunks, rest) = b.as_chunks::<8>();
    rest.is_empty()
        .then(|| chunks.iter().map(|c| u64::from_le_bytes(*c)).collect())
}

/// **Collective.** [`super::block_wiedemann`] with checkpoints: resumes from the latest checkpoint in `ck` if there
/// is one (after checking `U^T X_step = S_step`), writes checkpoints when the policy says so, and returns the result
/// on every PE with `true` if the run resumed. All PEs or none.
pub fn block_wiedemann_resumable<F, Op, C>(
    op: &mut Op,
    comm: &mut C,
    opts: &WiedemannOpts,
    ck: &mut WiedemannCheckpoint,
) -> Result<(MinPolyOrRank, WiedemannStats, bool), ModpError<Op::Error>>
where
    F: PrimeField,
    Op: ModpOperator<F>,
    C: Comm,
{
    let f = *op.field();
    let w = opts.block_right;
    let lr = op.local_range();
    // saturating: an inverted range is reported by the agreed check below, not by a panic on one PE
    let nloc = lr.end.saturating_sub(lr.start) as usize;
    let mut buf = vec![0u64; nloc * w];
    let start = match ck.ck.load_blocks::<u64, C>(comm, &mut buf)? {
        BlockResume::Resumed {
            state, app_state, ..
        } => {
            let step = state
                .iter()
                .find(|(k, _)| k == "modp_step")
                .and_then(|(_, v)| v.parse::<u64>().ok());
            let terms = if comm.rank() == 0 {
                bytes_to_terms(&app_state)
            } else {
                Some(Vec::new())
            };
            let local = match (step, terms) {
                (Some(s), Some(t)) => Ok((s, t)),
                _ => Err(ModpError::Ckpt(CkptError::Format("modp checkpoint state"))),
            };
            let any = crate::comm::any_failed(comm, local.is_err())?;
            let (s, t) = local?;
            if any {
                return Err(ModpError::Remote);
            }
            Some(SequenceCursor {
                step: s + 1,
                x_step: s,
                x: buf,
                terms: t,
            })
        }
        BlockResume::Fresh | BlockResume::NoValid { .. } => None,
    };
    let resumed = start.is_some();
    let mut stats = WiedemannStats::default();
    let ckr = &mut ck.ck;
    let policy = ck.policy;
    let seq = sequence_stats(
        op,
        comm,
        opts,
        0..w,
        start,
        |comm, st| {
            if !ckr.due(comm, &policy)? {
                return Ok(());
            }
            let x = st.iterate();
            let state = vec![("modp_step".to_string(), st.step.to_string())];
            let blob = st.terms.map(terms_to_bytes);
            ckr.write_blocks(comm, &x, &state, blob.as_deref())?;
            Ok(())
        },
        &mut stats,
    )?;
    let r = finish(&f, comm, opts, seq, &mut stats)?;
    Ok((r, stats, resumed))
}
