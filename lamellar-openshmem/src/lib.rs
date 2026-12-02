//! OpenSHMEM 1.4 C API on top of Lamellar.
//!
//! Everything goes through Lamellar's public memory-region API: the symmetric heap is a `SharedMemoryRegion`, the
//! program's `.data`/`.bss` is registered with `try_register_external_shared_mem_region`, and RMA to/from arbitrary
//! user pointers uses the region's pointer put/get (see `sym.rs`).

// Almost every function here is an `unsafe extern "C"` entry point that works on raw pointers throughout. Edition 2024
// would want an `unsafe {}` block around each whole body, which says nothing the signature does not.
#![allow(unsafe_op_in_unsafe_fn)]

mod amo;
mod coll;
mod heap;
mod rma;
mod state;
mod sym;
mod sync;

pub use amo::*;
pub use coll::*;
pub use heap::*;
pub use rma::*;
pub use state::*;
pub use sync::*;
