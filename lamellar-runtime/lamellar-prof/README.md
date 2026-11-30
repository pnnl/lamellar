lamellar-prof
=============

Profiling support for [Lamellar](https://crates.io/crates/lamellar), an asynchronous tasking runtime for HPC systems written in Rust.

This crate is an implementation detail of `lamellar`: it provides the attribute macro that `lamellar` uses to instrument its own functions when the `enable-prof` feature is on, and it does nothing otherwise. It is not meant to be used directly.

- Use [`lamellar`](https://crates.io/crates/lamellar): documentation at <https://docs.rs/lamellar>, source and issues at <https://github.com/pnnl/lamellar>.
