//! The list of checks: each is a scenario, an expected outcome (pass, or must fail with a counterexample), and
//! the target it belongs to.

use crate::darc::Fixes;
use crate::harness::{Outcome, check};
use crate::lock::Want;
use crate::{block_on, darc_scenarios as ds, lock};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Expect {
    Pass,
    MustFail,
}

pub struct Check {
    pub name: &'static str,
    pub target: &'static str,
    pub expect: Expect,
    pub run: fn(),
}

const NO_GUARD: Fixes = Fixes {
    upg2_guard: false,
    ..Fixes::ALL
};
const NO_CREDIT: Fixes = Fixes {
    upg2_credit: false,
    ..Fixes::ALL
};
const NO_GUARD_NO_CREDIT: Fixes = Fixes {
    upg2_guard: false,
    upg2_credit: false,
    ..Fixes::ALL
};
const OLD_THRESHOLD: Fixes = Fixes {
    c1_exact_threshold: false,
    ..Fixes::ALL
};
const OLD_ORDER: Fixes = Fixes {
    c1_local_first: false,
    ..Fixes::ALL
};

static R_W: [Want; 2] = [Want::Write(0), Want::Write(1)];
static R_RW: [Want; 2] = [Want::Read, Want::Write(1)];
static R_RRW: [Want; 3] = [Want::Read, Want::Read, Want::Write(2)];
static R_WRW: [Want; 3] = [Want::Write(0), Want::Read, Want::Write(2)];
static R_RWR: [Want; 3] = [Want::Read, Want::Write(1), Want::Read];

pub fn all() -> Vec<Check> {
    use Expect::*;
    vec![
        // target 1: local reference counts and the DARC-UPG2 upgrade guard
        Check {
            name: "upg-vs-drop",
            target: "1",
            expect: Pass,
            run: || ds::upgrade_vs_last_drop(Fixes::ALL),
        },
        Check {
            name: "two-drops-upg",
            target: "1",
            expect: Pass,
            run: || ds::two_drops_and_upgrade(Fixes::ALL),
        },
        Check {
            name: "arrive-upg-vs-drop",
            target: "1+3",
            expect: Pass,
            run: || ds::arrive_upgrade_vs_drop(Fixes::ALL),
        },
        Check {
            name: "upg-vs-drop/no-guard",
            target: "1",
            expect: MustFail,
            run: || ds::upgrade_vs_last_drop(NO_GUARD),
        },
        // with the guard on, the credit on a failed upgrade is not needed on this PE: every return of local_cnt to 0
        // while a received reference is held is followed by a threshold wait and its send_finished (see README 8)
        Check {
            name: "arrive-upg-vs-drop/no-credit",
            target: "1",
            expect: Pass,
            run: || ds::arrive_upgrade_vs_drop(NO_CREDIT),
        },
        Check {
            name: "arrive-upg-vs-drop/no-guard-no-credit",
            target: "1",
            expect: MustFail,
            run: || ds::arrive_upgrade_vs_drop(NO_GUARD_NO_CREDIT),
        },
        // target 3: C1 exact threshold and increment order
        Check {
            name: "arrive-vs-drop",
            target: "3",
            expect: Pass,
            run: || ds::arrive_vs_drop(Fixes::ALL),
        },
        Check {
            name: "arrive-vs-drop/old-threshold",
            target: "3",
            expect: MustFail,
            run: || ds::arrive_vs_drop(OLD_THRESHOLD),
        },
        Check {
            name: "arrive-vs-drop/old-order",
            target: "3",
            expect: MustFail,
            run: || ds::arrive_vs_drop(OLD_ORDER),
        },
        // target 2: DistRwLock fast path and FIFO queue (GLA-SLOW1)
        Check {
            name: "lock-w-w",
            target: "2",
            expect: Pass,
            run: || lock::requests(3, &R_W),
        },
        Check {
            name: "lock-r-w",
            target: "2",
            expect: Pass,
            run: || lock::requests(3, &R_RW),
        },
        Check {
            name: "lock-r-r-w",
            target: "2",
            expect: Pass,
            run: || lock::requests(3, &R_RRW),
        },
        Check {
            name: "lock-w-r-w",
            target: "2",
            expect: Pass,
            run: || lock::requests(3, &R_WRW),
        },
        Check {
            name: "lock-r-w-r",
            target: "2",
            expect: Pass,
            run: || lock::requests(3, &R_RWR),
        },
        Check {
            name: "lock-cancel",
            target: "2",
            expect: Pass,
            run: lock::cancel_queued,
        },
        Check {
            name: "lock-collective-vs-reader",
            target: "2",
            expect: Pass,
            run: lock::collective_vs_reader,
        },
        Check {
            name: "read-guard-clones",
            target: "2",
            expect: Pass,
            run: lock::read_guard_clones,
        },
        // target 4: GRWD-T1 block_on helps once
        Check {
            name: "block_on-yield",
            target: "4",
            expect: Pass,
            run: || block_on::yielding_single_thread(true),
        },
        Check {
            name: "block_on-waker",
            target: "4",
            expect: Pass,
            run: || block_on::waker_worker(true),
        },
        Check {
            name: "block_on-yield/no-help-once",
            target: "4",
            expect: MustFail,
            run: || block_on::yielding_single_thread(false),
        },
        Check {
            name: "block_on-waker/no-help-once",
            target: "4",
            expect: Pass,
            run: || block_on::waker_worker(false),
        },
    ]
}

/// Runs one check at `bound`; returns the outcome and whether it matched the expectation.
pub fn run(c: &Check, bound: usize) -> (Outcome, bool) {
    let f = c.run;
    let o = check(c.name, bound, f);
    let ok = match c.expect {
        Expect::Pass => o.failure.is_none(),
        Expect::MustFail => o.failure.is_some(),
    };
    (o, ok)
}
