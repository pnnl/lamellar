//! Verified cases: each a pure specification (`Spec`, printable, seeded where it has random inputs), its exact
//! reference, and the checks of its report.
//!
//! - [`tdse_harmonic`]: case 1, the time-dependent Schrödinger equation in a harmonic trap (a coherent state).
//! - [`monge_ampere`]: case 2, the 2-D Monge-Ampère equation with exact solutions (9-point and wide stencil).
//! - [`wave_box`]: case 4 (smoke), the wave equation from a standing wave, leapfrog and Newmark.
//! - [`painleve1`]: Painlevé I test cases for Newton-Krylov, globalization and continuation (the seeded pole
//!   trajectory, the tritronquée BVP), against mpmath references.

pub mod monge_ampere;
pub mod painleve1;
pub mod tdse_harmonic;
pub mod wave_box;
