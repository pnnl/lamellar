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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use lamellar::array::prelude::*;
use lamellar::darc::prelude::*;

/// The one-PE Local world shared by every runtime test in this binary. A process may build only one
/// `LamellarWorld` (`LamellarWorldBuilder::build` asserts on a second), so the first test to need it builds it
/// and the rest reuse the same instance; the world lives until the process exits.
///
/// `LAMELLAR_PANIC_ABORT` is switched off before the build: the runtime's panic hook otherwise exits the whole
/// process with status 101 on the first failed assertion, so the harness would report a crash instead of the
/// failure and no later test would run. The variable is read when the world is built.
fn local_world() -> &'static LamellarWorld {
    static WORLD: OnceLock<LamellarWorld> = OnceLock::new();
    WORLD.get_or_init(|| {
        // SAFETY: `get_or_init` runs this closure once, before any test has started runtime threads; the
        // only other threads alive are libtest's, which do not read this variable.
        unsafe { std::env::set_var("LAMELLAR_PANIC_ABORT", "0") };
        LamellarWorldBuilder::new()
            .with_lamellae(lamellar::Backend::Local)
            .build()
    })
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

/// ARR-5 (reproduced, FIXED by H-12): `sub_array` with an inverted range used to compute `end - start`
/// unchecked. In a debug build the subtraction panicked; in the release profiles there are no overflow checks,
/// so it wrapped and the sub-array reported a length of 2^64 - 5. Every sub-array / sub-region constructor now
/// resolves its range through one checked helper (`utils::range_to_start_len`), which panics with a clear
/// message on an inverted range in every profile. This test guards it.
#[test]
fn arr5_inverted_sub_array_range_is_rejected() {
    let world = local_world();
    let array: UnsafeArray<usize> = UnsafeArray::new(world, 20, Distribution::Block).block();
    let parent_len = array.len();
    // The accepted outcome is a panic with a clear message; a zero-length sub-array would also be sound. What
    // is not acceptable is a length larger than the parent's.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        array.sub_array(10..5).len()
    }));
    match result {
        Err(payload) => {
            let msg = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            assert!(
                msg.contains("inverted"),
                "sub_array(10..5) panicked, but not with the range-check message: {msg:?}"
            );
        }
        Ok(len) => assert!(
            len <= parent_len,
            "sub_array(10..5) on a {parent_len}-element array reports len {len}"
        ),
    }
}

