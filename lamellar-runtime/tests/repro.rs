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
use lamellar::memregion::LamellarBuffer;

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

/// The text of a caught panic, for the tests that check which check fired.
fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

/// ARR-6 (read, FIXED by H-12): the cyclic put and get paths never compared the transfer with the (sub-)array's
/// length; the block paths did. On a cyclic sub-array a transfer that ran past the end of the window reached the
/// parent's elements outside it: a get returned them and a put overwrote them. The get is reachable from safe code
/// through `ReadOnlyArray::get_buffer`. Both distributions must refuse the transfer. The block case passed before
/// the fix and is the control.
#[test]
fn arr6_sub_array_get_stays_inside_the_window() {
    let world = local_world();
    for dist in [Distribution::Block, Distribution::Cyclic] {
        let array: UnsafeArray<usize> = UnsafeArray::new(world, 20, dist).block();
        // SAFETY: the array was just created and this is the only handle and the only PE.
        unsafe {
            for (i, elem) in array.local_as_mut_slice().iter_mut().enumerate() {
                *elem = i;
            }
        }
        let read_only = array.into_read_only().block();
        // a window of 3 elements, asked for 10, through the safe read-only API
        let window = read_only.sub_array(5..8);
        let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            window.get_buffer(0, 10).block()
        }));
        match got {
            Err(payload) => {
                let msg = panic_text(payload);
                assert!(
                    msg.contains("out of bounds"),
                    "{dist:?}: get_buffer(0, 10) on a 3-element window panicked, but not with a bounds message: {msg:?}"
                );
            }
            Ok(data) => panic!(
                "{dist:?}: get_buffer(0, 10) on a 3-element window returned {} elements: {data:?}",
                data.len()
            ),
        }
    }
}

/// ARR-6, the put side: a put that runs past the end of a cyclic sub-array must be refused, and must leave the
/// parent's elements past the window untouched.
#[test]
fn arr6_sub_array_put_stays_inside_the_window() {
    let world = local_world();
    for dist in [Distribution::Block, Distribution::Cyclic] {
        let array: UnsafeArray<usize> = UnsafeArray::new(world, 20, dist).block();
        let window = array.sub_array(5..8);
        let put = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: one PE, no other handle is in use while the put runs.
            unsafe { window.put_buffer(0, vec![7usize; 10]).block() }
        }));
        // SAFETY: the put has finished (or never started); nothing else accesses the array.
        let local = unsafe { array.local_as_slice() }.to_vec();
        assert!(
            put.is_err(),
            "{dist:?}: put_buffer of 10 elements into a 3-element window was accepted; local data now {local:?}"
        );
        assert_eq!(
            local[8..15],
            [0usize; 7],
            "{dist:?}: elements past the window were overwritten"
        );
    }
}

/// ARR-12 (read, FIXED by H-12): zero-length transfers and zero-length arrays. The block put and get paths computed
/// `index + count - 1`, which underflows when `count` is 0, so an empty transfer panicked (in a release build with
/// an index of 2^64 - 1). A zero-length Block array panicked on `local_data()`, because the start of its local
/// window was looked up with `expect("array len should be greater than 0")`. An empty transfer at any index up to
/// the length now moves nothing, like an empty slice range; one starting past the length still panics.
#[test]
fn arr12_zero_length_transfers_and_arrays() {
    let world = local_world();
    for dist in [Distribution::Block, Distribution::Cyclic] {
        let array: UnsafeArray<usize> = UnsafeArray::new(world, 20, dist).block();
        for index in [0, 7, 20] {
            // SAFETY: one PE; empty transfers touch no element.
            unsafe {
                assert!(
                    array.get_buffer(index, 0).block().is_empty(),
                    "{dist:?}: get_buffer({index}, 0)"
                );
                array.put_buffer(index, Vec::<usize>::new()).block();
                array
                    .get_into_buffer(index, LamellarBuffer::from_vec(world, Vec::<usize>::new()))
                    .block();
            }
        }
        let past_the_end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: as above.
            unsafe { array.get_buffer(21, 0).block() }
        }));
        assert!(
            past_the_end.is_err(),
            "{dist:?}: an empty get starting past the end of a 20-element array was accepted"
        );

        let empty: ReadOnlyArray<usize> = ReadOnlyArray::new(world, 0, dist).block();
        assert_eq!(empty.len(), 0);
        assert!(
            empty.local_data().is_empty(),
            "{dist:?}: zero-length array has local data"
        );
        assert!(empty.get_buffer(0, 0).block().is_empty());
    }
}

/// CORE-1 (reproduced, FIXED by H-1): a `WeakDarc` taken before `into_localrw` could still be upgraded afterwards.
/// The conversion waits for the strong count to drop but not the weak count, so the upgraded `Darc<T>` pointed at an
/// item that had since been replaced by a `Box<Arc<RwLock<T>>>` - type confusion through safe code. Each conversion
/// now bumps the allocation's generation and `upgrade` returns `None` for a weak handle from an older one (more cases,
/// at 1 and 2 PEs: `tests/darc/weak_darc_generation_test.rs`).
#[test]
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

/// CORE-2 (reproduced, FIXED by H-2): `Darc<T>` has public serde impls that carry no type information, so bytes produced
/// from a `Darc<usize>` deserialize as a `Darc<[u64; 8]>` and the result reads 64 bytes from an 8-byte item.
/// The review notes the original reproducer then hangs at exit because the round trip skips the reference
/// counting; the deadline wrapper here turns that into a failure as well.
#[test]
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

/// DARC-REVIEW1 C2: a Darc handle that arrives after its Darc was freed on the receiving PE must be refused with a
/// clear error. The handle used to be resolved by translating the sender's address when the Darc's identity was no
/// longer registered, which panicked with "alloc should be valid" if nothing lived at that address any more and
/// silently returned whatever Darc did (here the newer one, allocated after the first was freed) otherwise. Bytes of a
/// dropped Darc stand in for such a late handle (the serde impls do no reference counting).
#[test]
fn darc_review1_c2_stale_darc_handle_is_rejected() {
    let finished = finishes_within(Duration::from_secs(30), || {
        let world = local_world();
        let old = Darc::new(world, 11usize).block().expect("Darc::new");
        let bytes =
            bincode::serde::encode_to_vec(&old, bincode::config::legacy()).expect("serialize");
        drop(old);
        world.wait_all(); // the drop AM has freed the first Darc
        // a same-sized Darc, which may well get the freed address
        let newer = Darc::new(world, 22usize).block().expect("Darc::new");
        let decoded = std::panic::catch_unwind(|| {
            let d: Result<(Darc<usize>, usize), _> =
                bincode::serde::decode_from_slice(&bytes, bincode::config::legacy());
            d.map(|(d, _)| {
                let v = *d;
                std::mem::forget(d); // whatever it resolved to, do not let a drop touch its counts
                v
            })
        });
        match decoded {
            Ok(Ok(v)) => panic!("a handle to a freed Darc resolved to a live Darc with item {v}"),
            Ok(Err(e)) => {
                panic!("a handle to a freed Darc was refused, but not as a stale handle: {e}")
            }
            Err(payload) => {
                let msg = panic_text(payload);
                assert!(
                    msg.contains("after that Darc was freed here"),
                    "a handle to a freed Darc panicked with an unclear message: {msg}"
                );
            }
        }
        assert_eq!(*newer, 22);
        drop(newer);
        world.wait_all();
    });
    assert!(
        finished,
        "the stale-handle check did not complete within 30 s"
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
