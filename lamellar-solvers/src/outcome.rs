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

/// The local reduction kernels a solver ran with (`stats.kernels` of the Krylov propagator and GMRES; the
/// `simd` options select them, the environment variable `LAMELLAR_SOLVERS_SIMD` overrides). Each variant gives
/// deterministic results; the variants give different bits from each other, except that `Lanes` equals `Avx2` and
/// `LanesFma` equals `Avx2Fma` bit for bit (the portable model and the AVX2 code compute the same sums).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KernelVariant {
    /// The default kernels: every chunk summed in element order (`simd = false`, and `simd = true` on a CPU without
    /// the AVX2 code; the bits of the earlier kernels).
    #[default]
    Off,
    /// Fixed SIMD lane order, multiply then add, portable model (only by `LAMELLAR_SOLVERS_SIMD=lanes`).
    Lanes,
    /// Fixed SIMD lane order, fused multiply-adds, portable model (`mul_add`; only by
    /// `LAMELLAR_SOLVERS_SIMD=lanes-fma`).
    LanesFma,
    /// Fixed SIMD lane order, multiply then add, AVX2 code.
    Avx2,
    /// Fixed SIMD lane order, fused multiply-adds, AVX2 + FMA code.
    Avx2Fma,
}

impl KernelVariant {
    /// The name, as `LAMELLAR_SOLVERS_SIMD` spells it: `off`, `lanes`, `lanes-fma`, `avx2`, `avx2-fma`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Lanes => "lanes",
            Self::LanesFma => "lanes-fma",
            Self::Avx2 => "avx2",
            Self::Avx2Fma => "avx2-fma",
        }
    }

    pub(crate) fn of(sel: Option<crate::kernels::lanes::Sel>) -> Self {
        match sel {
            None => Self::Off,
            Some(s) => match (s.fma, s.accel) {
                (false, false) => Self::Lanes,
                (true, false) => Self::LanesFma,
                (false, true) => Self::Avx2,
                (true, true) => Self::Avx2Fma,
            },
        }
    }
}

impl std::fmt::Display for KernelVariant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
