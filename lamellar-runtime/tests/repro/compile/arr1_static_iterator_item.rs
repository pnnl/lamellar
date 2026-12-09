//! ARR-1 (reproduced). Iterator items are `&'static T`, so safe code can keep one past the array's drop and
//! read through it. This file is expected to COMPILE on the reviewed code: that is the finding. When H-3 ties
//! item lifetimes to the iterator (or makes items own an array clone), this must become a `compile_fail`
//! case in `tests/repro.rs`.
//!
//! Runs on the Local backend with one PE; it is only ever built, not run, by the trybuild harness.

use std::sync::Mutex;

use lamellar::array::prelude::*;

static STASHED: Mutex<Vec<&'static usize>> = Mutex::new(Vec::new());

fn main() {
    let world = LamellarWorldBuilder::new()
        .with_lamellae(lamellar::Backend::Local)
        .build();
    let array: ReadOnlyArray<usize> = ReadOnlyArray::new(&world, 8, Distribution::Block).block();
    // `x` is `&'static usize`; nothing stops it being stored somewhere that outlives `array`.
    array
        .local_iter()
        .for_each(|x| STASHED.lock().unwrap().push(x))
        .block();
    drop(array);
    // Reads through a reference into freed (or reused) array memory.
    let first = STASHED.lock().unwrap()[0];
    println!("{}", *first);
}
