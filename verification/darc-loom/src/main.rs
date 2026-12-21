//! `darc-loom list` | `darc-loom <check|all|pass|mustfail> [bound]`
use darc_loom::checks::{Expect, all, run};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let what = args.get(1).map(String::as_str).unwrap_or("all");
    let bound: usize = args.get(2).and_then(|b| b.parse().ok()).unwrap_or(2);
    if what == "list" {
        for c in all() {
            println!("{:<40} target {:<4} {:?}", c.name, c.target, c.expect);
        }
        return;
    }
    let mut bad = 0;
    for c in all() {
        let sel = match what {
            "all" => true,
            "pass" => c.expect == Expect::Pass,
            "mustfail" => c.expect == Expect::MustFail,
            name => c.name == name,
        };
        if !sel {
            continue;
        }
        let (o, ok) = run(&c, bound);
        o.print();
        println!(
            "  target {} expect {:?}: {}",
            c.target,
            c.expect,
            if ok { "as expected" } else { "UNEXPECTED" }
        );
        if !ok {
            bad += 1;
        }
    }
    if bad > 0 {
        println!("{bad} unexpected outcome(s)");
        std::process::exit(1);
    }
}
