//! Regression check for H-1 (CORE-1): a `WeakDarc` must not upgrade to an item that a collective conversion
//! (`into_localrw`, `into_globalrw`, `into_darc`) has since replaced with a value of a different type. Each conversion
//! bumps a per-PE generation of the Darc's allocation; a `WeakDarc` records the generation at `downgrade`, and
//! `upgrade` returns `None` once it no longer matches. Checked here, on every PE:
//! 1. a weak taken before `Darc::into_localrw` and before `Darc::into_globalrw` does not upgrade afterwards, nor does
//!    a clone of it made after the conversion;
//! 2. round trips (`Darc -> LocalRw -> Darc`, `Darc -> GlobalRw -> LocalRw -> Darc`, `Darc -> GlobalRw -> Darc`): the
//!    old weak stays dead, a weak downgraded from the returned Darc upgrades (and so do its clones), and the value
//!    survives;
//! 3. a weak downgraded from a clone while the conversion is already waiting for that clone does not upgrade after;
//! 4. threads upgrading a pre-conversion weak in a loop while the conversion runs: every successful upgrade sees
//!    the original `usize` value, and none succeeds afterwards (repeated).
//!
//! Run with e.g. `./weak_darc_generation_test -- --pes 2 --threads-per-pe 2`.

use lamellar::darc::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let val = 1000 + my_pe;

    // 1. weak from before each conversion; a clone of a stale weak is stale too
    let darc = Darc::new(&world, val).block().expect("PE in world team");
    let weak = Darc::downgrade(&darc);
    assert_eq!(
        weak.upgrade().map(|d| *d),
        Some(val),
        "upgrade before into_localrw"
    );
    let lrw = darc.into_localrw().block();
    assert!(
        weak.upgrade().is_none(),
        "weak from before into_localrw upgraded"
    );
    assert!(
        weak.clone().upgrade().is_none(),
        "clone of a stale weak upgraded"
    );
    assert_eq!(*lrw.read().block(), val);
    drop(lrw);
    drop(weak);

    let darc = Darc::new(&world, val).block().expect("PE in world team");
    let weak = Darc::downgrade(&darc);
    let grw = darc.into_globalrw().block();
    assert!(
        weak.upgrade().is_none(),
        "weak from before into_globalrw upgraded"
    );
    // the value is checked through `into_darc` alone: at one thread per PE, `into_darc` right after a lock guard's
    // drop hangs (GRWD-T1, a separate bug). (The lock-AM crash right after `into_globalrw`, GRWD-DROP1, is fixed and
    // has its own test, globalrw_conversion_lock_test.rs.)
    assert_eq!(*grw.into_darc().block(), val);
    let weak2 = weak.clone();
    drop(weak);
    assert!(weak2.upgrade().is_none());
    drop(weak2);
    world.barrier();

    println!("PE {my_pe}: part 1 ok");

    // 2. round trips
    let darc = Darc::new(&world, val).block().expect("PE in world team");
    let old = Darc::downgrade(&darc);
    let back = darc.into_localrw().block().into_darc().block();
    assert_eq!(*back, val);
    assert!(
        old.upgrade().is_none(),
        "weak survived Darc -> LocalRw -> Darc"
    );
    let new = Darc::downgrade(&back);
    let new_clone = new.clone();
    assert_eq!(
        new.upgrade().map(|d| *d),
        Some(val),
        "weak taken after the round trip"
    );
    assert_eq!(
        new_clone.upgrade().map(|d| *d),
        Some(val),
        "clone of a fresh weak"
    );
    let back = back
        .into_globalrw()
        .block()
        .into_localrw()
        .block()
        .into_darc()
        .block();
    assert_eq!(*back, val);
    assert!(
        new.upgrade().is_none(),
        "weak survived Darc -> GlobalRw -> LocalRw -> Darc"
    );
    assert!(new_clone.upgrade().is_none());
    let newer = Darc::downgrade(&back);
    let back = back.into_globalrw().block().into_darc().block();
    assert!(
        newer.upgrade().is_none(),
        "weak survived Darc -> GlobalRw -> Darc"
    );
    let newest = Darc::downgrade(&back);
    assert_eq!(newest.upgrade().map(|d| *d), Some(val));
    drop((old, new, new_clone, newer, back));
    world.wait_all(); // the drop AM frees the item
    assert!(
        newest.upgrade().is_none(),
        "upgrade after the last Darc was dropped"
    );
    drop(newest);
    world.barrier();

    println!("PE {my_pe}: part 2 ok");

    // 3. downgrade while the conversion is waiting for the clone being downgraded
    let darc = Darc::new(&world, val).block().expect("PE in world team");
    let held = darc.clone();
    let task = darc.into_localrw().spawn();
    std::thread::sleep(Duration::from_millis(200)); // let the conversion start waiting for `held`
    let during = Darc::downgrade(&held);
    drop(held);
    let lrw = task.block();
    assert!(
        during.upgrade().is_none(),
        "weak taken during into_localrw upgraded"
    );
    assert_eq!(*lrw.read().block(), val);
    drop((lrw, during));
    world.barrier();

    println!("PE {my_pe}: part 3 ok");

    // 4. upgrades on other threads racing the conversion
    let iters = 20;
    let total_ok = Arc::new(AtomicUsize::new(0));
    for i in 0..iters {
        let darc = Darc::new(&world, val).block().expect("PE in world team");
        let weak = Darc::downgrade(&darc);
        let done = Arc::new(AtomicBool::new(false));
        let start = Arc::new(Barrier::new(5));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let weak = weak.clone();
                let done = done.clone();
                let start = start.clone();
                let total_ok = total_ok.clone();
                std::thread::spawn(move || {
                    start.wait();
                    while !done.load(Ordering::SeqCst) {
                        if let Some(d) = weak.upgrade() {
                            assert_eq!(
                                *d, val,
                                "an upgrade racing the conversion read a wrong value"
                            );
                            total_ok.fetch_add(1, Ordering::Relaxed);
                        }
                        std::thread::yield_now();
                    }
                    // the conversion has returned on this PE
                    assert!(
                        weak.upgrade().is_none(),
                        "upgrade after the conversion returned"
                    );
                })
            })
            .collect();
        start.wait();
        let converted = if i % 2 == 0 {
            let lrw = darc.into_localrw().block();
            let v = *lrw.read().block();
            done.store(true, Ordering::SeqCst);
            v
        } else {
            let grw = darc.into_globalrw().block();
            let v = *grw.into_darc().block(); // not `grw.read()`, see part 1
            done.store(true, Ordering::SeqCst);
            v
        };
        for t in threads {
            t.join().expect("racing thread panicked");
        }
        assert_eq!(converted, val, "iteration {i}");
        assert!(weak.upgrade().is_none(), "iteration {i}");
        world.wait_all();
        world.barrier();
    }
    println!(
        "PE {my_pe}: racing upgrades that succeeded before the conversion: {}",
        total_ok.load(Ordering::Relaxed)
    );

    println!("PE {my_pe}: weak_darc_generation ok");
}
