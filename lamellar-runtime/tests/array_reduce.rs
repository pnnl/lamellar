//! Every builtin reduction on every array type, on one PE (the `Local` backend), against values computed from the fill
//! formula; see `tests/array/reduce/reduce_cases.rs`. The same cases run on several PEs and on a sub-team as the
//! `array_reduce_test` example. A world can only be built once per process, so everything runs in one test.
#![allow(unused_unsafe)] // the same macro calls the `unsafe fn` reductions of UnsafeArray and the safe ones of the others

use lamellar::{Backend, LamellarWorldBuilder};

include!("array/reduce/reduce_cases.rs");

#[test]
fn reductions_match_a_sequential_fold_on_every_array_type() {
    let world = LamellarWorldBuilder::new()
        .with_lamellae(Backend::Local)
        .build();
    let (out, cases) = reduce_cases(&world.team(), "world");
    assert!(cases > 0);
    assert!(
        out.is_empty(),
        "{} wrong results:\n{}",
        out.len(),
        out.join("\n")
    );
}
