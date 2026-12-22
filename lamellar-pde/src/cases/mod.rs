//! Verified cases: each a pure specification (`Spec`, printable, seeded where it has random inputs), its exact
//! reference, and the checks of its report.
//!
//! - [`tdse_harmonic`]: case 1, the time-dependent Schrödinger equation in a harmonic trap (a coherent state).
//! - [`wave_box`]: case 4 (smoke), the wave equation from a standing wave, leapfrog and Newmark.

pub mod tdse_harmonic;
pub mod wave_box;
