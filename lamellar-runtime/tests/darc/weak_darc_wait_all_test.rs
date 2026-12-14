//! Regression check for DARC-WAIT1: `wait_all()` must return while a `WeakDarc` to a dropped Darc is still alive.
//!
//! The drop AM used to free the item and then wait for every local WeakDarc to be dropped before releasing the
//! header. That AM is counted by `wait_all`, so a WeakDarc held across `wait_all` hung it (at any thread count). Now
//! the strong side holds one implicit weak reference that the AM gives up once the item is freed, and whichever of
//! the AM or the last `WeakDarc::drop` takes the count to zero releases the header and the team reference, exactly
//! once. Checked here:
//! 1. a WeakDarc held across `wait_all`: `wait_all` returns, the item is dropped, and `upgrade` returns None;
//! 2. a WeakDarc moved to another thread and dropped there after `wait_all` (the thread does the release);
//! 3. several threads dropping their WeakDarcs while the drop AM runs (races the AM against the weak drops), repeated;
//! 4. the world then shuts down normally, which needs every team reference released exactly once.
//!
//! Run with e.g. `./weak_darc_wait_all_test -- --pes 1 --threads-per-pe 1` (also 2 and 4 threads, and 2 PEs).

use lamellar::darc::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

static DROPS: AtomicUsize = AtomicUsize::new(0);

struct Counted;
impl Drop for Counted {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();

    // 1. a weak held across wait_all
    let darc = Darc::new(&world, Counted)
        .block()
        .expect("PE in world team");
    let weak = Darc::downgrade(&darc);
    drop(darc);
    world.wait_all();
    assert_eq!(
        DROPS.load(Ordering::SeqCst),
        1,
        "item not dropped by wait_all"
    );
    assert!(
        weak.upgrade().is_none(),
        "upgrade after the item was dropped"
    );
    let weak2 = weak.clone();
    drop(weak);
    assert!(weak2.upgrade().is_none());
    drop(weak2); // releases the header here
    world.barrier();

    // 2. a weak moved to another thread, dropped there after wait_all
    let darc = Darc::new(&world, Counted)
        .block()
        .expect("PE in world team");
    let weak = Darc::downgrade(&darc);
    let go = Arc::new(Barrier::new(2));
    let go2 = go.clone();
    let t = std::thread::spawn(move || {
        go2.wait();
        assert!(
            weak.upgrade().is_none(),
            "upgrade on another thread after the item was dropped"
        );
        drop(weak);
    });
    drop(darc);
    world.wait_all();
    assert_eq!(DROPS.load(Ordering::SeqCst), 2);
    go.wait();
    t.join().expect("weak-dropping thread panicked");
    world.barrier();

    // 3. weak drops on several threads racing the drop AM
    let iters = 20;
    for i in 0..iters {
        let darc = Darc::new(&world, Counted)
            .block()
            .expect("PE in world team");
        let start = Arc::new(Barrier::new(5));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let weak = Darc::downgrade(&darc);
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    // may still upgrade (the Darc is not gone yet) or not; either way the result is dropped at once
                    drop(weak.upgrade());
                    drop(weak);
                })
            })
            .collect();
        start.wait();
        drop(darc);
        for t in threads {
            t.join().expect("racing thread panicked");
        }
        world.wait_all();
        assert_eq!(DROPS.load(Ordering::SeqCst), 3 + i, "iteration {i}");
        world.barrier();
    }

    // 4. world teardown (Drop for LamellarWorld) needs the team references released exactly once
    println!("PE {my_pe}: weak_darc_wait_all ok");
}
