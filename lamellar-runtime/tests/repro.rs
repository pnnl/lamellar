//! Reproducers for the findings of the 0.9.1 code review that were confirmed by running code.
//!
//! Each test encodes the behaviour the finding says is wrong and asserts the correct behaviour, so on the
//! reviewed code every one of them FAILS. They are committed with `#[ignore]` and the finding ID in the
//! reason; `cargo test --test repro -- --ignored` runs them, and the fix for a finding removes its `#[ignore]`
//! so the test then guards against regression.
//!
//! Every case runs on the `Local` backend with one PE inside the test process, as the review did (no
//! launcher, no `#[lamellar::main]`), so this binary needs no cluster:
//! `cargo test --test repro -- --ignored`.
//!
//! The two compile-time findings (ARR-1 and LCH-6) cannot be expressed as runtime assertions; they are
//! `trybuild` cases under `tests/repro/compile/`, driven by the last test in this file.
//!
//! Finding IDs refer to the evaluation's findings register (section 6).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use lamellar::array::prelude::*;
use lamellar::darc::prelude::*;

/// One-PE world on the Local backend. Each test builds its own so they are independent of each other and of
/// the environment the test binary was started in.
///
/// `LAMELLAR_PANIC_ABORT` is switched off first: the runtime's panic hook otherwise exits the whole process
/// with status 101 on the first failed assertion, so the test harness would report a crash instead of the
/// failure, and no later test in the binary would run. The variable is read when the world is built.
fn local_world() -> LamellarWorld {
    // SAFETY: the test binary is single-threaded at this point in every test that calls this (the only other
    // threads are the ones `finishes_within` spawns, which call this before spawning anything else).
    unsafe { std::env::set_var("LAMELLAR_PANIC_ABORT", "0") };
    LamellarWorldBuilder::new()
        .with_lamellae(lamellar::Backend::Local)
        .build()
}

/// Runs `f` on its own thread and reports whether it finished within `limit`. The thread cannot be killed, so
/// a livelocked reproducer leaves one spinning thread until the process exits; that is acceptable in a test
/// binary and is what turns a hang into an observable failure instead of a stuck test run.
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
    done.load(Ordering::SeqCst)
}

/// ARR-5 (reproduced): `sub_array` with an inverted range. In a debug build the subtraction `end - start`
/// panics; in the release profiles there are no overflow checks, so it wraps and the sub-array reports a length
/// of 2^64 - 5. A sub-array can never be longer than its parent.
#[test]
#[ignore = "ARR-5 / H-12: sub_array(10..5) wraps its length in release builds; fix is a checked range helper"]
fn arr5_inverted_sub_array_range_is_rejected() {
    let world = local_world();
    let array: UnsafeArray<usize> = UnsafeArray::new(&world, 20, Distribution::Block).block();
    let parent_len = array.len();
    // Either outcome is acceptable once H-12 lands: a panic with a clear message, or a zero-length sub-array.
    // What is not acceptable is a length larger than the parent's.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        array.sub_array(10..5).len()
    }));
    if let Ok(len) = result {
        assert!(
            len <= parent_len,
            "sub_array(10..5) on a {parent_len}-element array reports len {len}"
        );
    }
}

/// ARR-7 (reproduced): element-level `compare_exchange_epsilon` on a native atomic array retries
/// `compare_exchange(old, new)` against the caller's `old`, not the value it just observed. When the stored
/// value is within `eps` of `old` but not equal to it, the CAS fails every time and the loop never exits.
/// The batch path (`AtomicArray::compare_exchange_epsilon` over indices) was fixed; this path was not.
#[test]
#[ignore = "ARR-7 / H-13: element compare_exchange_epsilon livelocks when |stored - old| < eps and stored != old"]
fn arr7_element_compare_exchange_epsilon_terminates_when_within_epsilon() {
    let finished = finishes_within(Duration::from_secs(10), || {
        let world = local_world();
        let array: AtomicArray<i32> = AtomicArray::new(&world, 1, Distribution::Block).block();
        let local = array.local_data();
        local.at(0).store(103);
        // old = 100, stored = 103, eps = 10: within epsilon, so the swap must happen and return Ok(103).
        let result = local.at(0).compare_exchange_epsilon(100, 200, 10);
        assert_eq!(
            result,
            Ok(103),
            "the observed value must be returned on a successful epsilon swap"
        );
        assert_eq!(local.at(0).load(), 200);
    });
    assert!(
        finished,
        "compare_exchange_epsilon did not return within 10 s (livelock)"
    );
}

