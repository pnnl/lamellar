//! loom model checks of the per-PE concurrent code of Lamellar's Darc (VERIFY-DARC1, phase 3).
//!
//! The runtime is not instrumented: each module is an extraction of the runtime code at hardening-0.9 77320f1e
//! with std atomics, locks and cells replaced by loom's. MAPPING.md links every item to its runtime file and line.

// The extraction keeps the runtime's code shape (nested ifs, indexed loops over the PE slices).
#![allow(clippy::collapsible_if, clippy::needless_range_loop)]
// loom runs every modelled thread on one OS thread, so the model's shared state need not be `Sync`.
#![allow(clippy::arc_with_non_send_sync)]

pub mod block_on;
pub mod checks;
pub mod darc;
pub mod darc_scenarios;
pub mod harness;
pub mod lock;
pub mod sc;
