//! Regression check for DARC-REVIEW1 C1: a Darc held by a running AM must keep the Darc alive on every PE, even
//! when every PE has dropped its own copy and the AM sends the Darc on to other PEs afterwards.
//!
//! The drop AM's consensus waited for the local count to fall to 1 instead of 0, so a PE whose only reference was
//! inside a running AM agreed that the Darc was unused. The other PEs then freed it while the AM still held it,
//! and when the AM sent the Darc on, the receivers resolved a freed allocation (`alloc should be valid` panic, a
//! wrong Darc if the address had been reused, or a hang waiting for a credit that never came).
//!
//! Each round, with 3 or more PEs: PE 0 drops its Darc first (its drop AM starts); after a barrier PE 1 sends PE 0
//! an AM that holds a clone, and every other PE drops its copy. The AM on PE 0 waits `DDI_SLEEP_MS` (default 200),
//! long enough for the other PEs' drop AMs to finish if nothing waits for it, then sends the Darc to every other
//! PE, where an AM checks the item. Then `wait_all` and `barrier`; the item's destructor must have run once per
//! PE. `DDI_ITERS` sets the number of rounds (default 4).
//!
//! Run with e.g. `./darc_drop_inflight_test -- --pes 3 --threads-per-pe 4`.

use lamellar::active_messaging::prelude::*;
use lamellar::darc::prelude::*;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

static DROPS: AtomicUsize = AtomicUsize::new(0);
static TOUCHED: AtomicUsize = AtomicUsize::new(0);

const MAGIC: usize = 0x5eed_da4c;

struct Item {
    val: usize,
}
impl Drop for Item {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

/// Yields once, so a waiting AM does not block its worker thread (works at one thread per PE too).
struct YieldOnce(bool);
impl Future for YieldOnce {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

async fn pause(d: Duration) {
    let start = Instant::now();
    while start.elapsed() < d {
        YieldOnce(false).await;
    }
}

#[lamellar::AmData]
struct TouchAm {
    d: Darc<Item>,
    round: usize,
}

#[lamellar::am]
impl LamellarAM for TouchAm {
    async fn exec(self) {
        assert_eq!(
            self.d.val,
            MAGIC + self.round,
            "PE {}: forwarded Darc has the wrong item (round {})",
            lamellar::current_pe,
            self.round
        );
        TOUCHED.fetch_add(1, Ordering::SeqCst);
    }
}

#[lamellar::AmData]
struct HoldAm {
    d: Darc<Item>,
    round: usize,
    sleep_ms: u64,
}

#[lamellar::am]
impl LamellarAM for HoldAm {
    async fn exec(self) {
        pause(Duration::from_millis(self.sleep_ms)).await;
        let mut reqs = vec![];
        for pe in 0..lamellar::num_pes {
            if pe != lamellar::current_pe {
                reqs.push(lamellar::team.exec_am_pe(
                    pe,
                    TouchAm {
                        d: self.d.clone(),
                        round: self.round,
                    },
                ));
            }
        }
        for r in reqs {
            r.await;
        }
    }
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    assert!(num_pes >= 3, "darc_drop_inflight_test needs at least 3 PEs");
    let iters: usize = std::env::var("DDI_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    let sleep_ms: u64 = std::env::var("DDI_SLEEP_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);

    for round in 0..iters {
        let d = Darc::new(&world, Item { val: MAGIC + round })
            .block()
            .expect("PE in world team");
        if my_pe == 0 {
            drop(d); // PE 0's drop AM starts now; the AM below brings a reference back
            world.barrier();
        } else if my_pe == 1 {
            world.barrier();
            let _task = world
                .exec_am_pe(
                    0,
                    HoldAm {
                        d: d.clone(),
                        round,
                        sleep_ms,
                    },
                )
                .spawn();
            drop(d);
        } else {
            world.barrier();
            drop(d);
        }
        world.wait_all();
        world.barrier();
        assert_eq!(
            DROPS.load(Ordering::SeqCst),
            round + 1,
            "PE {my_pe}: item not dropped exactly once after round {round}"
        );
    }
    // every PE except 0 received one forwarded Darc per round
    let expected = if my_pe == 0 { 0 } else { iters };
    assert_eq!(TOUCHED.load(Ordering::SeqCst), expected, "PE {my_pe}");
    println!("PE {my_pe}: darc_drop_inflight ok");
}
