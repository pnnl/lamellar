//! `block_on` on the tokio executor where tokio allows it (inside `block_in_place`, on the main thread) still works, and
//! in debug builds `block_on` from a thread that is driving async tasks panics with a Lamellar message that says what to
//! do instead (tokio's own message did not; release builds keep tokio's panic, so that part is debug-only).
//!
//! Needs the `tokio-executor` feature; one PE on the `Local` backend inside the test process:
//! `cargo test --features tokio-executor --test tokio_nested_block_on`.
#![cfg(feature = "tokio-executor")]
// the tokio executor is deprecated (0.9.2); this test keeps it working until it is removed
#![allow(deprecated)]

use lamellar::ActiveMessaging;

#[test]
fn nested_block_on_panics_with_a_clear_message() {
    // SAFETY: set before the world (and its threads) exist; the only other threads are libtest's, which do not read it.
    // Off, so the expected panic below does not end the test process (see LAMELLAR_PANIC_ABORT).
    unsafe { std::env::set_var("LAMELLAR_PANIC_ABORT", "0") };
    let world = lamellar::LamellarWorldBuilder::new()
        .with_lamellae(lamellar::Backend::Local)
        .with_executor(lamellar::ExecutorType::Tokio)
        .build();

    // allowed: a tokio worker inside block_in_place, and the main thread
    let inner = world.clone();
    let v = world
        .spawn(async move { tokio::task::block_in_place(|| inner.block_on(async { 7 })) })
        .block();
    assert_eq!(v, 7);
    assert_eq!(world.block_on(async { 8 }), 8);

    // allowed: a program's own spawn_blocking thread on the runtime's pool
    let inner = world.clone();
    let v = world
        .spawn(async move {
            tokio::task::spawn_blocking(move || inner.block_on(async { 10 }))
                .await
                .expect("spawn_blocking")
        })
        .block();
    assert_eq!(v, 10);

    // refused (debug builds): inside another runtime's block_on
    #[cfg(debug_assertions)]
    nested_in_user_runtime(&world);

    // the world's panic hook shut the runtime down; the process ends after the test
    std::mem::forget(world);
}

#[cfg(debug_assertions)]
fn nested_in_user_runtime(world: &lamellar::LamellarWorld) {
    let user_rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("current-thread runtime");
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        user_rt.block_on(async { world.block_on(async { 9 }) })
    }));
    let payload = caught.expect_err("nested block_on must panic");
    let msg = payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default();
    assert!(
        msg.contains("[LAMELLAR ERROR] block_on") && msg.contains(".await"),
        "unexpected panic message: {msg:?}"
    );

    std::mem::forget(user_rt);
}
