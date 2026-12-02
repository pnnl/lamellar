//! Compiler wrappers, launcher and installer for the Lamellar OpenSHMEM library.
//!
//! * [`cc`]: `shmemcc` / `oshcc` (C) and `shmemcxx` / `oshcxx` (C++): run the system compiler with the include and
//!   library flags for libshmem.
//! * [`launch`]: `oshrun` / `shmemrun`: start N PEs of a program locally, under Slurm, or through PRRTE.
//! * [`install`]: `lamellar-openshmem-install`: build and install libshmem itself (through cargo-c) next to the wrappers.

pub mod cc;
pub mod install;
pub mod launch;