/// CORE-1 (reproduced): a `WeakDarc` taken before `into_localrw` can still be upgraded afterwards. The
/// conversion waits for the strong count to drop but not the weak count, so the upgraded `Darc<T>` points at an
/// item that has since been replaced by a `Box<Arc<RwLock<T>>>` - type confusion through safe code.
#[test]
#[ignore = "CORE-1 / H-1: WeakDarc upgrades after into_localrw, to an item of a different type"]
fn core1_weak_darc_does_not_upgrade_after_conversion() {
    let world = local_world();
    let darc = Darc::new(&world, 7usize).block().expect("Darc::new");
    let weak = Darc::downgrade(&darc);
    assert!(
        weak.upgrade().is_some(),
        "sanity: upgrade works before the conversion"
    );
    let _rw: LocalRwDarc<usize> = darc.into_localrw().block();
    // The item the weak handle pointed at no longer exists as a `usize`. The only sound answers are `None`
    // (invalidated) or a conversion that refused to proceed while a weak handle existed.
    assert!(
        weak.upgrade().is_none(),
        "a WeakDarc created before into_localrw upgraded afterwards"
    );
}

/// CORE-2 (reproduced): `Darc<T>` has public serde impls that carry no type information, so bytes produced
/// from a `Darc<usize>` deserialize as a `Darc<[u64; 8]>` and the result reads 64 bytes from an 8-byte item.
/// The review notes the original reproducer then hangs at exit because the round trip skips the reference
/// counting; the deadline wrapper here turns that into a failure as well.
#[test]
#[ignore = "CORE-2 / H-2: Darc serde round trip has no type check; Darc<usize> bytes decode as Darc<[u64; 8]>"]
fn core2_darc_deserialize_as_different_type_is_rejected() {
    let finished = finishes_within(Duration::from_secs(20), || {
        let world = local_world();
        let darc = Darc::new(&world, 7usize).block().expect("Darc::new");
        let bytes =
            bincode::serde::encode_to_vec(&darc, bincode::config::legacy()).expect("serialize");
        let decoded: Result<(Darc<[u64; 8]>, usize), _> =
            bincode::serde::decode_from_slice(&bytes, bincode::config::legacy());
        assert!(
            decoded.is_err(),
            "a Darc<usize> deserialized as Darc<[u64; 8]>; the item is 8 bytes, the reader will read 64"
        );
        drop(darc);
        world.barrier();
    });
    assert!(
        finished,
        "the round trip did not complete within 20 s (the review notes a hang at exit)"
    );
}

/// ARR-1 (reproduced) and LCH-6 (reproduced) are properties of what compiles, so they are trybuild cases.
///
/// - `compile/arr1_static_iterator_item.rs` stashes a `&'static T` iterator item past the array's drop. Today
///   it COMPILES (that is the finding); it is registered as `pass` so the case is tracked, with the expectation
///   that H-3 turns it into a `compile_fail` case.
/// - `compile/lch6_result_main.rs` is `#[lamellar::main] fn main() -> Result<..>`. Today it does NOT compile;
///   it is registered as `compile_fail`, and H-20 flips it to `pass`.
///
/// trybuild builds each case as its own crate against this workspace, so the test takes a minute or two on a
/// cold cache. The LCH-6 case needs the `enable-lamellar-main` feature (on by default).
#[test]
#[ignore = "ARR-1 / H-3 and LCH-6 / H-20: compile-time findings; slow (builds two crates)"]
fn compile_time_findings() {
    let t = trybuild::TestCases::new();
    t.pass("tests/repro/compile/arr1_static_iterator_item.rs");
    t.compile_fail("tests/repro/compile/lch6_result_main.rs");
}
