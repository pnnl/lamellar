//! Optional per-phase communication counters (an experiment of the S1-PERF-GRAM1 study; not a stable API).
//!
//! Off unless the environment variable [`ENV`] is `1` when the process first asks (the answer is cached); when off,
//! every function here is a cached flag test and nothing is recorded, so default behaviour and results are unchanged.
//!
//! When on, each thread keeps a [`Profile`]: per *phase* (a `&'static str` label set by [`enter`]), the number of
//! all-reduces, their element counts (total and a power-of-two histogram), the seconds inside the all-reduce (split
//! into the barriers it waits in and the gets and folds), the barriers called through [`super::Comm::barrier`], and
//! the phase's exclusive wall time (time spent while it was the innermost phase). `TeamComm` records into the
//! profile of the thread that calls it, which is the one thread per PE that drives the collectives.

use std::cell::RefCell;
use std::sync::OnceLock;
use std::time::Instant;

/// The environment variable that switches the counters on (`1`).
pub const ENV: &str = "LAMELLAR_SOLVERS_COMM_PROFILE";

/// Histogram buckets: bucket `b` counts calls of `n` elements with `2^(b-1) <= n < 2^b` (bucket 0: `n = 0`); the
/// last bucket also takes everything longer.
pub const BUCKETS: usize = 24;

/// The label of time and calls outside every [`enter`].
pub const OUTSIDE: &str = "-";

/// The counters of one phase.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct PhaseProfile {
    /// all-reduce calls (with more than one PE)
    pub allreduces: u64,
    /// elements (8-byte words) reduced
    pub elements: u64,
    /// calls per element-count bucket (see [`BUCKETS`])
    pub hist: [u64; BUCKETS],
    /// seconds inside the all-reduces
    pub t_allreduce: f64,
    /// of which: seconds waiting for the other PEs (the team barriers inside the all-reduces, and the tree's flag
    /// waits)
    pub t_ar_barrier: f64,
    /// of which: the rest (copies into the scratch, the gets from issue to completion, the local folds)
    pub t_ar_fetch: f64,
    /// calls of `Comm::barrier`
    pub barriers: u64,
    /// seconds in `Comm::barrier`
    pub t_barrier: f64,
    /// exclusive wall seconds (while this was the innermost phase)
    pub wall: f64,
    /// times the phase was entered
    pub entries: u64,
}

/// The counters of every phase seen, in order of first appearance.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Profile {
    /// `(label, counters)`
    pub phases: Vec<(&'static str, PhaseProfile)>,
}

impl Profile {
    /// The counters of `label`, if it was seen.
    pub fn get(&self, label: &str) -> Option<&PhaseProfile> {
        self.phases
            .iter()
            .find(|(l, _)| *l == label)
            .map(|(_, p)| p)
    }

    fn slot(&mut self, label: &'static str) -> &mut PhaseProfile {
        let i = match self.phases.iter().position(|(l, _)| *l == label) {
            Some(i) => i,
            None => {
                self.phases.push((label, PhaseProfile::default()));
                self.phases.len() - 1
            }
        };
        &mut self.phases[i].1
    }
}

struct State {
    current: &'static str,
    since: Instant,
    prof: Profile,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State {
        current: OUTSIDE,
        since: Instant::now(),
        prof: Profile::default(),
    });
}

/// Whether the counters are on ([`ENV`] is `1`; read once per process).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var(ENV).is_ok_and(|v| v == "1"))
}

/// Close the current phase's wall-time interval and make `next` current; returns the previous label.
fn switch(next: &'static str) -> &'static str {
    STATE.with_borrow_mut(|s| {
        let now = Instant::now();
        let prev = s.current;
        s.prof.slot(prev).wall += now.duration_since(s.since).as_secs_f64();
        s.since = now;
        s.current = next;
        prev
    })
}

/// Restores the enclosing phase when dropped.
#[must_use = "the phase ends when the guard is dropped"]
pub struct PhaseGuard {
    prev: Option<&'static str>,
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        if let Some(p) = self.prev {
            switch(p);
        }
    }
}

/// Make `label` the current phase of this thread until the guard is dropped (phases nest; time and calls go to the
/// innermost). A no-op when the counters are off.
pub fn enter(label: &'static str) -> PhaseGuard {
    if !enabled() {
        return PhaseGuard { prev: None };
    }
    let prev = switch(label);
    STATE.with_borrow_mut(|s| s.prof.slot(label).entries += 1);
    PhaseGuard { prev: Some(prev) }
}

/// The bucket of an element count.
pub fn bucket(n: usize) -> usize {
    ((usize::BITS - n.leading_zeros()) as usize).min(BUCKETS - 1)
}

/// Record one all-reduce of `n` elements on this thread's current phase.
// Called only by the lamellar TeamComm.
#[cfg_attr(not(feature = "lamellar"), allow(dead_code))]
pub(crate) fn record_allreduce(n: usize, total: f64, barrier: f64, fetch: f64) {
    if !enabled() {
        return;
    }
    STATE.with_borrow_mut(|s| {
        let cur = s.current;
        let p = s.prof.slot(cur);
        p.allreduces += 1;
        p.elements += n as u64;
        p.hist[bucket(n)] += 1;
        p.t_allreduce += total;
        p.t_ar_barrier += barrier;
        p.t_ar_fetch += fetch;
    });
}

/// Record one `Comm::barrier` on this thread's current phase.
// Called only by the lamellar TeamComm.
#[cfg_attr(not(feature = "lamellar"), allow(dead_code))]
pub(crate) fn record_barrier(t: f64) {
    if !enabled() {
        return;
    }
    STATE.with_borrow_mut(|s| {
        let cur = s.current;
        let p = s.prof.slot(cur);
        p.barriers += 1;
        p.t_barrier += t;
    });
}

/// This thread's counters since the last [`take`] or [`reset`] (the current phase's open interval is closed first),
/// and a reset. Empty when the counters are off.
pub fn take() -> Profile {
    if !enabled() {
        return Profile::default();
    }
    let cur = switch(OUTSIDE);
    switch(cur);
    STATE.with_borrow_mut(|s| std::mem::take(&mut s.prof))
}

/// Clear this thread's counters (the current phase stays current).
pub fn reset() {
    let _ = take();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets() {
        assert_eq!(bucket(0), 0);
        assert_eq!(bucket(1), 1);
        assert_eq!(bucket(2), 2);
        assert_eq!(bucket(3), 2);
        assert_eq!(bucket(4096), 13);
        assert_eq!(bucket(5184), 13);
        assert_eq!(bucket(usize::MAX), BUCKETS - 1);
    }

    #[test]
    fn nesting_and_slots() {
        // the counters may be off in the test environment: exercise the bookkeeping directly
        let mut p = Profile::default();
        p.slot("a").allreduces += 1;
        p.slot("b").allreduces += 2;
        p.slot("a").allreduces += 1;
        assert_eq!(p.get("a").map(|x| x.allreduces), Some(2));
        assert_eq!(p.phases.len(), 2);
        let prev = switch("x");
        assert_eq!(switch(prev), "x");
    }
}
