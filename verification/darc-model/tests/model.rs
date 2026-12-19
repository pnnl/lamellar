//! Small configurations of the Darc model (seconds each on a many-core node). With every fix on they must pass and
//! reach their interesting states; each known bug reintroduced alone must give a counterexample for the property
//! it breaks. The larger checks (N=3, more sends) are in `run.sh`.

use darc_model::{DarcModel, configs};
use stateright::{Checker, Expectation, Model};

/// Runs a configuration to completion; returns the violated `always` properties and the reached `sometimes` ones.
fn check(name: &str, n: usize) -> (Vec<&'static str>, Vec<&'static str>) {
    let cfg = configs::by_name(name, n).expect("config");
    let model = DarcModel::new(cfg);
    let props: Vec<_> = model
        .properties()
        .iter()
        .map(|p| (p.name, p.expectation.clone()))
        .collect();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let checker = model.checker().threads(threads).spawn_bfs().join();
    let disc = checker.discoveries();
    let mut violated = vec![];
    let mut reached = vec![];
    for (p, e) in props {
        if disc.contains_key(p) {
            match e {
                Expectation::Sometimes => reached.push(p),
                _ => violated.push(p),
            }
        }
    }
    eprintln!(
        "{name} n={n}: {} unique states, violated {violated:?}",
        checker.unique_state_count()
    );
    (violated, reached)
}

fn assert_pass(name: &str, n: usize, must_reach: &[&str]) {
    let (violated, reached) = check(name, n);
    assert!(violated.is_empty(), "{name} n={n}: violated {violated:?}");
    for r in must_reach {
        assert!(reached.contains(r), "{name} n={n}: '{r}' not reached");
    }
}

fn assert_fails(name: &str, n: usize, properties: &[&str]) {
    let (violated, _) = check(name, n);
    for p in properties {
        assert!(
            violated.contains(p),
            "{name} n={n}: expected '{p}' to be violated, got {violated:?}"
        );
    }
}

// ------------------------------------------------------------------ every fix on: must pass

#[test]
fn drop_n2() {
    assert_pass(
        "drop",
        2,
        &[
            "reach: every PE freed",
            "reach: a re-sent Darc",
            "reach: consensus loop repeats",
            "reach: Darc AM received during a drop",
            "reach: finished",
        ],
    );
}

#[test]
fn conv_lock_n2() {
    assert_pass(
        "conv-lock",
        2,
        &[
            "reach: every PE converted",
            "reach: lock granted",
            "reach: write lock with a reader waiting",
        ],
    );
}

#[test]
fn conv_lock_n3() {
    assert_pass(
        "conv-lock",
        3,
        &["reach: every PE converted", "reach: lock granted"],
    );
}

#[test]
fn conv_lock_drop_n2() {
    assert_pass(
        "conv-lock-drop",
        2,
        &["reach: every PE freed", "reach: lock granted"],
    );
}

#[test]
fn conv_weak_small_n2() {
    assert_pass(
        "conv-weak-small",
        2,
        &[
            "reach: every PE converted",
            "reach: upgrade succeeds",
            "reach: upgrade refused by the generation",
        ],
    );
}

/// C4 fixed (no restart): late mode puts are harmless.
#[test]
fn c4_fix_tolerates_late_puts_n2() {
    assert_pass("c4fix-late-puts", 2, &["reach: every PE freed"]);
}

/// With the DARC-UPG2 proposal (upgrade fails once this PE's drop started), WeakDarcs are safe in the drop.
#[test]
fn drop_weak_with_upg2_proposal_n2() {
    assert_pass(
        "drop-weak-upg2",
        2,
        &[
            "reach: every PE freed",
            "reach: upgrade succeeds",
            "reach: a re-sent Darc",
        ],
    );
}

/// C4 unfixed but puts visible at thread_wait: the restart cannot trigger, nothing fails.
#[test]
fn c4_unreachable_with_visible_puts_n2() {
    assert_pass("mf-c4-visible", 2, &["reach: every PE freed"]);
}

// ------------------------------------------------------------------ one bug reintroduced: must fail

#[test]
fn must_fail_h1_n2() {
    assert_fails(
        "mf-h1",
        2,
        &[
            "WeakDarc never upgrades across a conversion",
            "no stale-typed handle",
        ],
    );
}

#[test]
fn must_fail_grwd_drop1_n2() {
    assert_fails("mf-grwd-drop1", 2, &["lock AM sees the DistRwLock"]);
}

#[test]
fn must_fail_c1_threshold_n2() {
    assert_fails(
        "mf-c1",
        2,
        &["no message after free", "free only without strong refs"],
    );
}

#[test]
fn must_fail_c1_increment_order_n2() {
    assert_fails(
        "mf-c1-order",
        2,
        &["no message after free", "free only without strong refs"],
    );
}

#[test]
fn must_fail_c4_n2() {
    assert_fails("mf-c4", 2, &["no deadlock", "no message after free"]);
}

/// hardening-0.9 36a9c37d as it is (C1 and C4 unfixed).
#[test]
fn must_fail_hardening_tip_n2() {
    assert_fails("hardening", 2, &["no message after free"]);
}

/// The known open gap DARC-UPG2 (every existing fix on, no proposal): an upgrade during or after the consensus.
#[test]
fn known_gap_darc_upg2_n2() {
    assert_fails(
        "drop-weak",
        2,
        &[
            "no message after free",
            "free only without strong refs",
            "no deadlock",
            "eventually every PE freed",
        ],
    );
}
