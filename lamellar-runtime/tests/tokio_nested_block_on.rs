//! `block_on` on the tokio executor from a thread that is driving async tasks panics with a Lamellar message that says
//! what to do instead (tokio's own message did not), and `block_on` where tokio allows it still works.
//!
//! Needs the `tokio-executor` feature; one PE on the `Local` backend inside the test process:
//! `cargo test --features tokio-executor --test tokio_nested_block_on`.
#![cfg(feature = "tokio-executor")]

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

    // refused: inside another runtime's block_on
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

    // the world's panic hook shut the runtime down; the process ends after the test
    std::mem::forget(world);
    std::mem::forget(user_rt);
}
