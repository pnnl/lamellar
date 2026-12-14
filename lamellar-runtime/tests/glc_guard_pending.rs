//! BE-GLC1: the `GlobalLockArray` collective write guard panics on `Deref` and `DerefMut` while a collective issued
//! through it is running on this PE, and is unaffected otherwise. One PE on the shmem backend, no launcher:
//! `cargo test --test glc_guard_pending`.
//!
//! A collective is held "running" deterministically with the H-14 ticket order: `GlobalLockArray<u128>` collectives
//! take the Manual path on shmem (no native collectives for types without atomics) and draw their ticket when the
//! handle is created, so a spawned collective waits for an earlier, never-started handle until that one is dropped.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;

use lamellar::array::prelude::*;

fn world() -> &'static LamellarWorld {
    // Kept in a static so it is never dropped: a wedged collective would otherwise turn a failure into a hang.
    static WORLD: OnceLock<LamellarWorld> = OnceLock::new();
    WORLD.get_or_init(|| {
        // SAFETY: set before the world (and any runtime thread) exists; libtest's threads do not read it.
        unsafe { std::env::set_var("LAMELLAR_PANIC_ABORT", "0") };
        LamellarWorldBuilder::new()
            .with_lamellae(lamellar::Backend::Shmem)
            .build()
    })
}

fn panic_message(err: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = err.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = err.downcast_ref::<&str>() {
        s.to_string()
    } else {
        String::from("<non-string panic>")
    }
}

// Libtest runs tests on parallel threads, but each guard is collective over the whole world and one PE serialises
// them; one test function keeps the order explicit.
#[test]
fn be_glc1_guard_deref_while_collective_runs() {
    let world = world();
    let array = GlobalLockArray::<u128>::new(world, 4, Distribution::Block).block();
    let mut guard = array.collective_write_local_data().block();
    guard.iter_mut().for_each(|e| *e = 1);

    // Correct use is unaffected.
    // A created but not yet started handle does not count: the write lands before the collective reads.
    let h = guard.sum_all(0, 4);
    guard[0] = 2;
    assert_eq!(h.block(), vec![2u128, 1, 1, 1]);
    // After `block()` returns, the guard is usable again.
    assert_eq!(guard[0], 2);
    // `spawn()` and waiting for the task.
    let t = guard.max_all(0, 4).spawn();
    assert_eq!(t.block(), vec![2u128, 1, 1, 1]);
    guard[1] = 3;
    // `.await`.
    let r = world.block_on(guard.sum_all(0, 4));
    assert_eq!(r, vec![2u128, 3, 1, 1]);
    assert_eq!(&*guard, &[2u128, 3, 1, 1][..]);
    // A handle dropped without being started leaves nothing pending.
    drop(guard.prod_all(0, 4));
    guard[2] = 4;

    // Misuse panics. `blocker` holds an earlier ticket and is never started, so `running` waits for it.
    let blocker = guard.sum_all(0, 4);
    let running = guard.max_all(0, 4).spawn();

    let err = catch_unwind(AssertUnwindSafe(|| guard[0])).expect_err("Deref must panic");
    let msg = panic_message(err);
    assert!(msg.contains("deref"), "{msg}");
    assert!(
        msg.contains("`max_all`"),
        "message must name the collective: {msg}"
    );
    assert!(msg.contains("Finish it"), "{msg}");
    assert!(msg.contains("drop its handle"), "{msg}");

    let err = catch_unwind(AssertUnwindSafe(|| guard[0] = 9)).expect_err("DerefMut must panic");
    let msg = panic_message(err);
    assert!(msg.contains("deref_mut"), "{msg}");
    assert!(msg.contains("`max_all`"), "{msg}");

    // Releasing the earlier ticket lets the collective finish; the guard is usable again.
    drop(blocker);
    assert_eq!(running.block(), vec![2u128, 3, 4, 1]);
    assert_eq!(guard[0], 2);

    // Documented gap: a reference taken before the collective starts is not caught. Here the collective cannot run
    // yet (it waits for `blocker`'s ticket), so this read is race-free and only shows that it is not refused.
    let blocker = guard.sum_all(0, 4);
    let v: &[u128] = &guard;
    let running = guard.min_all(0, 4).spawn();
    assert_eq!(v[2], 4);
    drop(blocker);
    assert_eq!(running.block(), vec![2u128, 3, 4, 1]);
    guard[3] = 5;
    assert_eq!(&*guard, &[2u128, 3, 4, 5][..]);
}
