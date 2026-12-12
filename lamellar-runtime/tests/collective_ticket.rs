//! H-14 (ARR-8): a put/get ("Manual") collective draws its ticket when its handle is created. A handle dropped
//! before it was ever polled used to keep that ticket forever, so every later collective on the same array
//! waited for it. One PE on the shmem backend, no launcher: `cargo test --test collective_ticket`.
//!
//! `u128` has no native atomic, so `AtomicArray<u128>` is a `GenericAtomicArray` and its collectives take the
//! Manual path (the shmem backend has no native collectives for types without atomics).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use lamellar::array::prelude::*;

// Runs `f` on its own thread and reports whether it finished within `limit` (a hang becomes a failure).
fn finishes_within<F: FnOnce() + Send + 'static>(limit: Duration, f: F) -> bool {
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    std::thread::spawn(move || {
        f();
        flag.store(true, Ordering::SeqCst);
    });
    let start = std::time::Instant::now();
    while start.elapsed() < limit {
        if done.load(Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn h14_unpolled_collective_handle_does_not_wedge_later_collectives() {
    // Kept in a static so it is never dropped: on a failure the wedged collective would block the world's drop and
    // turn the failure into a hang.
    static WORLD: OnceLock<LamellarWorld> = OnceLock::new();
    let world = WORLD.get_or_init(|| {
        // SAFETY: set before the world (and any runtime thread) exists; libtest's threads do not read it.
        unsafe { std::env::set_var("LAMELLAR_PANIC_ABORT", "0") };
        LamellarWorldBuilder::new()
            .with_lamellae(lamellar::Backend::Shmem)
            .build()
    });
    let array = AtomicArray::<u128>::new(world, 4, Distribution::Block).block();
    let AtomicArray::GenericAtomicArray(generic) = array.clone() else {
        panic!("AtomicArray<u128> is expected to be a GenericAtomicArray");
    };
    array.dist_iter().for_each(|e| e.store(1)).block();

    // SAFETY: one PE, no other access to the array while the collectives run.
    let dropped = unsafe { generic.sum_all(0, 4) };
    drop(dropped);

    let ok = finishes_within(Duration::from_secs(60), move || {
        // SAFETY: as above.
        let sum = unsafe { generic.sum_all(0, 4) }.block();
        assert_eq!(sum, vec![1u128; 4]);
    });
    assert!(
        ok,
        "a collective after a dropped, never-polled one did not finish (H-14)"
    );
}
