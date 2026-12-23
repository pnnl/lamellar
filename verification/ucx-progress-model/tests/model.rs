//! Small configurations of the UCX progress model (N=2 and N=3, seconds each). The fixed code must pass on emulated
//! and hardware RMA; each base must give its known deadlock. The larger checks (N=4, N=5) are in `run.sh`.

use stateright::{Checker, Expectation, Model};
use ucx_progress_model::{Action, UcxModel, configs};

const DEADLOCK: &str = "no deadlock";
const DEADLOCK_BUILD: &str = "no deadlock in the world build";
const DEADLOCK_AFTER: &str = "no deadlock after the world build";
const RULE: &str =
    "progress rule: no PE blocks without progress while an op to it is unacknowledged";
const EXITS: &str = "eventually every PE exits";

struct Outcome {
    violated: Vec<&'static str>,
    reached: Vec<&'static str>,
    /// The final state of each deadlock counterexample, one summary line per PE, by property.
    deadlock_pes: std::collections::HashMap<&'static str, Vec<String>>,
}

fn check(name: &str, n: usize) -> Outcome {
    let cfg = configs::by_name(name, n).expect("config");
    let model = UcxModel::new(cfg);
    let props: Vec<_> = model
        .properties()
        .iter()
        .map(|p| (p.name, p.expectation.clone()))
        .collect();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);
    let checker = model.clone().checker().threads(threads).spawn_bfs().join();
    let disc = checker.discoveries();
    let mut out = Outcome {
        violated: vec![],
        reached: vec![],
        deadlock_pes: Default::default(),
    };
    for (p, e) in props {
        if let Some(path) = disc.get(p) {
            match e {
                Expectation::Sometimes => out.reached.push(p),
                _ => out.violated.push(p),
            }
            if p.starts_with("no deadlock") {
                let v = path.clone().into_vec();
                let actions: Vec<Action> = v.iter().filter_map(|(_, a)| *a).collect();
                let mut s = v[0].0.clone();
                for a in actions {
                    s = model.next_state(&s, a).unwrap();
                }
                out.deadlock_pes
                    .insert(p, (0..n).map(|q| model.pe_summary(&s, q)).collect());
            }
        }
    }
    eprintln!(
        "{name} n={n}: {} unique states, violated {:?}",
        checker.unique_state_count(),
        out.violated
    );
    out
}

fn assert_pass(name: &str, n: usize) {
    let o = check(name, n);
    assert!(
        o.violated.is_empty(),
        "{name} n={n}: violated {:?}",
        o.violated
    );
    assert!(
        o.reached.contains(&"reach: every PE exits"),
        "{name} n={n}: no PE run finished"
    );
}

#[test]
fn fixed_n2() {
    assert_pass("fixed", 2);
    let o = check("fixed", 2);
    // the race window of UCX-TEARDOWN2 is still reachable; the fix makes it harmless
    assert!(
        o.reached
            .contains(&"reach: a PE past drop_barrier while a peer is in put_dropped's flush")
    );
    assert!(
        o.reached
            .contains(&"reach: a put delivered but not acknowledged")
    );
}

#[test]
fn fixed_n3() {
    assert_pass("fixed", 3);
}

#[test]
fn fixed_rc_n2() {
    assert_pass("fixed-rc", 2);
}

#[test]
fn base_teardown2_rc_n3() {
    // with hardware RMA the bare PMI barriers are harmless
    assert_pass("base-teardown2-rc", 3);
}

#[test]
fn base_f1_rc_n3() {
    assert_pass("base-f1-rc", 3);
}

/// Before F1: the start-up deadlock in the OOB allgather.
#[test]
fn base_f1_n2_deadlocks_at_startup() {
    let o = check("base-f1", 2);
    for p in [DEADLOCK, DEADLOCK_BUILD, RULE, EXITS] {
        assert!(
            o.violated.contains(&p),
            "base-f1: expected '{p}' violated, got {:?}",
            o.violated
        );
    }
    let pes = &o.deadlock_pes[DEADLOCK_BUILD];
    // root waits for flags in the pre-F1 loop with nothing of its own outstanding (no progress)
    assert!(
        pes[0].contains("OOB allgather")
            && pes[0].contains("FlushSpin")
            && pes[0].contains("no progress"),
        "base-f1: {pes:#?}"
    );
}

/// f2107df0: the teardown deadlock, some PEs in put_dropped's flush, the others in the lamellae PMI barrier.
fn teardown2_deadlock(n: usize) {
    let o = check("base-teardown2", n);
    // f2107df0 also has a start-up instance (the bare world.barrier after the OOB allgather), found first
    for p in [DEADLOCK, DEADLOCK_BUILD, DEADLOCK_AFTER, RULE, EXITS] {
        assert!(
            o.violated.contains(&p),
            "base-teardown2: expected '{p}' violated, got {:?}",
            o.violated
        );
    }
    let pes = &o.deadlock_pes[DEADLOCK_AFTER];
    let flushing = pes
        .iter()
        .filter(|l| l.contains("put_dropped wait_all"))
        .count();
    let fenced = pes
        .iter()
        .filter(|l| {
            l.contains("lamellae.comm().barrier() (lamellar_world.rs") && l.contains("no progress")
        })
        .count();
    assert!(
        flushing >= 1 && fenced >= 1 && flushing + fenced == n,
        "{pes:#?}"
    );
}

#[test]
fn base_teardown2_n2_deadlocks_at_teardown() {
    teardown2_deadlock(2);
}

#[test]
fn base_teardown2_n3_deadlocks_at_teardown() {
    teardown2_deadlock(3);
}

/// The fix relies on background progress during drop_barrier (its spin makes none).
#[test]
fn fixed_nobg_n2_deadlocks_in_drop_barrier() {
    let o = check("fixed-nobg", 2);
    assert!(o.violated.contains(&DEADLOCK_AFTER), "{:?}", o.violated);
    assert!(!o.violated.contains(&DEADLOCK_BUILD), "{:?}", o.violated);
    let pes = &o.deadlock_pes[DEADLOCK_AFTER];
    assert!(pes.iter().any(|l| l.contains("drop_barrier")), "{pes:#?}");
}

/// TEARDOWN2 follow-up: drop_barrier progresses, so the fix no longer needs the worker threads in the background.
#[test]
fn fixed2_n2() {
    assert_pass("fixed2", 2);
}

#[test]
fn fixed2_n3() {
    assert_pass("fixed2", 3);
}

#[test]
fn fixed2_nobg_n2() {
    assert_pass("fixed2-nobg", 2);
}

#[test]
fn fixed2_nobg_n3() {
    assert_pass("fixed2-nobg", 3);
}
