//! Runs one scenario under loom with a given preemption bound, counts the executions (loom "iterations") and the
//! wall time, and prints a `RESULT` line. On a failure it prints the event trace of the failing execution.
//!
//! The trace and the ghost state used by the properties are plain `std` values, not loom objects: loom runs every
//! modelled thread as a coroutine on the calling OS thread, so a `std` value read inside the model is the value at
//! that point of the interleaving, and it adds no synchronisation (no happens-before edge) that could hide a bug.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

thread_local! {
    /// events recorded by actors other than the drop AM (a measure of user-thread progress)
    static PROGRESS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static TRACE: RefCell<Vec<(&'static str, &'static str, usize)>> = const { RefCell::new(Vec::new()) };
}

/// Records one event of the current execution: (actor, event, value).
pub fn ev(actor: &'static str, what: &'static str, val: usize) {
    if actor != "am" {
        PROGRESS.with(|p| p.set(p.get() + 1));
    }
    TRACE.with(|t| t.borrow_mut().push((actor, what, val)));
}

/// User-thread progress so far in this execution.
pub fn progress() -> u64 {
    PROGRESS.with(|p| p.get())
}

fn trace_clear() {
    PROGRESS.with(|p| p.set(0));
    TRACE.with(|t| t.borrow_mut().clear());
}

/// The failing execution's events, one per line.
pub fn trace_dump() -> String {
    TRACE.with(|t| {
        t.borrow()
            .iter()
            .enumerate()
            .map(|(i, (a, w, v))| format!("  {i:3} {a:<6} {w} {v}\n"))
            .collect()
    })
}

/// Outcome of one check.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub name: String,
    pub bound: usize,
    pub iterations: u64,
    pub secs: f64,
    /// `None` if every execution passed, else the panic message of the first failing one.
    pub failure: Option<String>,
    pub trace: String,
}

/// Explores every execution of `f` with at most `bound` preemptions (`LOOM_MAX_PREEMPTIONS` semantics).
pub fn check<F>(name: &str, bound: usize, f: F) -> Outcome
where
    F: Fn() + Sync + Send + 'static,
{
    let iters = Arc::new(AtomicU64::new(0));
    let it2 = iters.clone();
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(bound);
    // spin-wait loops (yield_now) take many branches per execution; the real limit on them is our own hang check
    b.max_branches = std::env::var("LOOM_MAX_BRANCHES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100_000);
    let start = Instant::now();
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let res = catch_unwind(AssertUnwindSafe(|| {
        b.check(move || {
            it2.fetch_add(1, Ordering::Relaxed);
            trace_clear();
            f();
        })
    }));
    std::panic::set_hook(prev_hook);
    let secs = start.elapsed().as_secs_f64();
    let failure = res.err().map(|e| {
        e.downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "non-string panic".into())
    });
    let trace = if failure.is_some() {
        trace_dump()
    } else {
        String::new()
    };
    Outcome {
        name: name.to_string(),
        bound,
        iterations: iters.load(Ordering::Relaxed),
        secs,
        failure,
        trace,
    }
}

impl Outcome {
    pub fn print(&self) {
        println!(
            "RESULT {} bound={} iterations={} secs={:.2} outcome={}",
            self.name,
            self.bound,
            self.iterations,
            self.secs,
            if self.failure.is_none() {
                "PASS"
            } else {
                "COUNTEREXAMPLE"
            }
        );
        if let Some(f) = &self.failure {
            println!("  failure: {}", f.lines().next().unwrap_or(""));
            println!("  trace of the failing execution:\n{}", self.trace);
        }
    }
}
