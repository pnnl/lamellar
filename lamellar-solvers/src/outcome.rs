//! What the collective solvers return ([`Outcome`]) and where a resumed run starts ([`Start`]), the same in both
//! families.
//!
//! - **Return shape.** Every top-level collective solver returns `Outcome { result, stats, resumed }`. Large outputs
//!   that the caller owns are evolved in place (krylov's `psi`) and are not repeated in `result`.
//! - **Stats.** `stats.counts` is deterministic: the same on every PE, bitwise reproducible at tier 1, checkpointed
//!   and restored exactly, compared with `bitwise_eq`. `stats.timings` holds this PE's seconds: never checkpointed,
//!   never compared.
//! - **Resume.** A caller-driven run (`*_resumable`, `sequence`) takes `start: Option<Start<Cursor, Counts>>`; a
//!   resumed run's final counts equal those of an uninterrupted run.
//!
//! Local functions (no communication, no resume) return named structs instead (`elim::KernelResult`, ...).

/// What a top-level collective solver returns on every PE. In-place outputs (krylov's `psi`) stay in place.
#[derive(Clone, Debug)]
#[non_exhaustive]
#[must_use]
pub struct Outcome<R, S> {
    /// The result (the same on every PE unless the function documents a root-only result).
    pub result: R,
    /// Counters (deterministic) and timings (this PE).
    pub stats: S,
    /// The run continued from a start cursor or a checkpoint.
    pub resumed: bool,
}

impl<R, S> Outcome<R, S> {
    pub(crate) fn new(result: R, stats: S, resumed: bool) -> Self {
        Self {
            result,
            stats,
            resumed,
        }
    }
}

/// Where a resumed run starts: the cursor and the deterministic counters so far (from a checkpoint, for example
/// `checkpoint::Resume::Resumed { start, .. }`).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Start<C, K> {
    /// where the run stands
    pub cursor: C,
    /// the deterministic counters at that point
    pub counts: K,
}

impl<C, K> Start<C, K> {
    /// A start from a cursor and the counters at that point.
    #[must_use]
    pub fn new(cursor: C, counts: K) -> Self {
        Self { cursor, counts }
    }
}
