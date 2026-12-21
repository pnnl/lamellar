//! The Darc scenarios (targets 1 and 3). Each builds one PE's Darc in a start state, runs the user threads and
//! the drop AM they launch, and checks the properties in `darc.rs` plus the end state in `darc::finish`.

use crate::darc::{Darc, Fixes, Inner, finish, user};
use std::sync::Arc;

/// Target 1: `upgrade` on one thread races the drop of the last local Darc on another. The upgraded Darc is read
/// and sent to PE 1 before it is dropped.
pub fn upgrade_vs_last_drop(f: Fixes) {
    let inner = Arc::new(Inner::new(f));
    let d = Darc::first(&inner, "main");
    let w = d.downgrade();
    let b = user(&inner, move || {
        if let Some(u) = w.upgrade("B") {
            u.deref();
            u.send_to_pe1();
            u.drop_darc();
        }
        w.drop_weak("B");
    });
    finish(&inner, move || d.drop_darc(), vec![b]);
}

/// Target 3 (C1): a Darc that PE 1 sent arrives (`from_network_darc`) while this PE's last local Darc is dropped
/// and the drop consensus runs. The received Darc is read and sent back to PE 1 before it is dropped.
pub fn arrive_vs_drop(f: Fixes) {
    let inner = Arc::new(Inner::new(f));
    inner.pe1_in_flight(1);
    let d = Darc::first(&inner, "main");
    let i2 = inner.clone();
    let r = user(&inner, move || {
        let d2 = Darc::from_network_darc(&i2, "R");
        d2.deref();
        d2.send_to_pe1();
        d2.drop_darc();
    });
    finish(&inner, move || d.drop_darc(), vec![r]);
}

/// Targets 1 and 3 together (DARC-UPG2 with a received Darc): the last local Darc is dropped, a Darc from PE 1
/// arrives and is dropped, and a WeakDarc is upgraded, all at once. Checks the credit path of a failed upgrade.
pub fn arrive_upgrade_vs_drop(f: Fixes) {
    let inner = Arc::new(Inner::new(f));
    inner.pe1_in_flight(1);
    let d = Darc::first(&inner, "main");
    let w = d.downgrade();
    let i2 = inner.clone();
    let r = user(&inner, move || {
        let d2 = Darc::from_network_darc(&i2, "R");
        d2.drop_darc();
    });
    let b = user(&inner, move || {
        if let Some(u) = w.upgrade("B") {
            u.deref();
            u.drop_darc();
        }
        w.drop_weak("B");
    });
    finish(&inner, move || d.drop_darc(), vec![r, b]);
}

/// Target 1, clone variant: two local Darcs dropped on two threads at once while a third thread upgrades. Checks
/// that exactly one drop AM is launched and the counts never go negative.
pub fn two_drops_and_upgrade(f: Fixes) {
    let inner = Arc::new(Inner::new(f));
    let d = Darc::first(&inner, "main");
    let d1 = d.clone_darc("A");
    let w = d.downgrade();
    let a = user(&inner, move || d1.drop_darc());
    let b = user(&inner, move || {
        if let Some(u) = w.upgrade("B") {
            u.deref();
            u.drop_darc();
        }
        w.drop_weak("B");
    });
    finish(&inner, move || d.drop_darc(), vec![a, b]);
}
