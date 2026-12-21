//! Test-only phase marks for the memory and time breakdown of the D&C BM bench (`BM_TRACE=1`). Compiled out of
//! non-test builds: [`mark`] is reached only through the `trace_mark!` macro, which expands to nothing there.

use std::sync::Mutex;

/// The bench's hook: called with the size of the phase's largest object (bytes) and a label.
pub(crate) static HOOK: Mutex<Option<fn(usize, &str)>> = Mutex::new(None);

pub(crate) fn mark(bytes: usize, label: impl FnOnce() -> String) {
    let h = *HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = h {
        h(bytes, &label());
    }
}