/// ARR-7 (reproduced, FIXED by H-13): element-level `compare_exchange_epsilon` on a native atomic array used
/// to retry `compare_exchange(old, new)` against the caller's `old`, not the value it had just observed. When
/// the stored value was within `eps` of `old` but not equal to it, the CAS failed every time and the loop never
/// exited. The batch path had been fixed; this path had not. All paths now share one helper
/// (`native_atomic::operations::compare_exchange_epsilon`); this test guards it.
#[test]
fn arr7_element_compare_exchange_epsilon_terminates_when_within_epsilon() {
    let finished = finishes_within(Duration::from_secs(10), || {
        let world = local_world();
        let array: AtomicArray<i32> = AtomicArray::new(world, 1, Distribution::Block).block();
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

/// ARR-10 (fixed with H-13) and the `eps = 0` contract: the native (`i8`, lock-free) and generic (`f32`, locked)
/// element paths must agree. The distance is an unsigned magnitude, so -100 vs 100 on `i8` is far, not "-56";
/// and `|stored - current| < eps` is strict, so `eps = 0` never swaps, not even on an exact match.
#[test]
fn arr10_native_and_generic_epsilon_semantics_agree() {
    let world = local_world();

    let native: AtomicArray<i8> = AtomicArray::new(world, 1, Distribution::Block).block();
    assert!(matches!(native, AtomicArray::NativeAtomicArray(_)));
    let n = native.local_data();
    n.at(0).store(-100);
    assert_eq!(
        n.at(0).compare_exchange_epsilon(100, 0, 1),
        Err(-100),
        "signed distance wrapped"
    );
    assert_eq!(n.at(0).load(), -100);
    assert_eq!(
        n.at(0).compare_exchange_epsilon(-100, 0, 0),
        Err(-100),
        "eps = 0 swapped"
    );
    assert_eq!(n.at(0).compare_exchange_epsilon(-98, 0, 3), Ok(-100));
    assert_eq!(n.at(0).load(), 0);

    let generic: AtomicArray<f32> = AtomicArray::new(world, 1, Distribution::Block).block();
    assert!(matches!(generic, AtomicArray::GenericAtomicArray(_)));
    let g = generic.local_data();
    g.at(0).store(-100.0);
    assert_eq!(
        g.at(0).compare_exchange_epsilon(100.0, 0.0, 1.0),
        Err(-100.0)
    );
    assert_eq!(
        g.at(0).compare_exchange_epsilon(-100.0, 0.0, 0.0),
        Err(-100.0),
        "eps = 0 swapped"
    );
    assert_eq!(
        g.at(0).compare_exchange_epsilon(-98.0, 0.0, 3.0),
        Ok(-100.0)
    );
    assert_eq!(g.at(0).load(), 0.0);
}
/// ARR-11 (fixed by H-18): a `GenericAtomicArray` made from a sub-array sized its per-element lock table from
/// the sub-array's local length, but `lock_index` maps a local index to its offset in the PE's *full*
/// allocation. A sub-array that starts part-way into the allocation then indexed past the end of the table
/// on its first element access. `f32` is not a native atomic type, so the conversion yields the generic
/// (locked) variant.
#[test]
fn arr11_generic_atomic_sub_array_lock_table_covers_the_allocation() {
    let world = local_world();
    let array: UnsafeArray<f32> = UnsafeArray::new(world, 20, Distribution::Block).block();
    // A window that begins at local index 5 of a 20-element allocation; its first element is lock slot 5.
    let sub = array.sub_array(5..8);
    // `into_atomic` waits until the sub-array is the only handle to the data, so the parent must go first.
    drop(array);
    let atomic = sub.into_atomic().block();
    assert!(matches!(atomic, AtomicArray::GenericAtomicArray(_)));
    let local = atomic.local_data();
    assert_eq!(local.len(), 3);
    for i in 0..3 {
        local.at(i).store(i as f32 + 0.5);
    }
    assert_eq!(local.at(2).load(), 2.5);
    assert_eq!(local.at(0).fetch_add(1.0), 0.5);
    assert_eq!(local.at(0).load(), 1.5);
}

/// CORE-1 (reproduced): a `WeakDarc` taken before `into_localrw` can still be upgraded afterwards. The
/// conversion waits for the strong count to drop but not the weak count, so the upgraded `Darc<T>` points at an
/// item that has since been replaced by a `Box<Arc<RwLock<T>>>` - type confusion through safe code.
#[test]
#[ignore = "CORE-1 / H-1: WeakDarc upgrades after into_localrw, to an item of a different type"]
fn core1_weak_darc_does_not_upgrade_after_conversion() {
    let world = local_world();
    let darc = Darc::new(world, 7usize).block().expect("Darc::new");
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
        let darc = Darc::new(world, 7usize).block().expect("Darc::new");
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

/// ARR-1 (reproduced) and LCH-6 (reproduced, FIXED by H-20) are properties of what compiles, so they are
/// trybuild cases.
///
/// - `compile/arr1_static_iterator_item.rs` stashes a `&'static T` iterator item past the array's drop. Today
///   it COMPILES (that is the finding); it is registered as `pass` so the case is tracked, with the expectation
///   that H-3 turns it into a `compile_fail` case.
/// - `compile/lch6_result_main.rs` is `#[lamellar::main] fn main() -> Result<..>`. It used to fail with two
///   E0308 errors because the generated timing block discarded the body's value; it now compiles, so it is a
///   `pass` case and guards H-20.
///
/// trybuild builds each case as its own crate against this workspace, so the test takes a minute or two on a
/// cold cache. The LCH-6 case needs the `enable-lamellar-main` feature (on by default).
#[test]
#[ignore = "ARR-1 / H-3: compile-time finding; slow (builds two crates)"]
fn compile_time_findings() {
    let t = trybuild::TestCases::new();
    t.pass("tests/repro/compile/arr1_static_iterator_item.rs");
    t.pass("tests/repro/compile/lch6_result_main.rs");
}
