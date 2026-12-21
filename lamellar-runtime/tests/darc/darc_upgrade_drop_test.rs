//! Regression check for DARC-UPG2: a `WeakDarc` upgraded on a PE whose drop of that Darc has already started must
//! not produce a Darc that the drop consensus does not see.
//!
//! `upgrade` used to succeed until the drop AM freed the item, so an upgrade after this PE's last count wait in the
//! drop consensus made a Darc that the consensus never saw. Sent to a PE that had already freed its copy, it hit a
//! freed allocation (with DARC-REVIEW1 C2 a panic naming the Darc); and when such a Darc was sent to a PE in its
//! final count wait and its last reference there went away through a failed upgrade, which only decremented the
//! count, that PE freed without returning the sender's credit and the sender's drop waited forever. Found by the
//! protocol model (VERIFY-DARC1, at 2 PEs).
//!
//! Each round, every PE makes a Darc and a `WeakDarc` of it. A thread upgrades the `WeakDarc` in a loop and sends
//! every Darc it gets to the next PE in an AM, which checks the item; the main thread drops its Darc after a short,
//! round-dependent delay. The loop stops once `upgrade` returns `None` (or after `DUD_ATTEMPTS`, default 20000).
//! Then `wait_all` and `barrier`; the item's destructor must have run once per PE. `DUD_ITERS` sets the number of
//! rounds (default 30).
//!
//! Run with e.g. `./darc_upgrade_drop_test -- --pes 2 --threads-per-pe 4`.

use lamellar::active_messaging::prelude::*;
use lamellar::darc::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static DROPS: AtomicUsize = AtomicUsize::new(0);

const MAGIC: usize = 0x0bad_da4c;

struct Item {
    val: usize,
}
impl Drop for Item {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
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
            "PE {}: upgraded Darc has the wrong item (round {})",
            lamellar::current_pe,
            self.round
        );
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    assert!(num_pes >= 2, "darc_upgrade_drop_test needs at least 2 PEs");
    let iters = env_usize("DUD_ITERS", 30);
    let attempts = env_usize("DUD_ATTEMPTS", 20000);
    let next = (my_pe + 1) % num_pes;

    let mut sent = 0;
    for round in 0..iters {
        let d = Darc::new(&world, Item { val: MAGIC + round })
            .block()
            .expect("PE in world team");
        let weak = Darc::downgrade(&d);
        let w = world.clone();
        let upgrader = std::thread::spawn(move || {
            let mut sent = 0;
            for _ in 0..attempts {
                match weak.upgrade() {
                    Some(up) => {
                        let _task = w.exec_am_pe(next, TouchAm { d: up, round }).spawn();
                        sent += 1;
                        std::thread::sleep(Duration::from_micros(20));
                    }
                    None => break,
                }
            }
            sent
        });
        std::thread::sleep(Duration::from_micros(
            ((round * 37 + my_pe * 101) % 500) as u64,
        ));
        drop(d);
        sent += upgrader.join().expect("upgrader thread panicked");
        world.wait_all();
        world.barrier();
        assert_eq!(
            DROPS.load(Ordering::SeqCst),
            round + 1,
            "PE {my_pe}: item not dropped exactly once after round {round}"
        );
    }
    println!("PE {my_pe}: darc_upgrade_drop ok ({sent} upgraded Darcs sent)");
}
