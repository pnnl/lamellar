//! Check for DARC-REVIEW1 C4: a Darc drop that has to wait for a slow PE only warns, naming the PEs it waits for, and
//! completes once they arrive.
//!
//! The waits in the drop and conversion consensus used to give up at half the deadlock timeout and start a
//! RestartDrop round that each PE decided on alone (a PE that had already finished could be left out of the
//! restarted barriers). Now they keep waiting and print a warning every interval.
//!
//! On 2 PEs: PE 0 drops its Darc at once; PE 1 holds its copy for `DDS_HOLD_MS` (default 5000) ms before dropping.
//! With `LAMELLAR_DEADLOCK_WARNING_TIMEOUT=2` PE 0's drop AM warns about two times, naming PE 1, and the drop then
//! completes on both PEs (`wait_all`, `barrier`, the item dropped once per PE).
//!
//! Run with e.g. `LAMELLAR_DEADLOCK_WARNING_TIMEOUT=2 ./darc_drop_stall_test -- --pes 2 --threads-per-pe 2`.

use lamellar::darc::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};

static DROPS: AtomicUsize = AtomicUsize::new(0);

struct Item;
impl Drop for Item {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let hold_ms: u64 = std::env::var("DDS_HOLD_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5000);
    let d = Darc::new(&world, Item).block().expect("PE in world team");
    if my_pe == 1 {
        std::thread::sleep(std::time::Duration::from_millis(hold_ms));
    }
    drop(d);
    world.wait_all();
    world.barrier();
    assert_eq!(DROPS.load(Ordering::SeqCst), 1, "PE {my_pe}");
    println!("PE {my_pe}: darc_drop_stall ok");
}
