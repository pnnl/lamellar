//! The library target of the lamellar-pde harness. It holds no code: it compiles the Rust code blocks of the crate
//! README as doctests, in a package that has the `lamellar` feature and a Lamellar launcher.

/// The Rust code blocks of the crate README, compiled (and the serial ones run) as doctests.
#[cfg(doctest)]
#[doc = include_str!("../../README.md")]
pub struct ReadmeDoctests;
