//! Verified cases: each a pure specification (`Spec`, printable, seeded where it has random inputs), its exact
//! reference, and the checks of its report.
//!
//! - [`tdse_harmonic`]: case 1, the time-dependent Schrödinger equation in a harmonic trap (a coherent state).
//! - [`monge_ampere`]: case 2, the 2-D Monge-Ampère equation with exact solutions (9-point and wide stencil).
//! - [`wave_box`]: case 4 (smoke), the wave equation from a standing wave, leapfrog and Newmark.

pub mod monge_ampere;
pub mod tdse_harmonic;
pub mod wave_box;
