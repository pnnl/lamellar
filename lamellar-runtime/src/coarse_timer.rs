//! A timer for "has this loop been stuck for N seconds?" warnings in loops that spin once per executor pass.
//!
//! Reading the clock (`Instant::now()` / `elapsed()`) costs ~20-25 ns and these loops run every few microseconds on every PE, so the
//! plain version showed up at ~5% of the time of a message-heavy run.  `CoarseTimer` only looks at the clock every 256th call (and
//! never in a loop that exits on its first iteration), which makes a warning late by at most 256 iterations -- immaterial for
//! timeouts measured in seconds.
use std::time::Instant;

pub(crate) struct CoarseTimer {
    calls: u32,
    start: Option<Instant>,
}

impl CoarseTimer {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            calls: 0,
            start: None,
        }
    }

    /// True (and the timer restarts) when more than `secs` seconds have passed since the timer was last restarted.
    #[inline]
    pub(crate) fn exceeded(&mut self, secs: f64) -> bool {
        self.calls = self.calls.wrapping_add(1);
        if self.calls & 0xff != 0 {
            return false;
        }
        let now = Instant::now();
        match self.start {
            None => {
                self.start = Some(now);
                false
            }
            Some(s) if now.duration_since(s).as_secs_f64() > secs => {
                self.start = Some(now);
                true
            }
            Some(_) => false,
        }
    }
}
