//! Runs one configuration of the Darc model and prints the numbers (states, time) and any counterexample.
//!
//! Usage: `darc-model <config> <n_pes> [threads] [trace_dir]`, or `darc-model list`.

use darc_model::{DarcModel, configs};
use stateright::{Checker, Expectation, Model};
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 || args[1] == "list" {
        for n in configs::NAMES {
            println!("{n}");
        }
        return;
    }
    let name = &args[1];
    let n: usize = args.get(2).map(|s| s.parse().expect("n_pes")).unwrap_or(2);
    let threads: usize = args
        .get(3)
        .map(|s| s.parse().expect("threads"))
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        });
    let trace_dir = args.get(4).cloned();
    let cfg = configs::by_name(name, n).unwrap_or_else(|| panic!("unknown config {name}"));
    let model = DarcModel::new(cfg.clone());
    let props: Vec<(&'static str, Expectation)> = model
        .properties()
        .iter()
        .map(|p| (p.name, p.expectation.clone()))
        .collect();
    let t0 = Instant::now();
    let checker = model.clone().checker().threads(threads).spawn_bfs().join();
    let secs = t0.elapsed().as_secs_f64();
    println!(
        "RESULT config={} n={} threads={} states={} unique={} max_depth={} secs={:.2}",
        cfg.name,
        n,
        threads,
        checker.state_count(),
        checker.unique_state_count(),
        checker.max_depth(),
        secs
    );
    println!(
        "  bounds: sends={} hops={} senders={:#b} weak={} weak_pes={:#b} lock={} drop_after_convert={} timeouts={} visible_puts={}",
        cfg.sends,
        cfg.hops,
        cfg.senders,
        cfg.weak,
        cfg.weak_pes,
        cfg.lock,
        cfg.drop_after_convert,
        cfg.timeouts,
        cfg.visible_puts
    );
    println!("  fixes: {:?}", cfg.fixes);
    let disc = checker.discoveries();
    let mut failed = false;
    for (pname, exp) in &props {
        let found = disc.get(pname);
        let status = match (exp, found.is_some()) {
            (Expectation::Always, true) => {
                failed = true;
                "VIOLATED"
            }
            (Expectation::Always, false) => "holds",
            (Expectation::Sometimes, true) => "reached",
            (Expectation::Sometimes, false) => "not reached",
            (Expectation::Eventually, true) => {
                failed = true;
                "VIOLATED"
            }
            (Expectation::Eventually, false) => "holds",
        };
        println!("  [{status}] {pname}");
        if let (Expectation::Always | Expectation::Eventually, Some(path)) = (exp, found) {
            let v = path.clone().into_vec();
            let init = v[0].0.clone();
            let actions: Vec<_> = v.iter().filter_map(|(_, a)| *a).collect();
            let text = model.format_path(&init, &actions);
            println!("    counterexample: {} steps", actions.len());
            if let Some(dir) = &trace_dir {
                let fname = format!(
                    "{dir}/{}-n{}-{}.trace.txt",
                    cfg.name,
                    n,
                    pname.replace([' ', '/'], "_")
                );
                std::fs::write(&fname, &text).expect("write trace");
                println!("    trace: {fname}");
            } else {
                println!("{text}");
            }
        }
    }
    println!(
        "  outcome: {}",
        if failed { "COUNTEREXAMPLE" } else { "PASS" }
    );
}
