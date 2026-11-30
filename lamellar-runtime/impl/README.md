lamellar-impl
=============

The procedural macros of [Lamellar](https://crates.io/crates/lamellar), an asynchronous tasking runtime for HPC systems written in Rust.

This crate is an implementation detail of `lamellar`. Its macros expand into code that refers to `lamellar`'s own items, so it only works together with the `lamellar` version it was released with, and it is not meant to be used directly. `lamellar` re-exports everything you need (`#[lamellar::AmData]`, `#[lamellar::am]`, `#[lamellar::local_am]` and the others).

- Use [`lamellar`](https://crates.io/crates/lamellar): documentation at <https://docs.rs/lamellar>, source and issues at <https://github.com/pnnl/lamellar>.
- The version of this crate is kept equal to the version of `lamellar`.
