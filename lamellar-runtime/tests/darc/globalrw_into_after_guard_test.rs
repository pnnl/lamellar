//! Regression check for GRWD-T1: a `GlobalRwDarc` conversion (`into_darc`, `into_localrw`) started right after a
//! read, write or collective write guard was dropped must finish, at any number of threads per PE (including 1).
//!
//! Dropping a guard sends an unlock active message to the lock-owner PE (team rank 0), and the conversion waits
//! until that PE's lock is free. Before the fix this hung at one thread per PE (at one PE with no `wait_all`
//! between the drop and the conversion, at two or more PEs even with one).
//!
//! Each round, on every PE: take a lock, drop it, then convert at once (with and without a `wait_all` first), check
//! the value, convert back with `into_globalrw`. `GRWD_ITERS` sets the number of rounds (default 10).
//!
//! Run with e.g. `./globalrw_into_after_guard_test -- --pes 2 --threads-per-pe 1`.

use lamellar::darc::prelude::*;

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let val = 1000 + my_pe;
    let iters: usize = std::env::var("GRWD_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);

    for i in 0..iters {
        let grw = GlobalRwDarc::new(&world, val)
            .block()
            .expect("PE in world team");

        // read guard dropped, then into_darc at once
        assert_eq!(*grw.read().block(), val, "read, round {i}");
        let darc = grw.into_darc().block();
        assert_eq!(*darc, val, "into_darc after read, round {i}");

        // write guard dropped, then into_darc at once
        let grw = darc.into_globalrw().block();
        *grw.write().block() += 1;
        let darc = grw.into_darc().block();
        assert_eq!(*darc, val + 1, "into_darc after write, round {i}");

        // write guard dropped, wait_all, then into_darc
        let grw = darc.into_globalrw().block();
        *grw.write().block() += 1;
        world.wait_all();
        let darc = grw.into_darc().block();
        assert_eq!(
            *darc,
            val + 2,
            "into_darc after write + wait_all, round {i}"
        );

        // collective write guard dropped, then into_darc at once
        let grw = darc.into_globalrw().block();
        *grw.collective_write().block() += 1;
        let darc = grw.into_darc().block();
        assert_eq!(
            *darc,
            val + 3,
            "into_darc after collective_write, round {i}"
        );

        // a read guard on every PE and a write guard, then into_localrw at once
        let grw = darc.into_globalrw().block();
        {
            let r = grw.read().block();
            assert_eq!(*r, val + 3, "read before into_localrw, round {i}");
        }
        *grw.write().block() += 1;
        let lrw = grw.into_localrw().block();
        assert_eq!(
            *lrw.read().block(),
            val + 4,
            "into_localrw after write, round {i}"
        );
        drop(lrw);
        world.wait_all();
        world.barrier();
    }
    println!("PE {my_pe}: globalrw_into_after_guard ok ({iters} rounds)");
}
