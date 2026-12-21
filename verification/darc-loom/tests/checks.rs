//! Every check at preemption bound 2 (about a second in all): passes pass, must-fails find their counterexample.
use darc_loom::checks::{all, run};

#[test]
fn all_checks_bound_2() {
    let mut bad = vec![];
    for c in all() {
        let (o, ok) = run(&c, 2);
        o.print();
        if !ok {
            bad.push(c.name);
        }
    }
    assert!(bad.is_empty(), "unexpected outcomes: {bad:?}");
}
