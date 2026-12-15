//! H-17: the runtime's panic hook chains to the hook that was installed before the world was built, so a program's
//! own hook still runs, and only once per panic (the runtime installs its hook once per process).
//!
//! Runs on the `Local` backend with one PE inside the test process (no launcher): `cargo test --test panic_hook_chain`.

use std::sync::atomic::{AtomicUsize, Ordering};

static USER_HOOK_CALLS: AtomicUsize = AtomicUsize::new(0);

#[test]
fn user_panic_hook_still_runs() {
    std::panic::set_hook(Box::new(|_| {
        USER_HOOK_CALLS.fetch_add(1, Ordering::SeqCst);
    }));
    // SAFETY: set before the world (and its threads) exist; the only other threads are libtest's, which do not read it.
    // Off, so a panic below does not end the test process (see LAMELLAR_PANIC_ABORT).
    unsafe { std::env::set_var("LAMELLAR_PANIC_ABORT", "0") };
    let world = lamellar::LamellarWorldBuilder::new()
        .with_lamellae(lamellar::Backend::Local)
        .build();
    assert_eq!(world.num_pes(), 1);

    let caught = std::panic::catch_unwind(|| panic!("H-17 test panic"));
    assert!(caught.is_err());
    assert_eq!(
        USER_HOOK_CALLS.load(Ordering::SeqCst),
        1,
        "the hook installed before the world was built must run once per panic"
    );

    // the world (whose hook just shut the runtime down) is never dropped: the process ends after the test
    std::mem::forget(world);
}
