//! Test-only phase marks for the memory and time breakdown of the D&C BM bench (`BM_TRACE=1`). Compiled out of
//! non-test builds: [`mark`] is reached only through the `trace_mark!` macro, which expands to nothing there.

use std::sync::Mutex;

/// The bench's hook: called with the size of the phase's largest object (bytes) and a label.
pub(crate) type Hook = fn(usize, &str);
/// The installed hook, if any.
pub(crate) static HOOK: Mutex<Option<Hook>> = Mutex::new(None);

pub(crate) fn mark(bytes: usize, label: impl FnOnce() -> String) {
    let h = *HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = h {
        h(bytes, &label());
    }
}

/// Wall time (root thread) by phase, in nanoseconds: see [`PHASES`].
pub(crate) static TIMES: [std::sync::atomic::AtomicU64; 8] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// Phase names of [`TIMES`].
pub(crate) const PHASES: [&str; 8] = [
    "leaf", "school", "kara", "ntt_fwdA", "ntt_fwdB", "ntt_pw", "ntt_inv", "ntt_crt",
];

pub(crate) fn add_time(phase: usize, t0: std::time::Instant) {
    TIMES[phase].fetch_add(
        t0.elapsed().as_nanos() as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// The phase times so far (seconds), and reset.
pub(crate) fn take_times() -> String {
    let mut s = String::new();
    for (k, t) in TIMES.iter().enumerate() {
        let v = t.swap(0, std::sync::atomic::Ordering::Relaxed);
        s += &format!(" {}={:.2}", PHASES[k], v as f64 / 1e9);
    }
    s
}
