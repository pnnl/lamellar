//! Regression check for DARC-REVIEW1 C3: a Darc returned from a remote AM must be counted once on the PE that
//! receives the result, whether the request handle is still held when the result arrives or not.
//!
//! The result paths decoded the returned value as its type (which counts each Darc in it) and then, for each Darc
//! in the result, also made and dropped a `Darc<()>` that counted it again and added one more local reference. A
//! returned Darc then kept its Darc alive for good on the receiving PE, so the drop never finished anywhere.
//!
//! Each round, on 2 or more PEs, every PE makes a Darc whose item counts its drops, then:
//! 1. held `AmHandle`: PE 0 sends the Darc to PE 1 in an AM that returns a clone of it, awaits the result, checks
//!    the item, and drops both the result and its own copy;
//! 2. `MultiAmHandle`: the same with `exec_am_all` (one result from every PE, PE 0's own is a local result);
//! 3. unheld handle: PE 0 launches the AM, drops the handle before the result arrives (the result is then
//!    discarded by the runtime), and drops its own copy, before (3a) or after (3b) `wait_all`;
//! 4. a `LamellarTaskGroup`'s `exec_am_pe` and `exec_am_all` handles, held (run before case 3);
//! 5. held handle dropped unpolled (AMH-DROP1): PE 0 launches the AM with one poll, waits (`wait_all`) until the
//!    result has arrived while the handle is still held, then drops the handle without polling it again, for an
//!    `AmHandle`, a `MultiAmHandle` and a task group's `exec_am_pe` and `exec_am_all` handles. The result's bytes
//!    were discarded without giving back the references counted for the Darc in them, so the drop never finished.
//!
//! The other PEs just drop their copies. After each case `wait_all` and `barrier`: the item's destructor must have
//! run exactly once on every PE. `DAR_ITERS` sets the number of rounds (default 5).
//!
//! Run with e.g. `./darc_am_return_test -- --pes 2 --threads-per-pe 4`.

use lamellar::active_messaging::prelude::*;
use lamellar::darc::prelude::*;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Waker};

static DROPS: AtomicUsize = AtomicUsize::new(0);

struct Item {
    val: usize,
}
impl Drop for Item {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

#[lamellar::AmData]
struct ReturnDarcAm {
    d: Darc<Item>,
}

#[lamellar::am]
impl LamellarAM for ReturnDarcAm {
    async fn exec(self) -> Darc<Item> {
        self.d.clone()
    }
}

fn check_dropped(world: &LamellarWorld, expected: &mut usize, case: &str) {
    world.wait_all();
    world.barrier();
    *expected += 1;
    assert_eq!(
        DROPS.load(Ordering::SeqCst),
        *expected,
        "PE {}: item not dropped exactly once ({case})",
        world.my_pe()
    );
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    assert!(num_pes >= 2, "darc_am_return_test needs at least 2 PEs");
    let iters: usize = std::env::var("DAR_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let mut expected = 0;

    for round in 0..iters {
        let val = 7000 + round;

        // 1. held AmHandle
        let d = Darc::new(&world, Item { val })
            .block()
            .expect("PE in world team");
        if my_pe == 0 {
            let r = world.exec_am_pe(1, ReturnDarcAm { d: d.clone() }).block();
            assert_eq!(r.val, val, "returned Darc, held handle, round {round}");
            drop(r);
        }
        drop(d);
        check_dropped(&world, &mut expected, "held AmHandle");

        // 2. MultiAmHandle
        let d = Darc::new(&world, Item { val })
            .block()
            .expect("PE in world team");
        if my_pe == 0 {
            let rs = world.exec_am_all(ReturnDarcAm { d: d.clone() }).block();
            assert_eq!(rs.len(), num_pes);
            for r in &rs {
                assert_eq!(r.val, val, "returned Darc, exec_am_all, round {round}");
            }
            drop(rs);
        }
        drop(d);
        check_dropped(&world, &mut expected, "MultiAmHandle");

        // 4. LamellarTaskGroup, single PE and all PEs
        let d = Darc::new(&world, Item { val })
            .block()
            .expect("PE in world team");
        if my_pe == 0 {
            let tg = LamellarTaskGroup::new(world.clone());
            let r = tg.exec_am_pe(1, ReturnDarcAm { d: d.clone() }).block();
            assert_eq!(r.val, val, "returned Darc, task group, round {round}");
            let rs = tg.exec_am_all(ReturnDarcAm { d: d.clone() }).block();
            assert_eq!(rs.len(), num_pes);
            for r in &rs {
                assert_eq!(
                    r.val, val,
                    "returned Darc, task group exec_am_all, round {round}"
                );
            }
            drop((r, rs));
        }
        drop(d);
        check_dropped(&world, &mut expected, "LamellarTaskGroup");

        // 3a. unheld handle, own copy dropped before the result arrives
        // 3b. unheld handle, own copy dropped after wait_all
        for early in [true, false] {
            let d = Darc::new(&world, Item { val })
                .block()
                .expect("PE in world team");
            if my_pe == 0 {
                let mut h = Box::pin(world.exec_am_pe(1, ReturnDarcAm { d: d.clone() }));
                // one poll launches the AM; dropping the handle then leaves the result to the runtime
                let _ = h.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                drop(h);
                if early {
                    drop(d);
                    check_dropped(&world, &mut expected, "unheld handle, early drop");
                } else {
                    world.wait_all();
                    drop(d);
                    check_dropped(&world, &mut expected, "unheld handle, late drop");
                }
            } else {
                drop(d);
                let case = if early {
                    "unheld handle, early drop"
                } else {
                    "unheld handle, late drop"
                };
                check_dropped(&world, &mut expected, case);
            }
        }
    }
    // 5. held handles dropped unpolled after their result arrived (AMH-DROP1)
    for round in 0..iters {
        let val = 9000 + round;
        for case in [
            "AmHandle dropped unpolled",
            "MultiAmHandle dropped unpolled",
            "task group handles dropped unpolled",
        ] {
            let d = Darc::new(&world, Item { val })
                .block()
                .expect("PE in world team");
            if my_pe == 0 {
                let tg = LamellarTaskGroup::new(world.clone());
                let mut hs: Vec<std::pin::Pin<Box<dyn Future<Output = ()>>>> = match case {
                    "AmHandle dropped unpolled" => {
                        let h = world.exec_am_pe(1, ReturnDarcAm { d: d.clone() });
                        vec![Box::pin(async move { drop(h.await) })]
                    }
                    "MultiAmHandle dropped unpolled" => {
                        let h = world.exec_am_all(ReturnDarcAm { d: d.clone() });
                        vec![Box::pin(async move { drop(h.await) })]
                    }
                    _ => {
                        let h1 = tg.exec_am_pe(1, ReturnDarcAm { d: d.clone() });
                        let h2 = tg.exec_am_all(ReturnDarcAm { d: d.clone() });
                        vec![
                            Box::pin(async move { drop(h1.await) }),
                            Box::pin(async move { drop(h2.await) }),
                        ]
                    }
                };
                // one poll launches the AMs; the handles stay held while the results arrive (a reply fast enough to
                // be taken by this poll is consumed normally, which the drop check below accepts as well)
                for h in hs.iter_mut() {
                    let _ = h.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                }
                world.wait_all();
                // the results are in the handles now: drop them unpolled
                drop(hs);
                drop(d);
                drop(tg);
            } else {
                drop(d);
            }
            check_dropped(&world, &mut expected, case);
        }
    }
    println!("PE {my_pe}: darc_am_return ok");
}
